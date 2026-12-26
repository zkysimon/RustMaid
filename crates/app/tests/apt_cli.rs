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

fn reply(path: &str, version: usize) -> Option<Vec<u8>> {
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
        "/extra/list.json" => json!({"list": [historical("alpha"), historical("services-test")]})
            .to_string()
            .into_bytes(),
        "/extra/services-test/main.py" => format!("# preferred {version}\n").into_bytes(),
        "/extra/alpha/main.py" => format!("# release {version}\n").into_bytes(),
        "/empty/list.json" => br#"{"list":[]}"#.to_vec(),
        "/new/list.json" => json!({"list": [historical("from-mixed"), {
            "name":"retired-only","version":"1.0.0","manifest_sha256":"unused","wasm_sha256":"unused"
        }]}).to_string().into_bytes(),
        "/wasm-only/list.json" => br#"{"list":[{"name":"retired-only","version":"1.0.0","wasm_sha256":"unused"}]}"#.to_vec(),
        "/original/services-test/main.py" => format!("# original {version}\n").into_bytes(),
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
    assert_eq!(details["source"], original);
    assert!(!run(root, &["show", "retired-only"]).await?.status.success());
    assert!(!run(root, &["source", "add", &format!("{base}/wasm-only")])
        .await?
        .status
        .success());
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

    // A failure after both Python packages have staged restores files and catalog manifests.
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
    assert!(plugins.join("services-test.py").is_file());
    success(root, &["disable", "services-test"]).await?;
    success(root, &["disable", "alpha"]).await?;
    version.store(2, Ordering::Relaxed);
    success(root, &["update"]).await?;
    let alpha = plugins.join("alpha.py.disabled");
    let second = plugins.join("services-test.py.disabled");
    assert_eq!(fs::read(&alpha)?, b"# release 2\n");
    assert_eq!(fs::read(&second)?, b"# original 2\n");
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
        second.metadata()?.modified()?,
    );
    success(root, &["update", "alpha", "services-test"]).await?;
    assert_eq!(
        before,
        (
            alpha.metadata()?.modified()?,
            second.metadata()?.modified()?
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
    // Updating the first package rolls back if another selected target is not installed.
    version.store(3, Ordering::Relaxed);
    assert!(!run(root, &["update", "alpha", "absent"])
        .await?
        .status
        .success());
    assert_eq!(fs::read(&alpha)?, b"# release 2\n");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&versions)?)?["alpha"],
        2.0
    );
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
    assert_eq!(
        success(root, &["update", "alpha"]).await?.trim(),
        "No packages to update."
    );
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

    // A missing source leaves that package untouched without blocking the rest.
    fs::write(&source, "value = 3\n")?;
    let unavailable = scratch.path().join("unavailable");
    fs::rename(&package, &unavailable)?;
    assert_eq!(
        success(&root, &["update", "hello", "library"])
            .await?
            .trim(),
        "Updated hello"
    );
    assert_eq!(fs::read(&hello)?, b"value = 3\n");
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

#[tokio::test]
async fn preferred_source_controls_fresh_installs_but_keeps_update_origins() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let version = Arc::new(AtomicUsize::new(1));
    let server = tokio::spawn(serve(
        listener,
        version.clone(),
        Arc::new(AtomicUsize::new(0)),
    ));
    let original = format!("{base}/original/");
    let extra = format!("{base}/extra/");
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/config.yml"),
        format!(
        "git_source: '{original}'\nplugin_sources: {{pyro: '{original}', modify: '{original}'}}\n"
    ),
    )?;
    success(root, &["source", "add", &extra]).await?;
    let source = |s: String| -> Result<String> {
        Ok(serde_json::from_str::<Value>(&s)?["source"]
            .as_str()
            .unwrap()
            .to_owned())
    };
    assert_eq!(
        source(success(root, &["show", "services-test"]).await?)?,
        original
    );
    success(root, &["source", "prefer", "2"]).await?;
    assert_eq!(
        source(success(root, &["show", "services-test"]).await?)?,
        extra
    );
    success(root, &["install", "services-test"]).await?;
    let file = root.join("plugins/services-test.py");
    assert_eq!(fs::read_to_string(&file)?, "# preferred 1\n");
    success(root, &["source", "prefer", "default"]).await?;
    assert_eq!(
        source(success(root, &["show", "services-test"]).await?)?,
        extra
    );
    assert_eq!(source(success(root, &["show", "alpha"]).await?)?, extra);
    version.store(2, Ordering::Relaxed);
    success(root, &["update", "services-test"]).await?;
    assert_eq!(fs::read_to_string(&file)?, "# preferred 2\n");
    success(root, &["source", "prefer", &extra]).await?;
    success(root, &["source", "del", &extra]).await?;
    version.store(3, Ordering::Relaxed);
    assert_eq!(
        success(root, &["update"]).await?.trim(),
        "No packages to update."
    );
    assert_eq!(fs::read_to_string(&file)?, "# preferred 2\n");
    success(root, &["source", "add", &extra]).await?;
    success(root, &["update", "services-test"]).await?;
    assert_eq!(fs::read_to_string(&file)?, "# preferred 3\n");
    success(root, &["remove", "services-test"]).await?;
    let urls: Vec<String> = serde_json::from_str(&success(root, &["source", "list"]).await?)?;
    assert_eq!(urls, [original, extra]);
    server.abort();
    Ok(())
}
