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
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let serving = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await?;
            let mut connection = BufReader::new(socket);
            let mut request = String::new();
            connection.read_line(&mut request).await?;
            let body = match request.split_whitespace().nth(1) {
                Some("/pyro/list.json") => json!({"list":[
                    {"name":"z","version":2.5,"section":"chat","maintainer":"tester","size":"1K","supported":true},
                    {"name":"a","version":1,"installed":1,"section":"chat","maintainer":"tester","size":"2K","supported":false,"des":"full","des_short":"short"}
                ]}),
                Some("/modify/list.json") => json!({"list":[]}),
                _ => bail!("unexpected catalog request"),
            }.to_string();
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
        "set_remote_plugin_status",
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
#[ignore = "requires the optional legacy host, both pinned SDKs and Starlette"]
async fn legacy_management_crosses_the_worker_wire_without_an_account() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let instance = Instance::open(root)?;
    let key = "private-to-this-offline-instance-for-testing";
    fs::write(root.join("data/pagermaid.log.txt"), "first\r\nlast")?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"pyro_web":"pyro","modify_web":"modify","z":"pyro"}"#,
    )?;
    for dialect in ["pyro", "modify"] {
        let code = format!(
            "DIALECT={dialect:?}\nKEY={key:?}\n{}",
            include_str!("../../../legacy-services/tests/fixtures/web_management/worker.py")
        );
        fs::write(root.join(format!("plugins/{dialect}_web.py")), code)?;
    }
    fs::write(root.join("plugins/z.py.disabled"), "# local fixture\n")?;
    let runtime = Runtime::open(instance, Some(Path::new(&worker)), Arc::new(NoAccount))?;
    let server = start_console(&runtime, key).await?;
    runtime.reload().await?;
    for (dialect, prefix) in [("pyro", ","), ("modify", "-")] {
        runtime
            .dispatch(serde_json::from_value(json!({
                "id":1,"sender_id":101,"chat_id":101,"outgoing":true,
                "text":format!("{prefix}{dialect}:legacy_web_probe")
            }))?)
            .await?;
        // The plugin's HTTP request runs after the originating dispatch has ended.
        fs::write(root.join(format!("{dialect}.start")), "")?;
        let done = root.join(format!("{dialect}.done"));
        tokio::time::timeout(Duration::from_secs(25), async {
            while !done.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .with_context(|| format!("{dialect} did not receive its Web response"))?;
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
