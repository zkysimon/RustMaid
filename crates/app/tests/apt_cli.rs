use std::{
    fs,
    path::Path,
    process::Output,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};

fn offline_instance(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join("data"))?;
    fs::write(root.join("data/config.yml"),
        "git_source: 'http://127.0.0.1:9/'\nplugin_sources: {pyro: 'http://127.0.0.1:9/', modify: 'http://127.0.0.1:9/'}\n")?;
    Ok(())
}

async fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustmaid"));
    command
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .env("PAGERMAID_LEGACY_HOST", root.join("missing-worker"))
        .arg("apt")
        .args(args)
        .kill_on_drop(true);
    Ok(
        tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .with_context(|| format!("apt {args:?} timed out"))??,
    )
}

async fn success(root: &Path, args: &[&str]) -> Result<String> {
    let out = run(root, args).await?;
    ensure!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

const WASM: &[u8] = include_bytes!("../../wasm/tests/fixtures/services/plugin.wasm");

fn release_wasm(version: usize) -> Vec<u8> {
    let mut wasm = WASM.to_vec();
    if version >= 2 {
        // Change the fixture's identify() version in its data section. Release 3
        // advertises a new manifest but deliberately serves this older guest.
        let at = wasm.windows(5).position(|s| s == b"0.1.0").unwrap();
        wasm[at..at + 5].copy_from_slice(b"0.2.0");
    }
    wasm
}

fn reply(path: &str, version: usize) -> Option<Vec<u8>> {
    let native_version = format!("0.{version}.0");
    let manifest = include_str!("../../wasm/tests/fixtures/services/plugin.toml").replace(
        "version = \"0.1.0\"",
        &format!("version = \"{native_version}\""),
    );
    let historical = |name: &str| {
        json!({
            "name": name, "version": version, "section": "cli", "maintainer": "test",
            "size": "1", "supported": true, "des_short": "package from the older source",
        })
    };
    Some(match path {
        "/original/list.json" => json!({"list": [historical("services-test")]})
            .to_string()
            .into_bytes(),
        "/extra/list.json" => json!({"list": [historical("alpha")]})
            .to_string()
            .into_bytes(),
        "/extra/alpha/main.py" => format!("# release {version}\n").into_bytes(),
        "/empty/list.json" => br#"{"list":[]}"#.to_vec(),
        "/new/list.json" => json!({"list": [historical("from-mixed"), {
            "name": "services-test", "version": native_version, "des": "source fixture",
            "manifest_sha256": format!("{:x}", Sha256::digest(manifest.as_bytes())),
            "wasm_sha256": format!("{:x}", Sha256::digest(release_wasm(version))),
        }]})
        .to_string()
        .into_bytes(),
        "/new/services-test/plugin.toml" => manifest.into_bytes(),
        "/new/services-test/plugin.wasm" => release_wasm(version),
        _ => return None,
    })
}

async fn serve(
    listener: TcpListener,
    version: Arc<AtomicUsize>,
    mixed_reads: Arc<AtomicUsize>,
) -> Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let mut r = BufReader::new(socket);
        let mut request = String::new();
        r.read_line(&mut request).await?;
        let path = request.split_whitespace().nth(1).unwrap_or("");
        if path == "/new/list.json" {
            mixed_reads.fetch_add(1, Ordering::Relaxed);
        }
        let body = reply(path, version.load(Ordering::Relaxed));
        let mut line = String::new();
        while r.read_line(&mut line).await? != 0 && line != "\r\n" {
            line.clear();
        }
        let status = if body.is_some() {
            "200 OK"
        } else {
            "404 Not Found"
        };
        let body = body.unwrap_or_default();
        let mut socket = r.into_inner();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        socket.write_all(&body).await?;
    }
}

#[tokio::test]
async fn sources_and_named_transactions_use_the_same_namespace() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let version = Arc::new(AtomicUsize::new(1));
    let mixed_reads = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn(serve(listener, version.clone(), mixed_reads.clone()));
    let original = format!("{base}/original/");
    let extra = format!("{base}/extra");
    let new = format!("{base}/new");
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/config.yml"),
        format!(
        "git_source: '{original}'\nplugin_sources:\n  pyro: '{original}'\n  modify: '{original}'\n"
    ),
    )?;
    assert!(!run(root, &["source", "add", &format!("{base}/empty")])
        .await?
        .status
        .success());
    success(root, &["source", "add", &extra]).await?;
    success(root, &["source", "add", &new]).await?;
    assert_eq!(mixed_reads.load(Ordering::Relaxed), 1);
    let urls: Vec<String> = serde_json::from_str(&success(root, &["source", "list"]).await?)?;
    assert!(
        urls.contains(&original)
            && urls.contains(&format!("{extra}/"))
            && urls.contains(&format!("{new}/"))
    );
    assert_eq!(
        urls.iter().filter(|url| **url == format!("{new}/")).count(),
        1
    );
    let historical: Value = serde_json::from_str(&success(root, &["show", "from-mixed"]).await?)?;
    assert_eq!(historical["source"], format!("{new}/"));
    let details: Value = serde_json::from_str(&success(root, &["show", "services-test"]).await?)?;
    assert_eq!(details["name"], "services-test");
    assert_eq!(details["source"], format!("{new}/"));
    let filtered: Vec<Value> =
        serde_json::from_str(&success(root, &["search", "^SERvices-test$"]).await?)?;
    assert_eq!(filtered, [details]);
    assert!(!run(root, &["update", "alpha"]).await?.status.success());

    for args in [
        ["install", "pyro:alpha"].as_slice(),
        ["install", "alpha", "modify:alpha"].as_slice(),
        ["fetch", "modify:alpha"].as_slice(),
    ] {
        let result = run(root, args).await?;
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("install by plugin name"));
        assert!(!root.join("plugins/alpha.py").exists());
        assert!(!root.join("plugins/version.json").exists());
    }

    // A failure after both package formats have staged restores files and catalog manifests.
    assert!(
        !run(root, &["install", "services-test", "alpha", "unavailable"])
            .await?
            .status
            .success()
    );
    let plugins = root.join("plugins");
    let versions = plugins.join("version.json");
    let origins = root.join("data/plugin_catalog_sources.json");
    assert!(!plugins.join("services-test").exists() && !plugins.join("alpha.py").exists());
    assert!(!versions.exists() && !origins.exists());

    success(root, &["install", "services-test", "alpha"]).await?;
    assert!(plugins.join("services-test/plugin.wasm").is_file());
    assert!(!plugins.join("services-test.py").exists());
    success(root, &["disable", "services-test"]).await?;
    success(root, &["disable", "alpha"]).await?;
    version.store(2, Ordering::Relaxed);
    success(root, &["update"]).await?;
    let alpha = plugins.join("alpha.py.disabled");
    let component = plugins.join("services-test.disabled/plugin.wasm");
    assert_eq!(fs::read(&alpha)?, b"# release 2\n");
    assert!(
        fs::read_to_string(plugins.join("services-test.disabled/plugin.toml"))?.contains("0.2.0")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&versions)?)?["alpha"],
        2.0
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&origins)?)?["alpha"]["url"],
        format!("{extra}/")
    );
    let before = (
        alpha.metadata()?.modified()?,
        component.metadata()?.modified()?,
    );
    success(root, &["update", "alpha", "services-test"]).await?;
    assert_eq!(
        before,
        (
            alpha.metadata()?.modified()?,
            component.metadata()?.modified()?
        )
    );
    assert_eq!(
        success(root, &["export"]).await?.trim(),
        "rustmaid apt install alpha services-test"
    );

    success(root, &["upload", "alpha"]).await?;
    assert_eq!(fs::read(root.join("alpha.py"))?, b"# release 2\n");
    success(root, &["install", "./alpha.py"]).await?;
    assert!(alpha.is_file() && !plugins.join("alpha.py").exists());
    success(root, &["upload", "services-test"]).await?;
    let archive = root.join("services-test.tar.gz");
    let imported = root.join("imported");
    offline_instance(&imported)?;
    success(&imported, &["install", archive.to_str().unwrap()]).await?;
    success(&imported, &["update", "services-test"]).await?;
    assert_eq!(
        fs::read(imported.join("plugins/services-test/plugin.wasm"))?,
        release_wasm(2)
    );

    // A new release whose guest identity disagrees with its manifest rejects the whole update.
    version.store(3, Ordering::Relaxed);
    assert!(!run(root, &["update", "alpha", "services-test"])
        .await?
        .status
        .success());
    assert_eq!(fs::read(&alpha)?, b"# release 2\n");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&versions)?)?["alpha"],
        2.0
    );
    assert_eq!(fs::read(&component)?, release_wasm(2));
    fs::write(root.join("alpha.py"), "private")?;
    assert!(!run(root, &["install", "./alpha.py"])
        .await?
        .status
        .success());
    assert_eq!(fs::read(&alpha)?, b"# release 2\n");
    assert!(!run(root, &["upload", "alpha"]).await?.status.success());
    assert_eq!(fs::read(root.join("alpha.py"))?, b"private");
    success(root, &["remove", "alpha"]).await?;
    assert!(!alpha.exists());
    for path in [versions, origins] {
        assert!(serde_json::from_slice::<Value>(&fs::read(path)?)?
            .get("alpha")
            .is_none());
    }
    // An explicit local install pins the file even with a newer homonym in a live source.
    success(root, &["install", "./alpha.py"]).await?;
    fs::write(root.join("alpha.py"), "# from my local source\n")?;
    success(root, &["update", "alpha"]).await?;
    let local = plugins.join("alpha.py");
    assert_eq!(fs::read(&local)?, b"# from my local source\n");
    fs::remove_file(root.join("alpha.py"))?;
    assert!(!run(root, &["update", "alpha"]).await?.status.success());
    assert_eq!(fs::read(&local)?, b"# from my local source\n");
    server.abort();
    success(root, &["remove", "alpha"]).await?;
    success(root, &["source", "del", &extra]).await?;
    success(root, &["source", "del", &new]).await?;
    let remaining: Vec<String> = serde_json::from_str(&success(root, &["source", "list"]).await?)?;
    assert_eq!(remaining, [original]);
    Ok(())
}

#[tokio::test]
async fn upload_refuses_an_original_log_before_writing_the_archive() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("instance");
    offline_instance(&root)?;
    let source = scratch.path().join("weather");
    fs::create_dir_all(source.join("assets"))?;
    fs::write(source.join("__init__.py"), "# ordinary distribution\n")?;
    fs::write(
        source.join("assets/pagermaid.log.txt"),
        "private log fixture",
    )?;
    success(&root, &["install", source.to_str().unwrap()]).await?;
    let output = run(&root, &["upload", "weather"]).await?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Sharing refused"));
    assert!(!root.join("weather.tar.gz").exists());
    assert_eq!(
        fs::read(root.join("plugins/weather/assets/pagermaid.log.txt"))?,
        b"private log fixture"
    );
    Ok(())
}

#[tokio::test]
async fn local_files_and_directories_update_from_the_installed_source_and_round_trip() -> Result<()>
{
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("instance");
    let restored = scratch.path().join("restored");
    offline_instance(&root)?;
    offline_instance(&restored)?;
    let source = scratch.path().join("hello.py");
    let package = scratch.path().join("library");
    fs::create_dir(&package)?;
    fs::create_dir_all(root.join("packages"))?;
    fs::write(
        root.join("packages/hello.py"),
        "# another available source\n",
    )?;
    fs::write(&source, "value = 1\n")?;
    fs::write(package.join("__init__.py"), "from .message import text\n")?;
    fs::write(package.join("message.py"), "text = 'old'\n")?;
    success(&root, &["install", source.to_str().unwrap()]).await?;
    success(&root, &["install", package.to_str().unwrap()]).await?;
    success(&root, &["disable", "library"]).await?;
    let hello = root.join("plugins/hello.py");
    let member = root.join("plugins/library.disabled/message.py");
    let unchanged = (
        hello.metadata()?.modified()?,
        member.metadata()?.modified()?,
    );
    success(&root, &["update", "hello", "library"]).await?;
    assert_eq!(
        unchanged,
        (
            hello.metadata()?.modified()?,
            member.metadata()?.modified()?
        )
    );

    fs::write(&source, "value = 2\n")?;
    fs::write(package.join("message.py"), "text = 'updated'\n")?;
    success(&root, &["update"]).await?;
    assert_eq!(fs::read(&hello)?, b"value = 2\n");
    assert_eq!(fs::read(&member)?, b"text = 'updated'\n");

    // Roll back a staged local file if another recorded source disappears.
    fs::write(&source, "value = 3\n")?;
    let unavailable = scratch.path().join("unavailable");
    fs::rename(&package, &unavailable)?;
    assert!(!run(&root, &["update", "hello", "library"])
        .await?
        .status
        .success());
    assert_eq!(fs::read(&hello)?, b"value = 2\n");
    assert_eq!(fs::read(&member)?, b"text = 'updated'\n");
    fs::rename(unavailable, &package)?;
    success(&root, &["update", "hello"]).await?;
    assert_eq!(fs::read(&hello)?, b"value = 3\n");

    success(&root, &["setting", "library", "greeting", "hello"]).await?;
    let greeting: Value =
        serde_json::from_str(&success(&root, &["setting", "library", "greeting"]).await?)?;
    assert_eq!(greeting, "hello");
    fs::write(
        root.join("plugins/library.disabled/private.log"),
        "session data",
    )?;
    success(&root, &["upload", "library"]).await?;
    let archive = root.join("library.tar.gz");
    success(&restored, &["install", archive.to_str().unwrap()]).await?;
    assert_eq!(
        fs::read(restored.join("plugins/library/message.py"))?,
        fs::read(&member)?
    );
    assert!(!restored.join("plugins/library/private.log").exists());
    fs::write(package.join("message.py"), "text = 'archive update'\n")?;
    success(&root, &["update", "library"]).await?;
    fs::remove_file(&archive)?;
    success(&root, &["upload", "library"]).await?;
    success(&restored, &["update", "library"]).await?;
    assert_eq!(
        fs::read(restored.join("plugins/library/message.py"))?,
        b"text = 'archive update'\n"
    );
    success(&root, &["remove", "library"]).await?;
    assert!(!member.exists());
    assert_eq!(
        fs::read(root.join("plugins/library.disabled/private.log"))?,
        b"session data"
    );
    Ok(())
}
