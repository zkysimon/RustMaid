use super::*;
use crate::{instance::Instance, transport::Transport};
use pagermaid_model::Action;
use std::{fs, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    task::JoinHandle,
};

struct NoAccount;
#[async_trait]
impl Transport for NoAccount {
    async fn invoke(&self, _action: Action) -> Result<Value> {
        bail!("unexpected account call")
    }
}
#[async_trait]
impl Login for NoAccount {
    async fn login(&self, _operation: &str, _params: Value) -> Result<Value> {
        bail!("unexpected login")
    }
}

#[test]
fn localized_help_only_replaces_builtin_text() {
    let mut current = json!([
        {
            "plugin": crate::contract::BUILTINS,
            "handler": "help",
            "command": "help",
            "description": "English help",
            "parameters": "old parameters",
            "priority": 7
        },
        {
            "plugin": "third-party",
            "handler": "help",
            "command": "help",
            "description": "Plugin help",
            "parameters": "plugin parameters",
            "priority": 1
        }
    ]);
    let localized = vec![json!({
        "plugin": crate::contract::BUILTINS,
        "handler": "help",
        "command": "help",
        "description": "Localized help",
        "parameters": "localized parameters"
    })];

    localize_builtin_rows(&mut current, &localized).unwrap();

    assert_eq!(current[0]["description"], "Localized help");
    assert_eq!(current[0]["parameters"], "localized parameters");
    assert_eq!(current[0]["priority"], 7);
    assert_eq!(current[1]["description"], "Plugin help");
    assert_eq!(current[1]["parameters"], "plugin parameters");
    assert_eq!(current[1]["priority"], 1);
}

#[test]
fn help_language_whitelist_excludes_custom_catalogs() {
    assert!(supported_language("zh-cn"));
    assert!(supported_language("zh-tw"));
    assert!(supported_language("en"));
    assert!(supported_language("ja"));
    assert!(!supported_language("custom"));
    assert!(!supported_language("ZH-CN"));
}

#[tokio::test]
async fn browser_language_localizes_the_live_command_list_without_changing_the_instance(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let instance = Instance::open(dir.path())?;
    let config = dir.path().join("data/config.yml");
    let original = fs::read(&config)?;
    let runtime = Runtime::open(instance, None, Arc::new(NoAccount))?;
    runtime.start_plugins().await?;
    let console = Console {
        runtime: runtime.clone(),
        account: Arc::new(NoAccount),
    };
    let current = console.query(Query::Commands).await.unwrap();
    assert!(!current.as_array().unwrap().is_empty());
    for language in crate::setup::LANGUAGES {
        let rows = console.localized_commands(language).await.unwrap();
        let catalog = Catalog::load(dir.path(), Some(language));
        for (command, key) in [
            ("help", "help_des"),
            ("apt install", "apt_install_des"),
            ("sudo on", "sudo_on_des"),
        ] {
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["command"] == command)
                .unwrap();
            assert_eq!(
                row["use"],
                catalog.text(key, "missing"),
                "{language}: {command}"
            );
        }
    }
    assert_eq!(current, console.query(Query::Commands).await.unwrap());
    assert_eq!(original, fs::read(config)?);
    runtime.close_plugins().await?;
    Ok(())
}

#[tokio::test]
async fn passkey_console_uses_dedicated_steps_and_redacts_adapter_errors() -> Result<()> {
    struct FakeLogin;
    #[async_trait]
    impl Login for FakeLogin {
        async fn login(&self, operation: &str, params: Value) -> Result<Value> {
            Ok(match operation {
                "passkey_options" => {
                    json!({"state":"passkey_options","options":{"challenge":"test","rpId":"example.invalid"}})
                }
                "passkey" if params["id"] == "reject" => {
                    bail!("fixture error containing private-request-data")
                }
                "passkey" => {
                    anyhow::ensure!(
                        params["type"] == "public-key"
                            && params["rawId"] == "raw-fixture"
                            && params["response"]["clientDataJSON"] == "original"
                            && params["response"]["signature"] == "fixture-bytes"
                    );
                    json!({"state":"password_required","hint":"test hint"})
                }
                "password" => json!({"state":"authorized","already_authorized":true}),
                _ => bail!("unexpected login operation"),
            })
        }
    }

    let directory = tempfile::tempdir()?;
    let runtime = Runtime::open(Instance::open(directory.path())?, None, Arc::new(NoAccount))?;
    let console = Console {
        runtime,
        account: Arc::new(FakeLogin),
    };
    assert!(matches!(console.login(LoginStep::PasskeyOptions).await,
        Ok(LoginState::PasskeyOptions(data)) if data == json!({"challenge":"test","rpId":"example.invalid"})));
    let credential = |id: &str| {
        LoginStep::Passkey(serde_json::from_value(json!({
        "type":"public-key","id":id,"rawId":"raw-fixture","response":{
            "clientDataJSON":"original","authenticatorData":"fixture","signature":"fixture-bytes","userHandle":"handle"
        }
    })).unwrap())
    };
    assert!(matches!(console.login(credential("device")).await,
        Ok(LoginState::PasswordRequired { hint }) if hint == "test hint"));
    assert!(matches!(console.login(credential("reject")).await,
        Err(ManagementError::Rejected(message)) if !message.contains("private-request-data")));
    assert!(matches!(
        console.login(LoginStep::Password("fixture".into())).await,
        Ok(LoginState::AlreadyAuthorized)
    ));
    Ok(())
}

async fn feed() -> Result<(String, JoinHandle<Result<()>>)> {
    mirror(2, |path| Ok(match path {
        "/pyro/list.json" => json!({"list":[
            {"name":"z","version":2.5,"section":"chat","maintainer":"tester","size":"1K","supported":true},
            {"name":"a","version":1,"installed":1,"section":"chat","maintainer":"tester","size":"2K","supported":false,"des":"full","des_short":"short"}
        ]}),
        "/modify/list.json" => json!({"list":[]}),
        _ => bail!("unexpected catalog request"),
    }.to_string())).await
}

async fn mirror(
    requests: usize,
    response: impl Fn(&str) -> Result<String> + Send + 'static,
) -> Result<(String, JoinHandle<Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let serving = tokio::spawn(async move {
        for _ in 0..requests {
            let (socket, _) = listener.accept().await?;
            let mut connection = BufReader::new(socket);
            let mut request = String::new();
            connection.read_line(&mut request).await?;
            let body = response(
                request
                    .split_whitespace()
                    .nth(1)
                    .context("missing request path")?,
            )?;
            loop {
                request.clear();
                if connection.read_line(&mut request).await? == 0 || request == "\r\n" {
                    break;
                }
                if let Some((name, _)) = request.split_once(':') {
                    anyhow::ensure!(
                        !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "token" | "cookie" | "authorization"
                        ),
                        "console credentials reached the catalog mirror"
                    );
                }
            }
            connection
                .into_inner()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await?;
        }
        Ok(())
    });
    Ok((url, serving))
}

#[tokio::test]
async fn browser_uses_one_python_catalog_and_ignores_retired_component_directories() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let version = Arc::new(AtomicUsize::new(1));
    let published = version.clone();
    let (base, feed) = mirror(usize::MAX, move |path| {
        let version = published.load(Ordering::Relaxed);
        match path {
            "/pyro/list.json" | "/modify/list.json" => {
                let rows = ["ping", "solo", "calendar"].map(|name| {
                    json!({"name":name,"version":version,"section":"chat","maintainer":"tester",
                            "size":"1K","supported":true,"des_short":path})
                });
                Ok(json!({"list":rows}).to_string())
            }
            "/modify/solo/main.py" => Ok(format!("# version {version}")),
            "/pyro/calendar/main.py" | "/modify/calendar/main.py" => {
                Ok("# historical source".into())
            }
            _ => bail!("unexpected catalog request {path}"),
        }
    })
    .await?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let instance = Instance::open(root)?;
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\nplugin_dialects:\n  solo: modify\n"
    ))?;
    let runtime = Runtime::open(instance, None, Arc::new(NoAccount))?;
    let console = Console {
        runtime: runtime.clone(),
        account: Arc::new(NoAccount),
    };
    let remote = |name: &str, installed| Change::SetRemotePlugin {
        plugin: name.to_owned(),
        installed,
    };
    let enable = |name: &str, enabled| Change::SetLocalPlugin {
        plugin: name.to_owned(),
        enabled,
    };

    let index = console.query(Query::RemotePlugins).await.unwrap();
    let rows = index.as_array().unwrap();
    let named = |name: &str| {
        rows.iter()
            .filter(|row| row["name"] == name)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(named("ping").len(), 1);
    assert_eq!(named("ping")[0]["version"], 1.0);
    assert_eq!(named("solo").len(), 1);
    assert_eq!(named("solo")[0]["des_short"], "/modify/list.json");
    assert_eq!(
        console.search_plugins("^PiNg$").await.unwrap(),
        json!(named("ping"))
    );
    assert_eq!(console.show_plugin("solo").await.unwrap(), named("solo")[0]);

    let plugins = root.join("plugins");
    for selector in ["modify:solo", "pyro:solo"] {
        assert!(console.apply(remote(selector, true)).await.is_err());
        assert!(!plugins.join("solo.py").exists());
    }
    console.apply(remote("solo", true)).await.unwrap();
    assert_eq!(fs::read_to_string(plugins.join("solo.py"))?, "# version 1");
    console.apply(enable("solo", false)).await.unwrap();
    version.store(2, Ordering::Relaxed);
    console.update_plugin("solo").await.unwrap();
    assert_eq!(
        fs::read_to_string(plugins.join("solo.py.disabled"))?,
        "# version 2"
    );
    assert!(console.apply(remote("pyro:solo", false)).await.is_err());
    let sources = root.join("data/plugin_catalog_sources.json");
    let original = fs::read(&sources)?;
    let mut removed: Value = serde_json::from_slice(&original)?;
    removed["solo"]["url"] = json!(format!("{base}/removed/"));
    fs::write(&sources, serde_json::to_vec(&removed)?)?;
    let skipped = runtime
        .admin("catalog.update", json!({"name":"solo"}))
        .await?;
    assert_eq!(skipped["changed"], false);
    assert_eq!(skipped["plugin"]["source_available"], false);
    assert_eq!(
        fs::read_to_string(plugins.join("solo.py.disabled"))?,
        "# version 2"
    );
    fs::write(&sources, original)?;
    console.apply(remote("solo", false)).await.unwrap();
    assert!(!plugins.join("solo.py.disabled").exists());

    let calendar = root.join("packages/calendar");
    fs::create_dir_all(&calendar)?;
    fs::write(calendar.join("__init__.py"), "# first")?;
    console.apply(remote("calendar", true)).await.unwrap();
    assert_eq!(
        fs::read_to_string(plugins.join("calendar/__init__.py"))?,
        "# first"
    );
    assert!(!plugins.join("calendar.py").exists());
    let calendar_offer =
        crate::local_apt::lookup(root, "calendar")?.context("missing local offer")?;
    let shown = console.show_plugin("calendar").await.unwrap();
    assert_eq!(shown["installed"], true);
    assert_eq!(shown["version"], calendar_offer.version);
    console
        .plugin_setting("calendar", "zone", Some("UTC"), false)
        .await
        .unwrap();
    let services = pagermaid_services::Services::open(root.join("data"))?;
    assert_eq!(
        services.plugin_setting("calendar", "zone")?.as_deref(),
        Some("UTC")
    );
    console.apply(enable("calendar", false)).await.unwrap();
    fs::write(calendar.join("__init__.py"), "# updated")?;
    assert_eq!(
        console.show_plugin("calendar").await.unwrap()["update_available"],
        true
    );
    console.update_plugin("calendar").await.unwrap();
    assert_eq!(
        console.show_plugin("calendar").await.unwrap()["update_available"],
        false
    );
    let entry = plugins.join("calendar.disabled/__init__.py");
    let state = plugins.join("calendar.disabled/state.txt");
    fs::write(&state, "user data")?;
    assert_eq!(fs::read_to_string(&entry)?, "# updated");
    fs::rename(&calendar, root.join("calendar-offline"))?;
    console.update_plugin("calendar").await.unwrap();
    assert_eq!(fs::read_to_string(&entry)?, "# updated");
    assert_eq!(fs::read_to_string(&state)?, "user data");
    assert!(crate::local_apt::managed_names(root)?.contains("calendar"));
    assert!(!plugins.join("calendar.py").exists());
    assert_eq!(
        console
            .plugin_setting("calendar", "zone", None, false)
            .await
            .unwrap(),
        "UTC"
    );
    console.apply(remote("calendar", false)).await.unwrap();
    assert!(!entry.exists());
    assert_eq!(fs::read_to_string(&state)?, "user data");
    assert!(!crate::local_apt::managed_names(root)?.contains("calendar"));

    // An alpha.3 component and its receipt remain untouched, even when a
    // Python distribution with the same name is removed or reinstalled.
    let old = plugins.join("ping");
    fs::create_dir(&old)?;
    fs::write(old.join("plugin.toml"), "retired")?;
    fs::write(old.join(".rustmaid-apt.json"), "untouched")?;
    fs::write(plugins.join("ping.py.disabled"), "# Python")?;
    let local = console.query(Query::LocalPlugins).await.unwrap();
    assert_eq!(local.as_array().unwrap().len(), 1);
    assert_eq!(local[0]["name"], "ping");
    assert!(console.apply(enable("pm:ping", false)).await.is_err());
    console
        .apply(Change::RemoveLocalPlugin {
            plugin: "ping".into(),
        })
        .await
        .unwrap();
    assert!(!plugins.join("ping.py.disabled").exists());
    assert_eq!(fs::read(old.join(".rustmaid-apt.json"))?, b"untouched");
    runtime.close_plugins().await?;
    feed.abort();
    Ok(())
}

#[tokio::test]
async fn browser_removes_a_local_file_receipt_without_switching_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let runtime = Runtime::open(Instance::open(root)?, None, Arc::new(NoAccount))?;
    let console = Console {
        runtime,
        account: Arc::new(NoAccount),
    };
    let sources = root.join("packages");
    fs::create_dir_all(&sources)?;
    let source = sources.join("calendar.py");
    fs::write(&source, "# approved local file")?;
    console
        .apply(Change::SetRemotePlugin {
            plugin: "calendar".into(),
            installed: true,
        })
        .await
        .unwrap();
    console
        .apply(Change::SetLocalPlugin {
            plugin: "calendar".into(),
            enabled: false,
        })
        .await
        .unwrap();
    fs::remove_file(source)?;
    let installed = root.join("plugins/calendar.py.disabled");
    assert_eq!(fs::read_to_string(&installed)?, "# approved local file");
    let remove = || Change::RemoveLocalPlugin {
        plugin: "calendar".into(),
    };
    let versions = root.join("plugins/version.json");
    fs::write(&versions, r#"{"calendar":1}"#)?;
    assert!(console.apply(remove()).await.is_err());
    assert!(installed.is_file() && crate::local_apt::managed_names(root)?.contains("calendar"));
    fs::write(versions, "{}")?;
    console.apply(remove()).await.unwrap();
    assert!(!installed.exists());
    assert!(!crate::local_apt::managed_names(root)?.contains("calendar"));
    Ok(())
}

fn packet(view: &str, data: Value, headers: Value) -> Value {
    json!({"view":view,"data":data,"headers":headers})
}

async fn start_console(runtime: &Arc<Runtime>, key: &str) -> Result<JoinHandle<Result<()>>> {
    let listen = TcpListener::bind("127.0.0.1:0").await?;
    let task = tokio::spawn(serve_bound(
        listen,
        runtime.clone(),
        Arc::new(NoAccount),
        key.to_owned(),
        vec![],
        false,
        true,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.web_console.get().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(task)
}

#[tokio::test]
async fn legacy_management_uses_the_running_instances_protected_routes() -> Result<()> {
    let originals: Value = serde_json::from_str(include_str!(
        "../../../legacy-services/tests/fixtures/web_management/responses.json"
    ))?;
    let replies = &originals["responses"];
    let one = tempfile::tempdir()?;
    let two = tempfile::tempdir()?;
    let (base, catalog) = feed().await?;
    let instance = Instance::open(one.path())?;
    fs::write(one.path().join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    let runtime = Runtime::open(instance, None, Arc::new(NoAccount))?;
    let other = Runtime::open(Instance::open(two.path())?, None, Arc::new(NoAccount))?;
    let key = "first-instance-only-offline-test-credential";
    let headers = json!({"host":"localhost","token":key});
    let aliases = json!({"items":[{"command":"one","alias":"first"}]});
    let call = |view, data| runtime.web_view(packet(view, data, headers.clone()));
    assert!(call("add_command_alias", aliases.clone()).await.is_err());
    let serving = start_console(&runtime, key).await?;
    let other_serving =
        start_console(&other, "other-instance-only-offline-test-credential").await?;

    let plugins = one.path().join("plugins");
    fs::write(plugins.join("z.py.disabled"), "# local test\n")?;
    fs::write(plugins.join("a.py"), "# active fixture\n")?;
    fs::write(plugins.join("version.json"), r#"{"z":2}"#)?;
    let log = one.path().join("data/pagermaid.log.txt");
    fs::write(&log, b"first\r\nsecond\rlast")?;

    for rejected in [
        json!({"host":"localhost"}),
        json!({"host":"localhost","token":"wrong-key"}),
        json!({"host":"localhost","token":"wrong-key","token_ck":key}),
        json!({"host":"localhost","token_ck":key,"origin":"https://untrusted.invalid"}),
        json!({"host":"localhost","token_ck":key,"sec_fetch_site":"cross-site"}),
    ] {
        for (view, data) in [
            ("add_command_alias", aliases.clone()),
            ("set_ignore_group_status", json!({"id":-42,"status":true})),
            ("remove_local_plugin", json!({"plugin":"z"})),
            (
                "set_remote_plugin_status",
                json!({"plugin":"z","status":true}),
            ),
            ("bot_update", json!({})),
            ("bot_restart", json!({})),
            ("get_log", json!(2)),
            ("get_remote_plugins", Value::Null),
        ] {
            // With no Origin, sec-fetch-site=cross-site is rejected on POST by
            // the native guard. Credentialed GETs use its ordinary read policy.
            if rejected["sec_fetch_site"] == "cross-site" && view.starts_with("get_") {
                continue;
            }
            assert!(
                runtime
                    .web_view(packet(view, data, rejected.clone()))
                    .await
                    .is_err(),
                "{view}"
            );
        }
    }
    assert_eq!(runtime.admin("aliases", Value::Null).await?, json!({}));
    assert_eq!(runtime.admin("groups", Value::Null).await?, json!([]));
    assert!(plugins.join("z.py.disabled").is_file());
    for op in [
        "catalog.install",
        "catalog.update",
        "run_eval",
        "run_cmd",
        "run_sh",
        "login",
        "restart",
        "arbitrary",
    ] {
        assert!(
            call(op, json!({"plugin":"z","url":"https://fixture.invalid/"}))
                .await
                .is_err()
        );
    }
    assert!(
        call(
            "remove_local_plugin",
            json!({"plugin":"../data/pagermaid.log.txt"})
        )
        .await?["status"]
            != 0
    );
    assert_eq!(fs::read(&log)?, b"first\r\nsecond\rlast");
    assert_eq!(
        call("set_ignore_group_status", json!({"id":true,"status":true})).await?,
        json!({"status":-100,"msg":"无效的群组 ID"})
    );
    assert_ne!(
        call("set_local_plugin_status", json!({"plugin":"z","status":3})).await?["status"],
        0
    );
    assert!(plugins.join("z.py.disabled").is_file() && !plugins.join("z.py").exists());

    assert_eq!(
        call("add_command_alias", aliases.clone()).await?,
        replies["aliases_save"]
    );
    assert_eq!(
        runtime.admin("aliases", Value::Null).await?,
        json!({"one":"first"})
    );
    assert_eq!(
        call(
            "add_command_alias",
            json!({"items":[{"command":"missing-alias"}]})
        )
        .await?,
        replies["aliases_invalid"]
    );
    assert_eq!(
        runtime.admin("aliases", Value::Null).await?,
        json!({"one":"first"})
    );
    assert_eq!(
        call("set_ignore_group_status", json!({"id":-42,"status":true})).await?,
        replies["ignore"]
    );
    assert_eq!(runtime.admin("groups", Value::Null).await?[0]["id"], -42);
    assert_eq!(
        call(
            "set_ignore_group_status",
            json!({"id":"-42","status":false})
        )
        .await?,
        replies["unignore"]
    );
    call("set_ignore_group_status", json!({"id":-42,"status":true})).await?;
    assert_eq!(
        runtime
            .web_view(packet(
                "clear_ignore_group",
                json!({}),
                json!({"host":"localhost","token_ck":key})
            ))
            .await?,
        replies["clear"]
    );
    assert_eq!(runtime.admin("groups", Value::Null).await?, json!([]));

    let index = runtime.admin("plugins", Value::Null).await?;
    assert_eq!(index.as_array().unwrap().len(), 2);
    for (actual, expected) in index
        .as_array()
        .unwrap()
        .iter()
        .zip(replies["local"]["data"]["rows"].as_array().unwrap())
    {
        for key in ["name", "status", "installed", "version"] {
            assert_eq!(actual[key], expected[key]);
        }
    }
    let mut remote = replies["remote"].clone();
    for row in remote["data"]["rows"].as_array_mut().unwrap() {
        row["remote_source"] = format!("{base}/pyro/").into();
    }
    assert_eq!(call("get_remote_plugins", Value::Null).await?, remote);
    tokio::time::timeout(Duration::from_secs(2), catalog).await???;
    assert_eq!(call("get_log", json!(2)).await?, "second\nlast");
    assert_eq!(
        call(
            "set_local_plugin_status",
            json!({"plugin":"z","status":true})
        )
        .await?,
        replies["enable"]
    );
    assert!(plugins.join("z.py").is_file());
    assert_eq!(
        call(
            "set_local_plugin_status",
            json!({"plugin":"z","status":false})
        )
        .await?,
        replies["disable"]
    );
    assert!(plugins.join("z.py.disabled").is_file());
    assert_eq!(
        call("remove_local_plugin", json!({"plugin":"z"})).await?,
        replies["remove"]
    );
    assert!(!plugins.join("z.py.disabled").exists());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(plugins.join("version.json"))?)?,
        json!({})
    );
    assert_eq!(
        call(
            "set_local_plugin_status",
            json!({"plugin":"z","status":true})
        )
        .await?,
        replies["toggle_missing"]
    );
    assert_eq!(
        call("remove_local_plugin", json!({"plugin":"z"})).await?,
        replies["remove_missing"]
    );

    let external = plugins.join("external.py.disabled");
    fs::write(&external, "# inert fixture\n")?;
    fs::write(plugins.join("version.json"), r#"{"external":1}"#)?;
    fs::write(
        one.path().join("data/plugin_catalog_sources.json"),
        r#"{"external":{"dialect":"pyro","url":"https://other-instance.invalid/"}}"#,
    )?;
    assert_ne!(
        call(
            "set_local_plugin_status",
            json!({"plugin":"external","status":true})
        )
        .await?["status"],
        0
    );
    assert_ne!(
        call("remove_local_plugin", json!({"plugin":"external"})).await?["status"],
        0
    );
    assert!(external.is_file() && !plugins.join("external.py").exists());

    assert!(other
        .web_view(packet("add_command_alias", aliases, headers.clone()))
        .await
        .is_err());
    assert_eq!(other.admin("aliases", Value::Null).await?, json!({}));
    other.stop_web();
    tokio::time::timeout(Duration::from_secs(5), other_serving).await???;
    runtime.stop_web();
    tokio::time::timeout(Duration::from_secs(5), serving).await???;
    assert!(call("get_log", json!(2)).await.is_err());
    Ok(())
}

#[tokio::test]
async fn legacy_plugin_changes_and_restart_reach_the_instance_supervisor() -> Result<()> {
    let (base, feed) = mirror(usize::MAX, |path| match path {
        "/pyro/list.json" => Ok(json!({"list":[{
            "name":"fixture","version":1,"section":"test","maintainer":"test",
            "size":"1K","supported":true
        }]})
        .to_string()),
        "/modify/list.json" => Ok(json!({"list":[]}).to_string()),
        "/pyro/fixture/main.py" => Ok("# offline plugin fixture".into()),
        _ => bail!("unexpected fixture path {path}"),
    })
    .await?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let instance = Arc::new(Instance::open(root)?);
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    let journal = Arc::new(crate::journal::Journal::open(root)?);
    let runtime = Runtime::open_with_journal(instance, None, Arc::new(NoAccount), Some(journal))?;
    let key = "private-to-this-offline-instance-for-testing";
    let serving = start_console(&runtime, key).await?;
    let headers = json!({"host":"localhost","token":key});
    let call = |view, data| runtime.web_view(packet(view, data, headers.clone()));
    let plugin = root.join("plugins/fixture.py");
    assert_eq!(
        call(
            "set_remote_plugin_status",
            json!({"plugin":"fixture","status":true})
        )
        .await?,
        json!({"status":0,"msg":"成功安装 fixture"})
    );
    assert_eq!(fs::read_to_string(&plugin)?, "# offline plugin fixture");
    assert_eq!(
        call(
            "set_remote_plugin_status",
            json!({"plugin":"fixture","status":false})
        )
        .await?,
        json!({"status":0,"msg":"成功卸载 fixture"})
    );
    assert!(!plugin.exists());
    assert_eq!(call("bot_restart", json!({})).await?, json!({}));
    tokio::time::timeout(Duration::from_secs(2), runtime.restarting()).await?;
    runtime.stop_web();
    tokio::time::timeout(Duration::from_secs(5), serving).await???;
    feed.abort();
    Ok(())
}

#[tokio::test]
async fn legacy_management_requires_a_credential_check_even_on_loopback() -> Result<()> {
    use tokio::{io::AsyncReadExt, net::TcpStream};
    let dir = tempfile::tempdir()?;
    let runtime = Runtime::open(Instance::open(dir.path())?, None, Arc::new(NoAccount))?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let serving = tokio::spawn(serve_bound(
        listener,
        runtime.clone(),
        Arc::new(NoAccount),
        String::new(),
        vec![],
        false,
        true,
    ));
    // Establish that the keyless native console is actually serving loopback.
    let mut socket = TcpStream::connect(address).await?;
    socket
        .write_all(
            b"GET /pagermaid/api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await?;
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_string(&mut reply)).await??;
    assert!(reply.starts_with("HTTP/1.1 200 "));
    let forged = packet(
        "set_ignore_group_status",
        json!({"id":-42,"status":true}),
        json!({"host":"localhost","token":"not-a-native-session"}),
    );
    assert!(runtime.web_view(forged).await.is_err());
    assert_eq!(runtime.admin("groups", Value::Null).await?, json!([]));
    runtime.stop_web();
    serving.await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the optional legacy host, both pinned SDKs and FastAPI"]
async fn legacy_management_crosses_the_worker_wire_without_an_account() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let instance = Instance::open(root)?;
    let key = "private-to-this-offline-instance-for-testing";
    fs::write(
        root.join("data/config.yml"),
        format!("web_interface:\n  secret_key: '{key}'\n"),
    )?;
    fs::write(root.join("data/pagermaid.log.txt"), "first\r\nlast")?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"pyro_web":"pyro","modify_web":"modify","z":"pyro"}"#,
    )?;
    for dialect in ["pyro", "modify"] {
        let probe =
            include_str!("../../../legacy-services/tests/fixtures/web_management/worker.py");
        let code = format!("DIALECT={dialect:?}\nKEY={key:?}\n{probe}");
        fs::write(root.join(format!("plugins/{dialect}_web.py")), code)?;
    }
    fs::write(root.join("plugins/z.py.disabled"), "# local fixture\n")?;
    let runtime = Runtime::open(instance, Some(Path::new(&worker)), Arc::new(NoAccount))?;
    let server = start_console(&runtime, key).await?;
    runtime.reload().await?;
    for (dialect, prefix, id) in [("pyro", ",", 1), ("modify", "-", 2)] {
        let command = format!("legacy_web_probe_{dialect}");
        anyhow::ensure!(
            runtime
                .registered()
                .await
                .iter()
                .any(|row| row["plugin"] == format!("{dialect}_web") && row["command"] == command),
            "missing {dialect} fixture registration after reload"
        );
        runtime
            .dispatch(serde_json::from_value(json!({
                "id":id,"sender_id":101,"chat_id":101,"outgoing":true,
                "text":format!("{prefix}{command}")
            }))?)
            .await?;
        // The plugin's HTTP request runs after the originating dispatch has ended.
        fs::write(root.join(format!("{dialect}.start")), "")?;
        let done = root.join(format!("{dialect}.done"));
        // The last operation starts a replacement worker and waits for its
        // load hooks. Use the actual worker RPC deadline for the response.
        tokio::time::timeout(pagermaid_legacy_client::Timeouts::default().rpc, async {
            while !done.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| {
            let phase = fs::read_to_string(root.join(format!("{dialect}.phase")))
                .unwrap_or_else(|_| "waiting for the plugin callback".into());
            format!("{dialect} did not receive its Web response while {phase}")
        })?;
        let observed: Value = serde_json::from_slice(&fs::read(done)?)?;
        assert_eq!(
            observed,
            json!({"log":["last"],"aliases":{"status":0,"msg":"命令别名保存成功"},"plugin":{"status":0,"msg":if dialect=="pyro" {"成功开启 z"} else {"成功关闭 z"}}})
        );
        assert_eq!(runtime.admin("aliases", Value::Null).await?["one"], dialect);
    }
    runtime.stop_web();
    server.await??;
    runtime.close_plugins().await?;
    Ok(())
}
