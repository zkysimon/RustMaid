//! The only server is a loopback fixture. All fetched plugin bodies are inert bytes.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use pagermaid_catalog::{Catalog, CatalogSource, Dialect};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::Notify,
    task::JoinHandle,
};

#[derive(Clone)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    declared: Option<usize>,
    location: Option<String>,
    gate: Option<Arc<Gate>>,
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    resume: Notify,
}

struct Fixture {
    base: String,
    routes: Arc<Mutex<BTreeMap<String, Reply>>>,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes = Arc::new(Mutex::new(BTreeMap::<String, Reply>::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let answers = routes.clone();
        let log = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let answers = answers.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut input = BufReader::new(socket);
                    let mut line = String::new();
                    input.read_line(&mut line).await.unwrap();
                    let Some(path) = line
                        .strip_prefix("GET ")
                        .and_then(|s| s.split_once(' '))
                        .map(|(path, _)| path.to_owned())
                    else {
                        return;
                    };
                    loop {
                        line.clear();
                        if input.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    log.lock().unwrap().push(path.clone());
                    let reply = answers
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or(Reply {
                            status: 404,
                            body: Vec::new(),
                            declared: Some(0),
                            location: None,
                            gate: None,
                        });
                    if let Some(gate) = reply.gate {
                        gate.entered.notify_one();
                        gate.resume.notified().await;
                    }
                    let mut socket = input.into_inner();
                    let location = reply
                        .location
                        .map(|url| format!("Location: {url}\r\n"))
                        .unwrap_or_default();
                    let length = reply
                        .declared
                        .map(|n| format!("Content-Length: {n}\r\n"))
                        .unwrap_or_default();
                    let header = format!(
                        "HTTP/1.1 {} fixture\r\n{length}{location}Connection: close\r\n\r\n",
                        reply.status
                    );
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(&reply.body).await.unwrap();
                });
            }
        });
        Self {
            base,
            routes,
            requests,
            task,
        }
    }

    fn put(&self, path: &str, status: u16, body: &[u8]) {
        self.routes.lock().unwrap().insert(
            path.to_owned(),
            Reply {
                status,
                body: body.to_vec(),
                declared: Some(body.len()),
                location: None,
                gate: None,
            },
        );
    }

    fn content_length(&self, path: &str, length: Option<usize>) {
        self.routes.lock().unwrap().get_mut(path).unwrap().declared = length;
    }

    fn redirect(&self, path: &str, url: String) {
        self.put(path, 302, b"");
        self.routes.lock().unwrap().get_mut(path).unwrap().location = Some(url);
    }

    fn feed(&self, dialect: &str, rows: Vec<Value>) {
        self.put(
            &format!("/{dialect}/list.json"),
            200,
            &serde_json::to_vec(&json!({ "list": rows })).unwrap(),
        );
    }

    fn manager(&self, root: &Path) -> Catalog {
        let source = |dialect: Dialect| {
            CatalogSource::new(dialect, &format!("{}/{}", self.base, dialect.as_str())).unwrap()
        };
        Catalog::with_sources(root, vec![source(Dialect::Pyro), source(Dialect::Modify)]).unwrap()
    }

    fn count(&self, path: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == path)
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn row(name: &str, version: impl Into<Value>) -> Value {
    json!({
        "name": name, "version": version.into(), "section": "chat", "maintainer": "fixture",
        "size": "1 KB", "supported": true, "des": "inert fixture", "des-short": "historical spelling",
        "remote_source": "https://invalid.example/", "dialect": "untrusted row",
    })
}

fn read_json(root: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(root.join(file)).unwrap()).unwrap()
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for dir in ["plugins", "data"] {
        for entry in fs::read_dir(root.join(dir)).unwrap() {
            let entry = entry.unwrap();
            assert!(
                entry.file_type().unwrap().is_file(),
                "unexpected staging directory"
            );
            files.insert(
                PathBuf::from(dir).join(entry.file_name()),
                fs::read(entry.path()).unwrap(),
            );
        }
    }
    files
}

#[tokio::test]
async fn new_source_probe_never_follows_redirects_or_fetches_retired_rows() {
    let root = tempfile::tempdir().unwrap();
    let server = Fixture::new().await;
    let manager = server.manager(root.path());
    let mut retired = row("old", 1);
    retired["wasm_sha256"] = "retired".into();
    server.feed("retired", vec![retired.clone()]);
    server.feed("target", vec![retired, row("usable", 1)]);
    server.redirect(
        "/pyro/list.json",
        format!("{}/target/list.json", server.base),
    );
    server.feed("modify", vec![]);
    assert!(manager
        .probe_source(&format!("{}/pyro/", server.base))
        .await
        .is_err());
    assert_eq!(server.count("/target/list.json"), 0);
    assert!(manager
        .probe_source(&format!("{}/retired/", server.base))
        .await
        .is_err());
    manager
        .probe_source(&format!("{}/target/", server.base))
        .await
        .unwrap();
    assert_eq!(server.count("/target/list.json"), 1);
    // Existing Python sources (unlike new-source probes) may follow an approved redirect.
    let list = manager.list().await.unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].qualified_name.ends_with(":usable"));
    assert_eq!(server.count("/target/list.json"), 2);
    assert_eq!(server.count("/target/old/main.py"), 0);
}

#[tokio::test]
async fn indexes_preserve_source_order_web_identity_and_cached_search() {
    let root = tempfile::tempdir().unwrap();
    let server = Fixture::new().await;
    server.feed(
        "pyro",
        vec![
            row("same", "9"),
            row("only_pyro", 2),
            row("same", 999),
            row("../outside", 5),
            row("..\\escape", 1),
            row("__init__", 1),
            row("con.txt", 1),
            json!({}),
        ],
    );
    server.feed("modify", vec![row("same", "1.01"), row("only_modify", 1)]);
    let manager = server.manager(root.path());
    assert!(manager.discover().await.unwrap().is_empty());
    assert!(manager.install("../outside").await.is_err());
    assert!(manager.install("modify:C:\\escape").await.is_err());
    assert!(server.requests.lock().unwrap().is_empty());

    let plugins = manager.list().await.unwrap();
    assert_eq!(
        plugins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["pyro:same", "only_pyro", "modify:same", "only_modify"]
    );
    assert_eq!(plugins[0].version, Some(9.0));
    assert_eq!(plugins[2].des_short, "historical spelling");
    assert_eq!(plugins[3].remote_source, format!("{}/modify/", server.base));
    assert_eq!(plugins[3].qualified_name, "modify:only_modify");
    assert_eq!(
        manager.search("^(PYRO|modify):same$").await.unwrap().len(),
        2
    );
    assert!(manager.search("[").await.is_err());
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/list.json"), 1);
}

#[tokio::test]
async fn update_preserves_disabled_file_installed_url_and_explicit_loader_choice() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("same", 9)]);
    server.feed("modify", vec![row("same", 1)]);
    server.put("/modify/same/main.py", 200, b"# modify\r\n");
    let manager = server.manager(root);
    let installed = manager.install("modify:same").await.unwrap();
    assert_eq!(
        installed.origin.as_ref().unwrap().url,
        Some(format!("{}/modify/", server.base))
    );
    assert_eq!(
        fs::read(root.join("plugins/same.py")).unwrap(),
        b"# modify\r\n"
    );
    assert!(manager.remove("pyro:same").await.is_err());
    manager.set_enabled("modify:same", false).await.unwrap();
    fs::write(
        root.join("data/plugin_dialects.json"),
        br#"{"same":"pyro","private":"modify"}"#,
    )
    .unwrap();
    drop(manager);

    server.feed("modify", vec![row("same", 2)]);
    server.put("/modify/same/main.py", 200, b"# update\r\n");
    let manager = server.manager(root);
    let listing = manager.list().await.unwrap();
    assert!(!listing[0].installed);
    assert!(listing[1].installed && listing[1].update_available && !listing[1].status);
    assert!(manager.update("pyro:same").await.is_err());
    let updated = manager.update("same").await.unwrap().unwrap();
    assert!(!updated.status);
    assert_eq!(updated.dialect, Some(Dialect::Pyro));
    assert_eq!(updated.origin.unwrap().dialect, Dialect::Modify);
    assert_eq!(read_json(root, "plugins/version.json")["same"], 2.0);
    assert_eq!(
        read_json(root, "data/plugin_dialects.json"),
        json!({"same":"pyro","private":"modify"})
    );
    assert!(!root.join("plugins/same.py").exists());
    assert_eq!(
        fs::read(root.join("plugins/same.py.disabled")).unwrap(),
        b"# update\r\n"
    );
    assert!(manager.update("modify:same").await.unwrap().is_none());
    server.put("/modify/list.json", 503, b"unavailable");
    manager.refresh().await.unwrap();
    assert_eq!(
        manager.unavailable_sources().await[0].dialect,
        Dialect::Modify
    );
    assert!(manager.update("same").await.is_err());
    assert!(manager.update("pyro:same").await.is_err());
    assert_eq!(server.count("/pyro/same/main.py"), 0);
    manager.remove("modify:same").await.unwrap();
    assert_eq!(
        read_json(root, "data/plugin_dialects.json"),
        json!({"same":"pyro","private":"modify"})
    );
    assert!(manager.discover().await.unwrap().is_empty());
}

#[tokio::test]
async fn verified_python_infers_backend_independently_from_the_pinned_download_source() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    let primary = "/pyro/same/main.py";
    let alternate = "/modify/same/main.py";
    let original = b"from telethon import events\n";
    let new = b"from pyrogram import filters\n";
    server.feed("pyro", vec![row("same", 1)]);
    server.feed("modify", vec![row("same", 99)]);
    server.put(primary, 200, original);
    server.put(alternate, 200, b"# alternate catalog files");
    let manager = server.manager(root);
    let installed = manager.install("same").await.unwrap();
    assert_eq!(installed.dialect, Some(Dialect::Modify));
    let origin = installed.origin.unwrap();
    assert_eq!(origin.dialect, Dialect::Pyro);
    assert_eq!(
        origin.url.as_deref(),
        Some(format!("{}/pyro/", server.base).as_str())
    );
    let bytes_before = tree(root);
    assert!(manager
        .install_matching_document("same", new)
        .await
        .is_err());
    assert!(manager.installed_file("modify:same").await.is_err());
    assert_eq!(tree(root), bytes_before);
    assert_eq!(
        read_json(root, "data/plugin_catalog_sources.json")["same"]["dialect"],
        "pyro"
    );
    assert_eq!(
        read_json(root, "data/plugin_dialects.json")["same"],
        "modify"
    );
    manager.set_enabled("same", false).await.unwrap();
    let before_update = tree(root);

    server.feed("pyro", vec![row("same", 2)]);
    server.put(primary, 200, new);
    manager.refresh().await.unwrap();
    let applied = manager.update_reversible("same").await.unwrap();
    assert_eq!(applied.plugin.dialect, Some(Dialect::Pyro));
    assert_eq!(applied.plugin.origin.as_ref(), Some(&origin));
    assert!(!applied.plugin.status);
    assert_eq!(read_json(root, "data/plugin_dialects.json")["same"], "pyro");
    applied.rollback().await.unwrap();
    assert_eq!(tree(root), before_update);

    server.feed("pyro", vec![row("same", 3)]);
    server.put(primary, 200, b"# no strong dialect hints");
    manager.refresh().await.unwrap();
    let applied = manager.update("same").await.unwrap().unwrap();
    assert_eq!(applied.dialect, Some(Dialect::Modify));
    assert_eq!(applied.origin.unwrap(), origin);
    assert!(!applied.status);
    assert_eq!(server.count(alternate), 0);
    let active_source = manager.installed_file("pyro:same").await.unwrap();
    assert_eq!(active_source.1, b"# no strong dialect hints");
    fs::write(root.join("plugins/same.py.disabled"), original).unwrap();
    assert!(manager.installed_file("same").await.is_err());
    server.feed("pyro", vec![row("same", 4)]);
    manager.refresh().await.unwrap();
    assert!(manager.update("same").await.is_err());
    assert_eq!(
        fs::read(root.join("plugins/same.py.disabled")).unwrap(),
        original
    );
}

#[tokio::test]
async fn flat_layout_uses_encoded_segment_only_after_404_and_failed_fetch_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![]);
    server.feed("modify", vec![row("old flat#1", 2)]);
    let flat = "/modify/old%20flat%231.py";
    let nested = "/modify/old%20flat%231/main.py";
    server.put(flat, 200, b"# bytes \xff\r\n");
    let manager = server.manager(root);
    manager.install("old flat#1").await.unwrap();
    manager.set_enabled("old flat#1", false).await.unwrap();
    assert_eq!(
        fs::read(root.join("plugins/old flat#1.py.disabled")).unwrap(),
        b"# bytes \xff\r\n"
    );
    let before = tree(root);
    server.put(nested, 503, b"temporary error");
    assert!(manager.install("modify:old flat#1").await.is_err());
    assert_eq!(server.count(flat), 1);
    assert_eq!(server.count(nested), 2);
    assert_eq!(tree(root), before);
    server.put(nested, 200, b"# incomplete");
    server.content_length(nested, Some(b"# incomplete".len() + 40));
    assert!(manager.install("modify:old flat#1").await.is_err());
    assert_eq!(tree(root), before);
}

#[tokio::test]
async fn premerge_version_only_disabled_file_is_disambiguated_without_a_python_runtime() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("history", 19), row("manual", 3)]);
    server.feed("modify", vec![row("history", "1.5")]);
    server.put("/modify/history/main.py", 200, b"# upgraded\n");
    let manager = server.manager(root);
    fs::write(
        root.join("plugins/history.py.disabled"),
        b"if False:\n from telethon import events\n",
    )
    .unwrap();
    fs::write(
        root.join("plugins/version.json"),
        b"\xef\xbb\xbf{\"history\":\"0.5\",\"unrelated\":0}",
    )
    .unwrap();
    fs::write(root.join("plugins/manual.py"), b"# private\n").unwrap();
    fs::write(
        root.join("data/plugin_origins.json"),
        br#"{"unrelated":"pyro"}"#,
    )
    .unwrap();
    let locals = manager.discover().await.unwrap();
    assert_eq!(locals[0].dialect, Some(Dialect::Modify));
    assert!(!locals[0].status);
    assert!(!locals[1].installed);
    assert!(manager.install("manual").await.is_err());
    assert_eq!(server.count("/pyro/manual/main.py"), 0);
    manager.update("history").await.unwrap().unwrap();
    assert_eq!(server.count("/pyro/history/main.py"), 0);
    assert_eq!(
        read_json(root, "plugins/version.json"),
        json!({"history":1.5,"unrelated":0})
    );
    assert_eq!(
        read_json(root, "data/plugin_origins.json"),
        json!({"unrelated":"pyro"})
    );
    assert_eq!(
        fs::read(root.join("plugins/manual.py")).unwrap(),
        b"# private\n"
    );
}

#[tokio::test]
async fn rollback_restores_exact_original_bytes_and_absence_and_merges_unrelated_edits() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("a", 1)]);
    server.feed("modify", vec![row("a", 3)]);
    server.put("/pyro/a/main.py", 200, b"# A");
    server.put("/modify/a/main.py", 200, b"# B");
    let manager = server.manager(root);
    fs::write(
        root.join("plugins/version.json"),
        b"\xef\xbb\xbf{ \"old\": \"2.0\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("data/plugin_origins.json"),
        b"{ \"a\" : \"modify\" }\n",
    )
    .unwrap();
    let original = tree(root);
    manager
        .install_reversible("pyro:a")
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    assert_eq!(tree(root), original);

    manager.install("pyro:a").await.unwrap();
    manager.set_enabled("a", false).await.unwrap();
    let before = tree(root);
    manager
        .install_reversible("modify:a")
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    assert_eq!(tree(root), before);
    let applied = manager.install_reversible("modify:a").await.unwrap();
    fs::write(
        root.join("plugins/version.json"),
        br#"{"old":"2.0","a":3.0,"outside":"4"}"#,
    )
    .unwrap();
    applied.rollback().await.unwrap();
    assert_eq!(
        read_json(root, "plugins/version.json"),
        json!({"old":"2.0","a":1.0,"outside":"4"})
    );
    assert_eq!(
        fs::read(root.join("plugins/a.py.disabled")).unwrap(),
        b"# A"
    );

    let applied = manager.install_reversible("modify:a").await.unwrap();
    fs::write(root.join("plugins/a.py.disabled"), b"# user replacement").unwrap();
    assert!(applied.rollback().await.is_err());
    assert_eq!(
        fs::read(root.join("plugins/a.py.disabled")).unwrap(),
        b"# user replacement"
    );
}

#[tokio::test]
async fn removing_during_fetch_wins_and_two_existing_files_are_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("a", 1)]);
    server.feed("modify", vec![]);
    server.put("/pyro/a/main.py", 200, b"# one");
    let manager = server.manager(root);
    manager.install("a").await.unwrap();
    server.feed("pyro", vec![row("a", 2)]);
    manager.refresh().await.unwrap();
    let gate = Arc::new(Gate::default());
    server
        .routes
        .lock()
        .unwrap()
        .get_mut("/pyro/a/main.py")
        .unwrap()
        .gate = Some(gate.clone());
    let pending = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.update("a").await })
    };
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    manager.remove("a").await.unwrap();
    gate.resume.notify_one();
    assert!(pending.await.unwrap().is_err());
    assert!(!root.join("plugins/a.py").exists());
    assert_eq!(read_json(root, "plugins/version.json"), json!({}));

    fs::write(root.join("plugins/a.py"), b"# active").unwrap();
    fs::write(root.join("plugins/a.py.disabled"), b"# disabled").unwrap();
    let original = tree(root);
    assert!(manager.install("a").await.is_err());
    assert!(manager.set_enabled("a", true).await.is_err());
    assert!(manager.remove("a").await.is_err());
    assert_eq!(tree(root), original);
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_directory_plugin_and_manifest_symlinks() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("x", 1)]);
    server.feed("modify", vec![]);
    server.put("/pyro/x/main.py", 200, b"# inert");
    let manager = server.manager(root);
    let private = outside.path().join("private");
    fs::write(&private, b"{}").unwrap();
    symlink(&private, root.join("plugins/x.py")).unwrap();
    assert!(manager.install("x").await.is_err());
    assert!(manager.remove("x").await.is_err());
    fs::remove_file(root.join("plugins/x.py")).unwrap();
    symlink(&private, root.join("plugins/version.json")).unwrap();
    assert!(manager.install("x").await.is_err());
    fs::remove_file(root.join("plugins/version.json")).unwrap();
    fs::rename(root.join("plugins"), root.join("previous")).unwrap();
    symlink(outside.path(), root.join("plugins")).unwrap();
    assert!(manager.install("x").await.is_err());
    assert_eq!(fs::read(private).unwrap(), b"{}");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    assert_eq!(server.count("/pyro/x/main.py"), 0);
}

#[tokio::test]
async fn edits_and_pins_survive_updates_and_missing_files_keep_their_catalog_for_reinstall() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("same", 9)]);
    server.feed("modify", vec![row("same", 1)]);
    server.put("/pyro/same/main.py", 200, b"# pyro");
    server.put("/modify/same/main.py", 200, b"# original");
    let manager = server.manager(root);
    manager.install("modify:same").await.unwrap();
    fs::write(root.join("plugins/same.py"), b"# local changes").unwrap();
    server.feed("modify", vec![row("same", 2)]);
    manager.refresh().await.unwrap();
    let before = tree(root);
    assert!(manager.update("same").await.is_err());
    assert!(manager.install("pyro:same").await.is_err());
    assert!(manager.remove_reversible("modify:same").await.is_err());
    assert_eq!(tree(root), before);
    assert_eq!(server.count("/modify/same/main.py"), 1);
    assert_eq!(server.count("/pyro/same/main.py"), 0);

    fs::remove_file(root.join("plugins/same.py")).unwrap();
    assert!(manager.update("same").await.is_err());
    let restored = manager.install("same").await.unwrap();
    assert_eq!(restored.origin.unwrap().dialect, Dialect::Modify);
    fs::write(root.join("plugins/version.json"), br#"{"same":"0"}"#).unwrap();
    let before = tree(root);
    assert!(manager.update("same").await.unwrap().is_none());
    assert_eq!(tree(root), before);
}

#[tokio::test]
async fn independent_managers_do_not_lose_records_of_parallel_installs() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("one", 1)]);
    server.feed("modify", vec![row("two", 2)]);
    server.put("/pyro/one/main.py", 200, b"# one");
    server.put("/modify/two/main.py", 200, b"# two");
    let a = server.manager(root);
    let b = server.manager(root);
    let (one, two) = tokio::join!(a.install("one"), b.install("two"));
    one.unwrap();
    two.unwrap();
    assert_eq!(
        read_json(root, "plugins/version.json"),
        json!({"one":1.0,"two":2.0})
    );
    assert_eq!(
        read_json(root, "data/plugin_dialects.json"),
        json!({"one":"pyro","two":"modify"})
    );
}

#[tokio::test]
async fn remote_uninstall_checks_origin_not_loader_and_preserves_manual_state() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    let manager = server.manager(root);
    let code = root.join("plugins/old.py.disabled");
    fs::write(&code, b"# old bytes\r\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&code, fs::Permissions::from_mode(0o640)).unwrap();
    }
    fs::write(root.join("plugins/local.py"), b"# private").unwrap();
    fs::write(
        root.join("plugins/version.json"),
        br#"{ "old": "1", "other": 9 }"#,
    )
    .unwrap();
    fs::write(
        root.join("data/plugin_origins.json"),
        br#"{ "old":"pyro","other":"modify" }"#,
    )
    .unwrap();
    fs::write(
        root.join("data/plugin_dialects.json"),
        br#"{ "old":"modify","other":"pyro" }"#,
    )
    .unwrap();
    let origins = root.join("data/plugin_catalog_sources.json");
    let record = |url: String| {
        json!({"old":{"dialect":"pyro","url":url},"other":{"dialect":"modify","url":"https://other.example/"}}).to_string()
    };
    fs::write(&origins, record(format!("{}/modify/", server.base))).unwrap();
    let invalid = tree(root);
    assert!(manager.remove_reversible("pyro:old").await.is_err());
    assert_eq!(tree(root), invalid);
    fs::write(&origins, record(format!("{}/pyro/", server.base))).unwrap();
    let before = tree(root);
    assert!(manager.remove_reversible("old").await.is_err());
    assert!(manager.remove_reversible("modify:old").await.is_err());
    assert!(manager.remove_reversible("pyro:local").await.is_err());
    assert_eq!(tree(root), before);

    let applied = manager.remove_reversible("pyro:old").await.unwrap();
    assert!(applied.changed());
    assert!(!applied.plugin.status);
    assert!(!code.exists());
    assert_eq!(read_json(root, "plugins/version.json"), json!({"other":9}));
    assert_eq!(
        read_json(root, "data/plugin_origins.json"),
        json!({"other":"modify"})
    );
    assert_eq!(
        read_json(root, "data/plugin_dialects.json"),
        json!({"old":"modify","other":"pyro"})
    );
    assert_eq!(
        read_json(root, "data/plugin_catalog_sources.json"),
        json!({"other":{"dialect":"modify","url":"https://other.example/"}})
    );
    applied.rollback().await.unwrap();
    assert_eq!(tree(root), before);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&code).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
    manager
        .remove_reversible("pyro:old")
        .await
        .unwrap()
        .accept();
    assert!(!code.exists());
    assert_eq!(
        fs::read(root.join("plugins/local.py")).unwrap(),
        b"# private"
    );
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn uninstall_preserves_overrides_that_predate_a_catalog_install() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("same", 1), row("auto", 1)]);
    server.feed("modify", vec![]);
    server.put("/pyro/same/main.py", 200, b"# same");
    server.put("/pyro/auto/main.py", 200, b"# auto");
    let manager = server.manager(root);
    fs::write(
        root.join("data/plugin_dialects.json"),
        br#"{"same":"pyro"}"#,
    )
    .unwrap();
    manager.install("pyro:same").await.unwrap();
    manager.install("pyro:auto").await.unwrap();
    drop(manager);
    let manager = server.manager(root);
    manager
        .remove_reversible("pyro:same")
        .await
        .unwrap()
        .accept();
    manager
        .remove_reversible("pyro:auto")
        .await
        .unwrap()
        .accept();
    assert_eq!(
        read_json(root, "data/plugin_dialects.json"),
        json!({"same":"pyro"})
    );
}

#[tokio::test]
async fn update_scope_reads_each_recorded_source_once_and_never_queries_unneeded_mirrors() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("a", 99), row("b", 99)]);
    server.feed("modify", vec![row("a", 1), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# first A");
    server.put("/modify/b/main.py", 200, b"# first B");
    let manager = server.manager(root);
    manager.install("modify:a").await.unwrap();
    manager.install("modify:b").await.unwrap();
    manager.set_enabled("b", false).await.unwrap();
    server.feed("modify", vec![row("a", 2), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# next A");

    let original = server.manager(root);
    let updates = original.scope_updates(&["a", "b"]).await;
    assert_eq!(server.count("/modify/list.json"), 1, "scope is offline");
    assert_eq!(
        updates.lookup("a").await.unwrap().unwrap().dialect,
        Dialect::Modify
    );
    assert!(updates.update("a").await.unwrap().is_some());
    assert!(!updates.lookup("b").await.unwrap().unwrap().update_available);
    assert!(updates.update("b").await.unwrap().is_none());
    assert!(updates.update("pyro:a").await.is_err());
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/list.json"), 2);
    assert_eq!(server.count("/modify/a/main.py"), 2);
    assert_eq!(server.count("/modify/b/main.py"), 1);
    assert_eq!(server.count("/pyro/a/main.py"), 0);
    assert_eq!(
        read_json(root, "plugins/version.json"),
        json!({"a":2.0,"b":1.0})
    );
    assert!(root.join("plugins/b.py.disabled").exists());

    // The scoped partial index is not reused by normal search/install.
    assert_eq!(original.list().await.unwrap().len(), 4);
    assert_eq!(server.count("/pyro/list.json"), 2);
    assert_eq!(server.count("/modify/list.json"), 3);
}

#[tokio::test]
async fn update_scope_uses_first_matching_feed_for_old_originless_installs() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("a", 9)]);
    server.feed("modify", vec![row("a", 1), row("older", 2)]);
    server.put("/modify/a/main.py", 200, b"# first A");
    server.put("/modify/older/main.py", 200, b"# next old");
    let manager = server.manager(root);
    manager.install("modify:a").await.unwrap();
    fs::write(
        root.join("plugins/older.py"),
        b"if False:\n from telethon import events\n",
    )
    .unwrap();
    fs::write(root.join("plugins/version.json"), br#"{"a":1,"older":1}"#).unwrap();

    let updates = server.manager(root).scope_updates(&["a", "older"]).await;
    assert!(updates.update("older").await.unwrap().is_some());
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/list.json"), 2);
    assert_eq!(server.count("/modify/older/main.py"), 1);
}

#[tokio::test]
async fn originless_current_keeps_metadata_and_ignores_unrelated_slow_feed() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    let manager = server.manager(root);
    fs::write(root.join("plugins/old.py"), b"from telethon import events").unwrap();
    fs::write(root.join("plugins/version.json"), br#"{"old":1}"#).unwrap();
    let before = tree(root);
    server.feed("modify", vec![row("old", 1)]);
    server.feed("pyro", vec![row("old", 99)]);
    // Both primary and unrelated feeds blocked at first. The grace interval
    // starts the missing candidates, but a valid preferred row means the
    // unrelated feed cannot delay completion, even with its response pending.
    let gate = Arc::new(Gate::default());
    let other = Arc::new(Gate::default());
    {
        let mut routes = server.routes.lock().unwrap();
        routes.get_mut("/modify/list.json").unwrap().gate = Some(gate.clone());
        routes.get_mut("/pyro/list.json").unwrap().gate = Some(other.clone());
    }
    let updates = manager.scope_updates(&["old"]).await;
    let update = tokio::spawn(async move { updates.update("old").await });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), other.entered.notified())
        .await
        .unwrap();
    gate.resume.notify_one();
    assert!(tokio::time::timeout(Duration::from_secs(3), update)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .is_none());
    assert_eq!(tree(root), before);
    assert_eq!(server.count("/modify/list.json"), 1);
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/old/main.py"), 0);
    assert_eq!(server.count("/pyro/old/main.py"), 0);
    other.resume.notify_one();
}

#[tokio::test]
async fn originless_missing_preferred_row_completes_index_without_refetching() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("first", vec![row("unrelated", 3)]);
    server.feed("mirror", vec![row("old", 2)]);
    server.feed("pyro", vec![row("old", 99)]);
    server.put("/mirror/old/main.py", 200, b"# updated");
    let manager = Catalog::with_sources(
        root,
        [
            CatalogSource::new(Dialect::Modify, &format!("{}/first", server.base)).unwrap(),
            CatalogSource::new(Dialect::Pyro, &format!("{}/pyro", server.base)).unwrap(),
            CatalogSource::new(Dialect::Modify, &format!("{}/mirror", server.base)).unwrap(),
        ]
        .to_vec(),
    )
    .unwrap();
    fs::write(root.join("plugins/old.py"), b"from telethon import events").unwrap();
    fs::write(root.join("plugins/version.json"), br#"{"old":1}"#).unwrap();
    let updates = manager.scope_updates(&["old"]).await;
    let offer = updates.lookup("old").await.unwrap().unwrap();
    assert_eq!(offer.remote_source, format!("{}/mirror/", server.base));
    assert!(updates.update("old").await.unwrap().is_some());
    assert_eq!(server.count("/first/list.json"), 1);
    assert_eq!(server.count("/mirror/list.json"), 1);
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/mirror/old/main.py"), 1);
    assert_eq!(server.count("/pyro/old/main.py"), 0);
}

#[tokio::test]
async fn originless_scope_keeps_unavailable_feed_and_dialect_change_safety() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    let manager = server.manager(root);
    fs::write(root.join("plugins/old.py"), b"from telethon import events").unwrap();
    fs::write(root.join("plugins/version.json"), br#"{"old":1}"#).unwrap();
    server.feed("pyro", vec![row("old", 99)]);
    server.put("/modify/list.json", 503, b"unavailable");
    let before = tree(root);
    let scope = manager.scope_updates(&["old"]).await;
    assert!(scope.lookup("old").await.unwrap().is_none());
    assert!(scope.update("old").await.is_err());
    assert_eq!(tree(root), before);
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/list.json"), 1);
    server.feed("modify", vec![row("old", 2)]);
    let changed = manager.scope_updates(&["old"]).await;
    fs::write(root.join("plugins/old.py"), b"from pyrogram import Client").unwrap();
    assert!(changed.lookup("old").await.is_err());
    assert!(changed.update("old").await.is_err());
    assert_eq!(server.count("/modify/old/main.py"), 0);
    assert_eq!(server.count("/pyro/old/main.py"), 0);
}

#[tokio::test]
async fn update_scope_reuses_failed_feed_and_refuses_changed_origin() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("a", 99)]);
    server.feed("modify", vec![row("a", 1), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# first A");
    server.put("/modify/b/main.py", 200, b"# first B");
    let manager = server.manager(root);
    manager.install("modify:a").await.unwrap();
    manager.install("modify:b").await.unwrap();

    let failed = server.manager(root).scope_updates(&["a", "b"]).await;
    server.put("/modify/list.json", 503, b"unavailable");
    assert!(failed.lookup("a").await.is_err());
    assert!(failed.lookup("b").await.is_err());
    assert_eq!(server.count("/modify/list.json"), 2);
    assert_eq!(server.count("/pyro/list.json"), 1);
    server.feed("modify", vec![row("a", 2), row("b", 2)]);

    // Simulate an external manifest edit after the safe update scope was chosen.
    let changed = server.manager(root).scope_updates(&["a", "b"]).await;
    let path = root.join("data/plugin_catalog_sources.json");
    let mut records: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    records["a"]["url"] = json!(format!("{}/pyro/", server.base));
    records["a"]["dialect"] = json!("pyro");
    fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
    assert!(changed.lookup("a").await.is_err());
    assert!(changed.update("a").await.is_err());
    assert_eq!(server.count("/modify/a/main.py"), 1);
    assert_eq!(server.count("/pyro/a/main.py"), 0);
    assert_eq!(fs::read(root.join("plugins/a.py")).unwrap(), b"# first A");
}

#[tokio::test]
async fn scoped_prefetch_is_bounded_read_only_and_consumed_without_refetch() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    let names = ["a", "b", "c", "d", "e", "f", "unchanged"];
    server.feed("pyro", vec![row("a", 99)]);
    server.feed("modify", names.iter().map(|name| row(name, 1)).collect());
    for name in names {
        server.put(&format!("/modify/{name}/main.py"), 200, b"# old");
    }
    let manager = server.manager(root);
    for name in names {
        manager.install(&format!("modify:{name}")).await.unwrap();
    }
    manager.set_enabled("b", false).await.unwrap();
    let before = tree(root);
    server.feed(
        "modify",
        names
            .iter()
            .map(|name| row(name, if *name == "unchanged" { 1 } else { 2 }))
            .collect(),
    );
    let mut gates = Vec::new();
    for name in &names[..6] {
        let path = format!("/modify/{name}/main.py");
        server.put(&path, 200, b"# new");
        let gate = Arc::new(Gate::default());
        server.routes.lock().unwrap().get_mut(&path).unwrap().gate = Some(gate.clone());
        gates.push(gate);
    }
    let scoped = server.manager(root).scope_updates(&names).await;
    let work = scoped.clone();
    let pending = tokio::spawn(async move {
        work.prefetch_updates().await;
    });
    // The first four can enter while all their responses are held open;
    // no fifth request may be issued before one has completed.
    for gate in &gates[..4] {
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
    }
    assert_eq!(tree(root), before, "downloads are not staged");
    assert_eq!(server.count("/modify/e/main.py"), 1);
    assert_eq!(server.count("/modify/f/main.py"), 1);
    gates[0].resume.notify_one();
    tokio::time::timeout(Duration::from_secs(3), gates[4].entered.notified())
        .await
        .unwrap();
    assert_eq!(server.count("/modify/f/main.py"), 1);
    gates[1].resume.notify_one();
    tokio::time::timeout(Duration::from_secs(3), gates[5].entered.notified())
        .await
        .unwrap();
    for gate in &gates[2..] {
        gate.resume.notify_one();
    }
    pending.await.unwrap();
    assert_eq!(
        tree(root),
        before,
        "buffering the contents cannot publish them"
    );
    assert_eq!(server.count("/pyro/list.json"), 1);
    assert_eq!(server.count("/modify/list.json"), 2);
    assert_eq!(server.count("/modify/unchanged/main.py"), 1);

    // Fresh file verification wins even though a new candidate was prefetched.
    fs::write(root.join("plugins/a.py"), b"# local edit").unwrap();
    assert!(scoped.update("a").await.is_err());
    assert_eq!(
        fs::read(root.join("plugins/a.py")).unwrap(),
        b"# local edit"
    );
    for name in &names[1..6] {
        assert!(scoped.update(name).await.unwrap().is_some());
    }
    assert!(scoped.update("unchanged").await.unwrap().is_none());
    for name in &names[..6] {
        assert_eq!(
            server.count(&format!("/modify/{name}/main.py")),
            2,
            "{name} fetched once per version"
        );
    }
    assert_eq!(server.count("/modify/unchanged/main.py"), 1);
    assert!(root.join("plugins/b.py.disabled").is_file());
    assert!(!root.join("plugins/b.py").exists());
    assert_eq!(
        fs::read(root.join("plugins/b.py.disabled")).unwrap(),
        b"# new"
    );
}

#[tokio::test]
async fn scoped_prefetch_does_not_download_when_only_one_version_is_newer() {
    let root = tempfile::tempdir().unwrap();
    let server = Fixture::new().await;
    server.feed("pyro", vec![]);
    server.feed("modify", vec![row("a", 1), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# a");
    server.put("/modify/b/main.py", 200, b"# b");
    let initial = server.manager(root.path());
    initial.install("modify:a").await.unwrap();
    initial.install("modify:b").await.unwrap();
    server.feed("modify", vec![row("a", 2), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# next a");
    let scoped = server.manager(root.path()).scope_updates(&["a", "b"]).await;
    scoped.prefetch_updates().await;
    assert_eq!(server.count("/modify/a/main.py"), 1);
    assert_eq!(server.count("/modify/b/main.py"), 1);
    assert!(scoped.update("a").await.unwrap().is_some());
    assert!(scoped.update("b").await.unwrap().is_none());
    assert_eq!(server.count("/modify/a/main.py"), 2);
    assert_eq!(server.count("/modify/b/main.py"), 1);
}

#[tokio::test]
async fn prefetched_failure_is_not_retried_and_cancelled_changes_can_restore() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = Fixture::new().await;
    server.feed("pyro", vec![]);
    server.feed("modify", vec![row("a", 1), row("b", 1)]);
    server.put("/modify/a/main.py", 200, b"# a");
    server.put("/modify/b/main.py", 200, b"# b");
    let initial = server.manager(root);
    initial.install("modify:a").await.unwrap();
    initial.install("modify:b").await.unwrap();
    let before = tree(root);
    server.feed("modify", vec![row("a", 2), row("b", 2)]);
    server.put("/modify/a/main.py", 200, b"# next a");
    server.put("/modify/b/main.py", 503, b"unavailable");
    let scoped = server.manager(root).scope_updates(&["a", "b"]).await;
    scoped.prefetch_updates().await;
    assert_eq!(tree(root), before);
    let staged = scoped.update_reversible("a").await.unwrap();
    assert!(staged.changed());
    assert!(scoped.update_reversible("b").await.is_err());
    drop(staged);
    assert_eq!(tree(root), before);
    assert_eq!(server.count("/modify/a/main.py"), 2);
    assert_eq!(server.count("/modify/b/main.py"), 2);
}
