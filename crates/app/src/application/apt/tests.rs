use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance, transport::Transport};
use async_trait::async_trait;
use pagermaid_catalog::Dialect;
use pagermaid_model::Action;
use std::{
    fs,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

#[derive(Default)]
struct Mock(Mutex<Vec<Action>>);

#[async_trait]
impl Transport for Mock {
    async fn invoke(&self, action: Action) -> Result<Value> {
        ensure!(
            action.op == "edit",
            "unexpected transport call: {}",
            action.op
        );
        self.0.lock().unwrap().push(action);
        Ok(Value::Null)
    }
}

fn event(text: &str) -> Event {
    serde_json::from_value(json!({"id":13,"chat_id":-7,"sender_id":3,"outgoing":true,"kind":"message","topic_id":2,"text":text,"raw":{"self_id":3}})).unwrap()
}
fn command(id: u64, method: &str, parts: &[&str], stage: bool) -> Action {
    Action {
        op: "pagermaid.command".into(),
        chat_id: 987,
        message_id: Some(777),
        text: String::new(),
        extra: json!({"packet_id":id,"method":method,"params":{"arguments":parts.join(" "),"parameters":parts,"stage_file":stage}}),
    }
}

#[tokio::test]
async fn owner_packet_controls_file_selection_destination_and_single_publication() -> Result<()> {
    let root = tempfile::tempdir()?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(Instance::open(root.path())?, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let gen = runtime.generation().await?;
    let endpoint = WorkerEndpoint {
        worker_updates: gen.worker_updates.clone(),
        runtime: Arc::downgrade(&runtime),
        account: rpc.clone(),
    };
    fs::create_dir(root.path().join("downloads"))?;
    let path = "downloads/sample.py.disabled";
    let source = root.path().join(path);
    let installed = root.path().join("plugins/sample.py.disabled");
    let bytes = b"import telethon\nraise AssertionError('staging executed the package')\n";
    fs::write(&source, bytes)?;
    let pin = |ev: Event| runtime.deliveries.pin(Arc::new(ev), gen.clone());
    let owner_move = format!(",apt move {path}");
    for ev in [
        event(",unrelated"),
        Event {
            outgoing: false,
            ..event(&owner_move)
        },
        Event {
            sender_id: 99,
            ..event(&owner_move)
        },
        Event {
            raw: Some(json!({"forwarded":true})),
            ..event(&owner_move)
        },
    ] {
        let p = pin(ev)?;
        assert!(endpoint
            .invoke(command(p.id, "apt.move", &[path], true))
            .await
            .is_err());
        assert!(!installed.exists());
    }
    for disabled in ["apt", "apt.move"] {
        runtime
            .builtins
            .services()
            .set_config("disabled_cmd", &json!([disabled]))?;
        let blocked = pin(event(&owner_move))?;
        assert!(endpoint
            .invoke(command(blocked.id, "apt.move", &[path], true))
            .await
            .is_err());
        assert!(source.is_file() && !installed.exists());
    }
    runtime
        .builtins
        .services()
        .set_config("disabled_cmd", &json!([]))?;
    let p = pin(event(&owner_move))?;
    assert!(endpoint
        .invoke(command(p.id, "apt.move", &["data/not-a-package.py"], true))
        .await
        .is_err());
    let busy = runtime.reload_lock.lock().await;
    assert!(endpoint
        .invoke(command(p.id, "apt.move", &[path], true))
        .await
        .is_err());
    drop(busy);
    assert!(endpoint
        .invoke(command(p.id, "apt.move", &[path], true))
        .await?
        .is_null());
    assert!(!source.exists());
    assert_eq!(fs::read(&installed)?, bytes);
    assert!(rpc.0.lock().unwrap().is_empty());
    let act = command(p.id, "apt.move", &[path], false);
    let (a, b) = tokio::join!(endpoint.invoke(act.clone()), endpoint.invoke(act));
    assert_eq!(a?["handled"], true);
    assert_eq!(b?["handled"], true);
    let id = p.id;
    drop(p);
    assert!(endpoint
        .invoke(command(id, "apt.move", &[path], true))
        .await
        .is_err());
    {
        let actions = rpc.0.lock().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!((actions[0].chat_id, actions[0].message_id), (-7, Some(13)));
        assert_eq!(actions[0].extra["topic_id"], 2);
    }
    let p = pin(event(",apt remove modify:sample"))?;
    assert!(endpoint
        .invoke(command(p.id, "apt.remove", &["pyro:sample"], false))
        .await
        .is_err());
    endpoint
        .invoke(command(p.id, "apt.remove", &["modify:sample"], true))
        .await?;
    let removed = command(p.id, "apt.remove", &["modify:sample"], false);
    endpoint.invoke(removed.clone()).await?;
    endpoint.invoke(removed).await?;
    assert!(!installed.exists());
    assert_eq!(rpc.0.lock().unwrap().len(), 2);
    drop(p);
    fs::write(&source, bytes)?;
    runtime.dispatch(event(&owner_move)).await?;
    assert_eq!(fs::read(&installed)?, bytes);
    assert_eq!(
        rpc.0.lock().unwrap().len(),
        3,
        "the apt fallback must not run as well as its child"
    );
    runtime.close_plugins().await?;
    Ok(())
}

async fn serve(
    response: impl Fn(&str) -> Option<Vec<u8>> + Send + 'static,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut r = BufReader::new(socket);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            loop {
                line.clear();
                if r.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let (status, body) = match response(&path) {
                Some(bytes) => ("200 OK", bytes),
                None => ("404 Not Found", Vec::new()),
            };
            let socket = r.get_mut();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(&body).await.unwrap();
        }
    });
    Ok((base, server))
}

async fn mock_feed() -> Result<(String, tokio::task::JoinHandle<()>)> {
    serve(|path| Some(match path {
        "/pyro/list.json" | "/modify/list.json" => {
            let rows: Vec<_> = ["same", "tie"].into_iter().map(|name| json!({
                "name":name,"version":2,"supported":true,"section":"offline",
                "maintainer":"local","size":"tiny","des_short":"sample"
            })).collect();
            serde_json::to_vec(&json!({"list":rows})).unwrap()
        }
        "/pyro/tie/main.py" | "/modify/tie/main.py" => b"# identical release\n".to_vec(),
        "/extra/list.json" => br#"{"list":[{"name":"extra","version":"1","supported":true,"section":"extra","maintainer":"local","size":"tiny"}]}"#.to_vec(),
        "/pyro/same/main.py" => b"# inert first source\n".to_vec(),
        "/modify/same/main.py" => b"# inert modify sample\n".to_vec(),
        "/extra/extra/main.py" => b"# inert extra sample\n".to_vec(),
        _ => return None,
    })).await
}

#[tokio::test]
async fn configured_feeds_drive_catalog_reads_source_changes_batch_install_update_and_export(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let (base, server) = mock_feed().await?;
    fs::write(root.path().join("data/config.yml"),format!("git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    let ev = event("-packages");
    let initial = Apt {
        runtime: &runtime,
        catalog: Catalog::new(root.path())?,
        lang: Language::default(),
        event: &ev,
        prefix: "-",
        spelling: "packages",
    };
    let sources = initial.sources(&[]).await?;
    assert!(sources.contains(&format!("{base}/modify/")));
    assert!(!sources.contains("[modify]"));
    let extra = format!("{base}/extra");
    assert!(initial
        .sources(&["add", &extra, "modify"])
        .await?
        .contains("Added"));
    let apt = Apt {
        catalog: Catalog::new(root.path())?,
        ..initial
    };
    let matches = apt.search("same").await?;
    assert_eq!(matches.matches("same /").count(), 1);
    assert!(!matches.contains("pyro:") && !matches.contains("modify:"));
    assert!(apt
        .show("modify:same")
        .await?
        .contains(&format!("{base}/modify/")));
    assert!(apt.list(&["1"]).await?.contains("-packages list 1"));
    assert_eq!(apt.command("apt.show", &["one", "two"], true).await?, None);
    assert!(apt
        .catalog
        .install_matching_document("modify:same", b"# different local attachment")
        .await
        .is_err());
    assert!(!root.path().join("plugins/same.py").exists());
    let verified = apt
        .catalog
        .install_matching_document("modify:same", b"# inert modify sample\n")
        .await?;
    verified.rollback().await?;
    assert!(apt
        .install_snapshot("same.py", b"# mismatched document".to_vec())
        .await
        .is_err());
    let comma = Apt {
        prefix: ",",
        spelling: apt.spelling,
        catalog: apt.catalog.clone(),
        lang: Language::default(),
        runtime: &runtime,
        event: &ev,
    };
    for client in [&apt, &comma] {
        assert!(client
            .install_snapshot("same.py", b"# inert modify sample\n".to_vec())
            .await?
            .contains("same"));
        let (selected, _) = client.catalog.installed_file("same").await?;
        assert_eq!(selected.origin.unwrap().dialect, Dialect::Modify);
        assert!(client
            .install_snapshot("same.py", b"# inert first source\n".to_vec())
            .await
            .is_err());
        assert_eq!(
            fs::read(root.path().join("plugins/same.py"))?,
            b"# inert modify sample\n"
        );
        client.change_local("same", "apt.remove").await?;
        client
            .install_snapshot("tie.py", b"# identical release\n".to_vec())
            .await?;
        let (selected, _) = client.catalog.installed_file("tie").await?;
        assert_eq!(selected.origin.unwrap().dialect, Dialect::Pyro);
        client.change_local("tie", "apt.remove").await?;
    }
    let result = apt
        .install_locked(&["modify:same", "missing", "extra"], false)
        .await?;
    assert!(result.contains("same") && result.contains("extra") && result.contains("missing"));
    assert_eq!(
        fs::read(root.path().join("plugins/same.py"))?,
        b"# inert modify sample\n"
    );
    assert_eq!(apt.export().await?, "-packages install extra same");
    let versions = root.path().join("plugins/version.json");
    fs::write(&versions, r#"{"extra":1,"same":1}"#)?;
    assert!(apt.update_all().await?.contains("same"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&versions)?)?["same"],
        2.0
    );
    assert!(apt
        .change_local("modify:same", "apt.disable")
        .await?
        .contains("disabled"));
    assert!(root.path().join("plugins/same.py.disabled").is_file());
    assert!(apt
        .change_local("modify:same", "apt.enable")
        .await?
        .contains("enabled"));
    fs::write(root.path().join("plugins/same.py"), b"# private edits\n")?;
    assert!(apt.change_local("modify:same", "apt.remove").await.is_err());
    assert!(apt.catalog.installed_file("same").await.is_err());
    fs::create_dir(root.path().join("plugins/component"))?;
    fs::write(
        root.path().join("plugins/component/plugin.toml"),
        "# discovered local fixture",
    )?;
    assert_eq!(
        apt.change_local("pm:component", "apt.disable").await?,
        "Plugin component disabled"
    );
    assert_eq!(
        apt.change_local("pm:component", "apt.enable").await?,
        "Plugin component enabled"
    );
    assert!(apt.sources(&["del", &extra]).await?.contains("Removed"));
    assert!(!Catalog::new(root.path())?
        .sources()
        .iter()
        .any(|s| s.url() == format!("{extra}/")));
    server.abort();
    Ok(())
}

#[tokio::test]
async fn attachment_and_export_stay_within_direct_ordinary_package_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let catalog = Catalog::new(root.path())?;
    fs::create_dir(root.path().join("downloads"))?;
    fs::create_dir(root.path().join("plugins/package"))?;
    fs::write(
        root.path().join("plugins/package/__init__.py"),
        b"# existing package\n",
    )?;
    fs::write(
        root.path().join("downloads/package.py"),
        b"# colliding file\n",
    )?;
    assert!(catalog
        .move_attachment(std::path::Path::new("downloads/package.py"), Dialect::Pyro)
        .await
        .is_err());
    assert!(root.path().join("downloads/package.py").is_file());
    assert!(!root.path().join("plugins/package.py").exists());
    let outside = root.path().join("data/not-a-plugin.py");
    fs::write(&outside, b"private = True\n")?;
    fs::hard_link(&outside, root.path().join("plugins/linked.py"))?;
    fs::hard_link(&outside, root.path().join("downloads/linked.py"))?;
    for name in [
        "linked",
        "../data/not-a-plugin",
        "data/not-a-plugin",
        "not-installed",
    ] {
        assert!(catalog.installed_file(name).await.is_err());
    }
    for source in [
        "downloads/linked.py",
        "../secret.py",
        "data/not-a-plugin.py",
    ] {
        assert!(catalog
            .move_attachment(std::path::Path::new(source), Dialect::Pyro)
            .await
            .is_err());
    }
    fs::write(root.path().join("downloads/bad.py"), b"not valid python !")?;
    assert!(catalog
        .move_attachment(std::path::Path::new("downloads/bad.py"), Dialect::Pyro)
        .await
        .is_err());
    assert!(root.path().join("downloads/bad.py").is_file());
    assert_eq!(fs::read(outside)?, b"private = True\n");
    fs::write(
        root.path().join("downloads/state.py.disabled"),
        b"from telethon import events\n",
    )?;
    catalog
        .move_attachment(
            std::path::Path::new("downloads/state.py.disabled"),
            Dialect::Pyro,
        )
        .await?;
    let change = catalog.set_enabled_reversible("modify:state", true).await?;
    assert!(root.path().join("plugins/state.py").is_file());
    change.rollback().await?;
    assert_eq!(
        fs::read(root.path().join("plugins/state.py.disabled"))?,
        b"from telethon import events\n"
    );
    drop(catalog.set_enabled_reversible("modify:state", true).await?);
    assert!(!root.path().join("plugins/state.py").exists());
    fs::write(
        root.path().join("plugins/version.json"),
        r#"{"orphan":1,"unrelated":2}"#,
    )?;
    assert!(catalog.stage_removal("orphan").await?.is_none());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(root.path().join("plugins/version.json"))?)?,
        json!({"unrelated":2})
    );
    assert!(catalog.stage_removal("../outside").await.is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            "../data/not-a-plugin.py",
            root.path().join("plugins/alias.py"),
        )?;
        assert!(catalog.installed_file("alias").await.is_err());
    }
    Ok(())
}

mod mixed;

#[test]
fn quoted_package_names_preserve_owner_selection_and_batch_boundaries() {
    assert_eq!(
        arguments("apt.install", r#"ping "my plugin" other"#),
        ["ping", "my plugin", "other"]
    );
    assert_eq!(arguments("apt.remove", r#""my plugin""#), ["my plugin"]);
}

#[tokio::test]
async fn paginated_catalog_uses_each_public_name_once_and_preserves_the_command_alias() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let (base, server) = serve(|path| {
        if !matches!(path, "/a/list.json" | "/b/list.json") {
            return None;
        }
        let rows: Vec<_> = (1..=16)
            .map(|i| {
                json!({
                    "name":format!("item{i:02}"),"version":1,"supported":true,
                    "section":"test","maintainer":"owner","size":"tiny",
                })
            })
            .collect();
        Some(serde_json::to_vec(&json!({"list":rows})).unwrap())
    })
    .await?;
    fs::write(
        root.path().join("data/config.yml"),
        format!(
        "git_source: '{base}/a/'\nplugin_sources:\n  pyro: '{base}/a/'\n  modify: '{base}/b/'\n"
    ),
    )?;
    let runtime = Runtime::open(instance, None, Arc::new(Mock::default()))?;
    let ev = event("-packages list");
    let manager = Apt {
        runtime: &runtime,
        event: &ev,
        catalog: Catalog::new(root.path())?,
        lang: Language::default(),
        prefix: "-",
        spelling: "packages",
    };
    let first = manager.list(&[]).await?;
    assert!(first.contains("(1/2)") && first.contains("-packages list 2"));
    assert!(first.contains("item15") && !first.contains("item16"));
    let second = manager.list(&["2"]).await?;
    assert!(second.contains("(2/2)") && second.contains("-packages list 1"));
    assert!(second.contains("item16") && !second.contains("item15"));
    assert_eq!(
        manager
            .search("^ITEM16$")
            .await?
            .matches("item16 /")
            .count(),
        1
    );
    server.abort();
    Ok(())
}
