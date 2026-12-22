use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance, transport::Transport};
use async_trait::async_trait;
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

async fn mock_feed() -> Result<(String, tokio::task::JoinHandle<()>)> {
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
            let body = match path.as_str() {
                "/pyro/list.json"|"/modify/list.json" => br#"{"list":[{"name":"same","version":2,"supported":true,"section":"offline","maintainer":"local","size":"tiny","des_short":"sample"}]}"#.as_slice(),
                "/extra/list.json" => br#"{"list":[{"name":"extra","version":"1","supported":true,"section":"extra","maintainer":"local","size":"tiny"}]}"#.as_slice(),
                "/modify/same/main.py" => b"# inert modify sample\n",
                "/extra/extra/main.py" => b"# inert extra sample\n",
                _=>panic!("unexpected request {path}"),
            };
            let socket = r.get_mut();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(body).await.unwrap();
        }
    });
    Ok((base, server))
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
    assert!(initial
        .sources(&[])
        .await?
        .contains(&format!("[modify] {base}/modify/")));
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
    assert!(matches.contains("pyro:same") && matches.contains("modify:same"));
    assert!(apt
        .show("modify:same")
        .await?
        .contains(&format!("[modify] {base}/modify/")));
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
    let result = apt
        .install_locked(&["modify:same", "missing", "extra"], false)
        .await?;
    assert!(
        result.contains("modify:same") && result.contains("extra") && result.contains("missing")
    );
    assert_eq!(
        fs::read(root.path().join("plugins/same.py"))?,
        b"# inert modify sample\n"
    );
    assert_eq!(
        apt.export().await?,
        "-packages install modify:extra modify:same"
    );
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
        "pm:component: disable"
    );
    assert_eq!(
        apt.change_local("pm:component", "apt.enable").await?,
        "pm:component: enable"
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
