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

fn spans(action: &Action, kind: &str) -> Vec<String> {
    let units: Vec<_> = action.text.encode_utf16().collect();
    action.extra["entities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entity| entity["type"] == kind)
        .map(|entity| {
            let start = entity["offset"].as_u64().unwrap() as usize;
            let length = entity["length"].as_u64().unwrap() as usize;
            String::from_utf16(&units[start..start + length]).unwrap()
        })
        .collect()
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
        effects: Arc::new(tokio::sync::RwLock::new(true)),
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
    assert!(sources.as_str().contains(&format!("{base}/modify/")));
    assert!(!sources.as_str().contains("[modify]"));
    let extra = format!("{base}/extra");
    assert!(initial
        .sources(&["add", &extra, "modify"])
        .await?
        .as_str()
        .contains("Added"));
    let apt = Apt {
        catalog: Catalog::new(root.path())?,
        ..initial
    };
    let matches = apt.search("same").await?;
    assert_eq!(matches.as_str().matches("same /").count(), 1);
    assert!(!matches.as_str().contains("pyro:") && !matches.as_str().contains("modify:"));
    assert!(apt
        .show("modify:same")
        .await?
        .as_str()
        .contains(&format!("{base}/modify/")));
    assert!(apt
        .list(&["1"])
        .await?
        .as_str()
        .contains("-packages list 1"));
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
        let installed = ev.formatted_response(
            client
                .install_snapshot("same.py", b"# inert modify sample\n".to_vec())
                .await?,
        );
        assert!(installed.text.contains("same"));
        assert_eq!(spans(&installed, "bold"), [client.title()]);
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
    let rejected = apt.install_locked(&["modify:same", "extra"], false).await?;
    assert!(rejected.as_str().contains("modify:same"));
    assert!(root.path().join("plugins/extra.py").exists());
    let result = ev.formatted_response(
        apt.install_locked(&["same", "__missing__", "extra"], false)
            .await?,
    );
    assert!(
        result.text.contains("same")
            && result.text.contains("extra")
            && result.text.contains("__missing__")
    );
    assert_eq!(result.extra["entities"].as_array().unwrap().len(), 1);
    assert_eq!(spans(&result, "bold"), [apt.title()]);
    assert_eq!(
        fs::read(root.path().join("plugins/same.py"))?,
        b"# inert first source\n"
    );
    assert_eq!(apt.export().await?, "-packages install extra same");
    let versions = root.path().join("plugins/version.json");
    fs::write(&versions, r#"{"extra":1,"same":1}"#)?;
    assert!(apt.update_all().await?.as_str().contains("same"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&versions)?)?["same"],
        2.0
    );
    assert!(apt
        .change_local("pyro:same", "apt.disable")
        .await?
        .as_str()
        .contains("disabled"));
    assert!(root.path().join("plugins/same.py.disabled").is_file());
    assert!(apt
        .change_local("pyro:same", "apt.enable")
        .await?
        .as_str()
        .contains("enabled"));
    fs::write(root.path().join("plugins/same.py"), b"# private edits\n")?;
    assert!(apt.change_local("pyro:same", "apt.remove").await.is_err());
    assert!(apt.catalog.installed_file("same").await.is_err());
    fs::create_dir(root.path().join("plugins/component"))?;
    fs::write(
        root.path().join("plugins/component/plugin.toml"),
        "# discovered local fixture",
    )?;
    fs::write(
        root.path().join("plugins/component/__init__.py"),
        "# not a plugin",
    )?;
    for operation in ["apt.disable", "apt.enable", "apt.remove"] {
        assert_eq!(
            apt.change_local("component", operation).await?.as_str(),
            apt.not_installed()
        );
        assert_eq!(
            apt.change_local("pm:component", operation).await?.as_str(),
            apt.not_installed()
        );
    }
    assert!(root.path().join("plugins/component/plugin.toml").is_file());
    assert!(root.path().join("plugins/component/__init__.py").is_file());
    assert!(apt
        .sources(&["del", &extra])
        .await?
        .as_str()
        .contains("Removed"));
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

mod attachments;
mod mixed;
mod repair;

#[test]
fn quoted_package_names_preserve_owner_selection_and_batch_boundaries() {
    assert_eq!(
        arguments("apt.install", r#"ping "my plugin" other"#),
        ["ping", "my plugin", "other"]
    );
    assert_eq!(arguments("apt.remove", r#""my plugin""#), ["my plugin"]);
}

#[tokio::test]
async fn help_status_source_and_literal_export_reach_the_original_topic() -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let plugins = root.path().join("plugins");
    let name = "📦 `two words`";
    fs::write(plugins.join(format!("{name}.py.disabled")), b"# disabled\n")?;
    fs::write(plugins.join("version.json"), json!({(name): 1}).to_string())?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    let language = runtime.builtins.services().language()?;
    runtime.start_plugins().await?;
    let forum = -1_000_000_000_042;
    for command in [
        "help",
        "status",
        "source list",
        "export",
        "upload missing-package",
    ] {
        runtime
            .dispatch(Event {
                chat_id: forum,
                ..event(&format!(",apt {command}"))
            })
            .await?;
    }
    runtime.close_plugins().await?;
    let actions = rpc.0.lock().unwrap();
    let [help, status, sources, export, missing] = actions.as_slice() else {
        bail!("expected one edit for each apt command");
    };
    for action in actions.iter() {
        assert_eq!(
            (action.op.as_str(), action.chat_id, action.message_id),
            ("edit", forum, Some(13))
        );
        assert_eq!(action.extra["topic_id"], 2);
    }
    assert_eq!(
        missing.text,
        language.text("apt_not_exist", "That plugin is not installed.")
    );
    assert_eq!(
        spans(help, "bold"),
        [language.text("apt_name", "RustMaid Plugins Manager")]
    );
    let usage = spans(help, "code");
    assert_eq!(usage.len(), 1);
    assert!(usage[0].starts_with(",apt ") && usage[0].contains("export"));
    assert_eq!(
        spans(status, "bold"),
        [language.text("apt_plugin_list", "Plugin list")]
    );
    assert_eq!(
        spans(status, "code"),
        [
            language.text("apt_no_running_plugins", "None"),
            language.text("apt_no_load_failed_plugins", "None"),
        ]
    );
    assert!(status.text.contains(name));
    assert_eq!(sources.extra["no_webpage"], true);
    assert_eq!(
        spans(sources, "text_link"),
        available::source_urls(&Catalog::new(root.path())?)
    );
    assert_eq!(export.text, format!(",apt install \"{name}\""));
    assert_eq!(export.extra, json!({"topic_id":2}));
    Ok(())
}

#[tokio::test]
async fn paginated_catalog_uses_each_public_name_once_and_preserves_the_command_alias() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    const NAME: &str = "item16🧩`name`";
    const DESCRIPTION: &str = "🌐 **literal** <b>text</b> [site](https://example.org/)";
    let (base, server) = serve(|path| {
        if !matches!(path, "/a/list.json" | "/b/list.json") {
            return None;
        }
        let rows: Vec<_> = (1..=16)
            .map(|i| {
                let name = if i == 16 {
                    NAME.to_owned()
                } else {
                    format!("item{i:02}")
                };
                json!({
                    "name":name,"version":1,"supported":true,"des_short":DESCRIPTION,
                    "section":"test","maintainer":"`owner`","size":"tiny",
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
    assert!(first.as_str().contains("(1/2)") && first.as_str().contains("-packages list 2"));
    assert!(first.as_str().contains("item15") && !first.as_str().contains(NAME));
    let second = ev.formatted_response(manager.list(&["2"]).await?);
    assert_eq!(spans(&second, "bold"), ["Plugin list (2/2)"]);
    assert!(!second.text.contains("item15"));
    let quotes = spans(&second, "expandable_blockquote");
    assert_eq!(quotes.len(), 1);
    assert!(quotes[0].starts_with(&format!("⚪️ {NAME}\n  · {DESCRIPTION}\n")));
    assert!(quotes[0].ends_with("⚪️: not installed."));
    let code = spans(&second, "code");
    assert!(code.iter().any(|s| s == NAME));
    assert_eq!(code.last().unwrap(), "-packages list 1");
    assert!(spans(&second, "text_link").is_empty());

    let search = ev.formatted_response(manager.search("^ITEM16").await?);
    assert_eq!(
        manager.search("[").await?.as_str(),
        "Invalid regular expression in the plugin search."
    );
    assert_eq!(
        manager.sources(&["del", "not a URL"]).await?.as_str(),
        "Could not remove the plugin source."
    );
    assert_eq!(spans(&search, "code"), [NAME, "1.0"]);
    assert!(search.text.ends_with(DESCRIPTION));
    assert_eq!(search.extra["entities"].as_array().unwrap().len(), 2);
    let show = ev.formatted_response(manager.show(&format!("pyro:{NAME}")).await?);
    assert_eq!(
        spans(&show, "code"),
        [NAME, "Ver 1.0", "test", "`owner`", "tiny"]
    );
    let source = format!("{base}/a/");
    assert_eq!(spans(&show, "text_link"), [source.as_str()]);
    assert!(show.extra["entities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["url"] == source));
    assert!(show.text.ends_with(DESCRIPTION));
    assert_eq!(show.extra["entities"].as_array().unwrap().len(), 6);
    server.abort();
    Ok(())
}

mod hot_unload;

#[tokio::test]
async fn routed_update_only_edits_progress_after_one_second_and_ignores_cosmetic_failure(
) -> Result<()> {
    use std::time::Duration;
    struct ProgressRpc(Mutex<Vec<Action>>, std::sync::atomic::AtomicBool);
    #[async_trait]
    impl Transport for ProgressRpc {
        async fn invoke(&self, action: Action) -> Result<Value> {
            let fail_first = self.1.swap(false, std::sync::atomic::Ordering::SeqCst);
            self.0.lock().unwrap().push(action);
            if fail_first {
                bail!("cosmetic edit failed");
            }
            Ok(Value::Null)
        }
    }
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let (base, server) = serve(|_| Some(br#"{"list":[]}"#.to_vec())).await?;
    fs::write(root.path().join("data/config.yml"), format!(
        "application_language: en\ngit_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
    let rpc = Arc::new(ProgressRpc(Mutex::new(Vec::new()), true.into()));
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    let lang = runtime.builtins.services().language()?;
    runtime.start_plugins().await?;

    // Keep the package operation queued on its existing lock: the notice must
    // not be emitted at entry or after a sub-second wait.
    let guard = runtime.reload_lock.lock().await;
    let app = runtime.clone();
    let pending = tokio::spawn(async move { app.dispatch(event(",apt update")).await });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(rpc.0.lock().unwrap().is_empty());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !rpc.0.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(rpc.0.lock().unwrap().len(), 1);
    assert!(!rpc.0.lock().unwrap()[0].text.trim().is_empty());
    drop(guard);
    pending.await??;
    let edits = rpc.0.lock().unwrap().clone();
    assert_eq!(edits.len(), 2);
    assert_ne!(edits[1].text, edits[0].text);
    let no_plugins = lang.text("apt_why_not_install_a_plugin", "");
    assert!(!no_plugins.trim().is_empty());
    assert_eq!(edits[1].text, no_plugins);
    for action in edits {
        assert_eq!(
            (action.op.as_str(), action.chat_id, action.message_id),
            ("edit", -7, Some(13))
        );
        assert_eq!(action.extra["topic_id"], 2);
    }
    rpc.0.lock().unwrap().clear();
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(
        rpc.0.lock().unwrap().len(),
        1,
        "quick update should only show its final edit"
    );
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn routed_bulk_update_with_one_change_uses_only_the_installed_source() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path();
    let instance = Instance::open(path)?;
    let names: Vec<_> = (0..28).map(|i| format!("probe{i}")).collect();
    // probe26 was delisted. probe27 is offered at a new source, but its
    // recorded feed has been removed from the configuration.
    let names_for_server: Vec<_> = names
        .iter()
        .filter(|name| *name != "probe26")
        .cloned()
        .collect();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let (base, server) = serve(move |path| {
        log.lock().unwrap().push(path.to_owned());
        if path == "/modify/list.json" {
            let rows: Vec<_> = names_for_server.iter().map(|name| json!({
                "name":name, "version": if name == "probe0" || name == "probe27" {2} else {1},
                "supported":true, "section":"fixture", "maintainer":"fixture", "size":"tiny"
            })).collect();
            Some(serde_json::to_vec(&json!({"list": rows})).unwrap())
        } else if path == "/modify/probe0/main.py" {
            Some(b"# updated\n".to_vec())
        } else {
            None
        }
    })
    .await?;
    fs::write(path.join("data/config.yml"), format!(
        "application_language: en\ngit_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
    let mut versions = serde_json::Map::new();
    let mut origins = serde_json::Map::new();
    for name in &names {
        versions.insert(name.clone(), 1.into());
        origins.insert(
            name.clone(),
            json!({"dialect":"modify","url":format!("{base}/modify/")}),
        );
        fs::write(
            path.join("plugins").join(format!("{name}.py.disabled")),
            b"# original\n",
        )?;
    }
    origins["probe27"]["url"] = json!(format!("{base}/removed/"));
    fs::write(
        path.join("plugins/version.json"),
        serde_json::to_vec(&versions)?,
    )?;
    fs::write(
        path.join("data/plugin_catalog_sources.json"),
        serde_json::to_vec(&origins)?,
    )?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(
        *requests.lock().unwrap(),
        ["/modify/list.json", "/modify/probe0/main.py"]
    );
    assert_eq!(
        fs::read(path.join("plugins/probe0.py.disabled"))?,
        b"# updated\n"
    );
    let versions: Value = serde_json::from_slice(&fs::read(path.join("plugins/version.json"))?)?;
    for name in &names {
        assert!(!path.join("plugins").join(format!("{name}.py")).exists());
        assert_eq!(
            versions[name],
            if name == "probe0" {
                json!(2.0)
            } else {
                json!(1)
            }
        );
    }
    let language = runtime.builtins.services().language()?;
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    assert_eq!(
        receipt.lines().last().unwrap(),
        format!("{}: probe0", language.text("apt_updated", "Updated"))
    );
    assert!(!receipt.contains("probe1"));
    assert_eq!(receipt.lines().count(), 2);
    requests.lock().unwrap().clear();
    runtime.dispatch(event(",apt update probe0")).await?;
    assert_eq!(*requests.lock().unwrap(), ["/modify/list.json"]);
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    let no_updates = language
        .text(
            "apt_loading_from_online_but_nothing_need_to_update",
            "**No plugin updates available.**",
        )
        .replace("**", "");
    assert_eq!(receipt.lines().last().unwrap(), no_updates);
    assert!(!receipt.contains("probe0"));
    requests.lock().unwrap().clear();
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(*requests.lock().unwrap(), ["/modify/list.json"]);
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    assert_eq!(receipt.lines().last().unwrap(), no_updates);
    assert!(!names.iter().any(|name| receipt.contains(name)));
    requests.lock().unwrap().clear();
    runtime.dispatch(event(",apt update probe27")).await?;
    assert!(requests.lock().unwrap().is_empty());
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    assert_eq!(receipt.lines().last().unwrap(), no_updates);
    let saved: Value =
        serde_json::from_slice(&fs::read(path.join("data/plugin_catalog_sources.json"))?)?;
    assert_eq!(saved["probe27"], origins["probe27"]);
    for name in ["probe26", "probe27"] {
        assert_eq!(
            fs::read(path.join(format!("plugins/{name}.py.disabled")))?,
            b"# original\n"
        );
    }
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn routed_prefetched_batch_failure_rolls_back_every_file_and_retries_next_command(
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = tempfile::tempdir()?;
    let path = root.path();
    let instance = Instance::open(path)?;
    let fail_b = Arc::new(AtomicBool::new(true));
    let serving = fail_b.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let (base, server) = serve(move |path| {
        log.lock().unwrap().push(path.to_owned());
        match path {
            "/modify/list.json" => {
                let rows = ["probe_a", "probe_b"].map(|name| json!({
                    "name":name,"version":2,"supported":true,"section":"fixture","maintainer":"fixture","size":"tiny"
                }));
                Some(serde_json::to_vec(&json!({"list": rows})).unwrap())
            },
            "/modify/probe_a/main.py" => Some(b"# next a\n".to_vec()),
            "/modify/probe_b/main.py" if !serving.load(Ordering::SeqCst) => Some(b"# next b\n".to_vec()),
            _ => None,
        }
    }).await?;
    fs::write(path.join("data/config.yml"), format!(
        "application_language: en\ngit_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
    let versions = path.join("plugins/version.json");
    let origins = path.join("data/plugin_catalog_sources.json");
    let a = path.join("plugins/probe_a.py.disabled");
    let b = path.join("plugins/probe_b.py.disabled");
    fs::write(&a, b"# old a\n")?;
    fs::write(&b, b"# old b\n")?;
    fs::write(&versions, br#"{"probe_a":1,"probe_b":1}"#)?;
    fs::write(
        &origins,
        serde_json::to_vec(&json!({
            "probe_a":{"dialect":"modify","url":format!("{base}/modify/")},
            "probe_b":{"dialect":"modify","url":format!("{base}/modify/")}
        }))?,
    )?;
    let manifests = (fs::read(&versions)?, fs::read(&origins)?);
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(fs::read(&a)?, b"# old a\n");
    assert_eq!(fs::read(&b)?, b"# old b\n");
    assert_eq!((fs::read(&versions)?, fs::read(&origins)?), manifests);
    let mut fetched = requests.lock().unwrap().clone();
    fetched.sort();
    assert_eq!(
        fetched,
        [
            "/modify/list.json",
            "/modify/probe_a/main.py",
            "/modify/probe_b.py",
            "/modify/probe_b/main.py"
        ]
    );
    let language = runtime.builtins.services().language()?;
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    assert!(receipt
        .lines()
        .last()
        .unwrap()
        .starts_with(language.text("apt_update_failed", "Update failed")));
    assert!(receipt.contains("probe_b"));
    assert!(!receipt.contains("probe_a")); // Successful staging was rolled back, not installed.
    assert_eq!(receipt.lines().count(), 2);

    fail_b.store(false, Ordering::SeqCst);
    requests.lock().unwrap().clear();
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(fs::read(&a)?, b"# next a\n");
    assert_eq!(fs::read(&b)?, b"# next b\n");
    let versions: Value = serde_json::from_slice(&fs::read(&versions)?)?;
    assert_eq!(versions, json!({"probe_a":2.0,"probe_b":2.0}));
    let receipt = rpc.0.lock().unwrap().last().unwrap().text.clone();
    assert_eq!(
        receipt.lines().last().unwrap(),
        format!(
            "{}: probe_a, probe_b",
            language.text("apt_updated", "Updated")
        )
    );
    assert_eq!(receipt.lines().count(), 2);
    let mut fetched = requests.lock().unwrap().clone();
    fetched.sort();
    assert_eq!(
        fetched,
        [
            "/modify/list.json",
            "/modify/probe_a/main.py",
            "/modify/probe_b/main.py"
        ]
    );
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn global_reload_receipt_keeps_the_localized_completion_without_handler_count() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(Instance::open(root.path())?, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let ev = event(",reload");
    for (code, expected) in [
        ("en", "Reloaded all plugins."),
        ("zh-cn", "已重载全部插件。"),
        ("zh-tw", "已重新載入所有插件。"),
        ("ja", "すべてのプラグインを再読み込みしました。"),
    ] {
        let receipt = reload_receipt(&Language::load(root.path(), Some(code)), &[]);
        assert_eq!(receipt.as_str(), expected, "{code}");
    }
    runtime.dispatch(ev).await?;
    let language = runtime.builtins.services().language()?;
    let actions = rpc.0.lock().unwrap();
    let final_edit = actions.last().expect("final routed reload edit");
    assert_eq!(
        final_edit.text,
        language.text("reload_all_success", "Reloaded all plugins.")
    );
    assert_eq!((final_edit.chat_id, final_edit.message_id), (-7, Some(13)));
    assert_eq!(final_edit.extra["topic_id"], 2);
    drop(actions);
    runtime.close_plugins().await?;
    Ok(())
}

mod lifecycle;

#[tokio::test]
async fn batch_install_rollback_preserves_other_catalog_entries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let _instance = Instance::open(root.path())?;
    let catalog = Catalog::new(root.path())?;
    let mut changes = Changes::default();
    for name in ["one", "bad", "two"] {
        changes.push(
            catalog
                .install_attachment(name, format!("# {name}\n").into_bytes())
                .await?,
        );
    }
    changes.rollback_installs(&["bad".into()].into()).await?;
    assert_eq!(changes.updated_packages().len(), 2);
    changes.finish(Ok(())).await?;
    assert!(!root.path().join("plugins/bad.py").exists());
    for name in ["one", "two"] {
        assert_eq!(
            fs::read_to_string(root.path().join(format!("plugins/{name}.py")))?,
            format!("# {name}\n")
        );
    }
    Ok(())
}
