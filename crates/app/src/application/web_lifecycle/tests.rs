use super::*;

use crate::{admin_http, application::Login, instance::Instance, transport::Transport};
use async_trait::async_trait;
use pagermaid_model::Event;
use serde_json::json;
use std::{fs, net::SocketAddr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct Offline;

#[async_trait]
impl Login for Offline {
    fn active_owner(&self) -> Result<i64> {
        Ok(42)
    }

    async fn login(&self, _: &str, _: Value) -> Result<Value> {
        anyhow::bail!("unexpected Telegram login")
    }
}

#[async_trait]
impl Transport for Offline {
    async fn invoke(&self, _: Action) -> Result<Value> {
        anyhow::bail!("unexpected Telegram action")
    }
}

async fn request(address: SocketAddr, path: &str, headers: &str) -> Result<String> {
    http(address, "GET", path, headers).await
}

async fn http(address: SocketAddr, method: &str, path: &str, headers: &str) -> Result<String> {
    let mut socket = TcpStream::connect(address).await?;
    socket.write_all(format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    ).as_bytes()).await?;
    let mut response = String::new();
    socket.read_to_string(&mut response).await?;
    Ok(response)
}

fn event(id: i64, text: &str) -> Event {
    serde_json::from_value(json!({
        "id": id, "chat_id": 42, "sender_id": 42, "outgoing": true,
        "text": text, "raw": {"self_id": 42}
    }))
    .unwrap()
}

async fn dispatch(runtime: &Runtime, id: i64, dialect: &str, operation: &str) -> Result<()> {
    let command = format!(",web_probe_{dialect} {operation}");
    runtime.dispatch(event(id, &command)).await?;
    let ran = fs::read_to_string(runtime.root().join(format!("done-{id}")))
        .with_context(|| format!("missing worker receipt for {command}"))?;
    assert_eq!(ran, dialect);
    Ok(())
}

async fn wait_for(mut ready: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

async fn start_console(
    runtime: &Arc<Runtime>,
    key: &str,
    configured_loopback: bool,
) -> Result<(SocketAddr, tokio::task::JoinHandle<Result<()>>)> {
    let port = TcpListener::bind("127.0.0.1:0").await?;
    let address = port.local_addr()?;
    fs::write(runtime.root().join("data/config.yml"), format!(
        "web_interface:\n  enable: true\n  host: 127.0.0.1\n  port: {}\n  secret_key: '{key}'\n  origins: ['https://trusted.invalid']\n",
        address.port()
    ))?;
    let server = tokio::spawn(admin_http::serve_bound(
        port,
        runtime.clone(),
        Arc::new(Offline),
        key.to_owned(),
        vec!["https://trusted.invalid".into()],
        false,
        configured_loopback,
    ));
    wait_for(|| runtime.web_console.get().is_some()).await?;
    Ok((address, server))
}

#[tokio::test]
async fn unavailable_supervisor_rejects_control_and_failed_setup_releases_the_port() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = Runtime::open(Instance::open(root.path())?, None, Arc::new(Offline))?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        runtime: Arc::downgrade(&runtime),
        account: Arc::new(Offline),
        worker_updates: Default::default(),
    };
    let start_action = Action {
        op: "pagermaid.web_start".into(),
        chat_id: 0,
        message_id: None,
        text: String::new(),
        extra: json!(1),
    };
    assert!(endpoint.web_lifecycle(start_action).await.is_err());
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?;
    assert!(admin_http::serve_bound(
        socket,
        runtime.clone(),
        Arc::new(Offline),
        String::new(),
        vec!["invalid origin".into()],
        false,
        true,
    )
    .await
    .is_err());
    assert!(runtime.web_console.0.get().is_none());
    assert!(TcpListener::bind(address).await.is_ok());

    let failed = TcpListener::bind(address).await?;
    let error = runtime
        .serve_web(
            move || {
                drop(failed);
                Err(std::io::Error::other("listener setup failed"))
            },
            None,
            true,
            &Offline,
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "listener setup failed");
    assert!(runtime.web_console.0.get().is_none());
    let socket = TcpListener::bind(address).await?;
    let server = tokio::spawn(admin_http::serve_bound(
        socket,
        runtime.clone(),
        Arc::new(Offline),
        "retry-key".into(),
        vec![],
        false,
        true,
    ));
    wait_for(|| runtime.web_console.get().is_some()).await?;
    assert!(
        request(address, "/pagermaid/api/status", "token: retry-key\r\n")
            .await?
            .starts_with("HTTP/1.1 200")
    );
    runtime.stop_web();
    server.await??;
    Ok(())
}

#[tokio::test]
async fn a_duplicate_supervisor_leaves_the_original_serving_and_abort_closes_the_socket(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = Runtime::open(Instance::open(root.path())?, None, Arc::new(Offline))?;
    let (address, server) = start_console(&runtime, "original-key", true).await?;
    let duplicate = TcpListener::bind("127.0.0.1:0").await?;
    let duplicate_address = duplicate.local_addr()?;
    let error = admin_http::serve_bound(
        duplicate,
        runtime.clone(),
        Arc::new(Offline),
        "other-key".into(),
        vec![],
        false,
        true,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("already has a supervisor"));
    assert!(TcpListener::bind(duplicate_address).await.is_ok());
    let response = request(address, "/pagermaid/api/status", "token: original-key\r\n").await?;
    assert!(response.starts_with("HTTP/1.1 200"));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert!(runtime.web_console.get().is_none());
    wait_for(|| std::net::TcpListener::bind(address).is_ok()).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the optional managed legacy host, both Python SDKs and FastAPI"]
async fn both_sdks_control_their_configured_native_listener_over_the_worker_pipe() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(90), exercise_worker()).await??;
    Ok(())
}

async fn exercise_worker() -> Result<()> {
    let program = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let runtime = Runtime::open(
        Instance::open(root.path())?,
        Some(Path::new(&program)),
        Arc::new(Offline),
    )?;
    let other = Runtime::open(
        Instance::open(second.path())?,
        Some(Path::new(&program)),
        Arc::new(Offline),
    )?;
    let key = "first-managed-instance-credential-for-offline-test";
    let other_key = "short-operator-key";
    let (address, server) = start_console(&runtime, key, true).await?;
    // Model an operator hostname resolving to loopback without opening a public socket.
    let (other_address, other_server) = start_console(&other, other_key, false).await?;
    let code = include_str!("../../../tests/fixtures/web_lifecycle_worker.py");
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )?;
    fs::write(root.path().join("plugins/pyro_probe.py"), code)?;
    fs::write(root.path().join("plugins/modify_probe.py"), code)?;
    runtime.reload().await?;
    fs::write(
        root.path().join("data/pagermaid.log.txt"),
        "lifecycle fixture",
    )?;
    let log = json!({"view":"get_log","data":1,"headers":{"host":"localhost","token":key}});
    let headers = format!("token: {key}\r\n");
    let path = "/pagermaid/api/status";

    dispatch(&runtime, 1, "pyro", "start").await?;
    dispatch(&runtime, 2, "modify", "unscoped").await?;
    // A current worker with an incoming packet or with extra parameters is refused.
    let generation = runtime.generation().await?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        runtime: Arc::downgrade(&runtime),
        account: Arc::new(Offline),
        worker_updates: generation.worker_updates.clone(),
    };
    let mut incoming = event(3, "stop");
    incoming.outgoing = false;
    let unauthorized = runtime
        .deliveries
        .pin(Arc::new(incoming), generation.clone())?;
    let stop = Action {
        op: "pagermaid.web_stop".into(),
        chat_id: 0,
        message_id: None,
        text: String::new(),
        extra: json!(unauthorized.id),
    };
    ensure!(
        endpoint.web_lifecycle(stop.clone()).await.is_err(),
        "incoming packet stopped the console"
    );
    drop(unauthorized);
    ensure!(
        endpoint.web_lifecycle(stop.clone()).await.is_err(),
        "accepted an expired owner callback"
    );
    let mut former_owner = event(3, "stop");
    former_owner.sender_id = 17;
    former_owner.raw = Some(json!({"self_id":17}));
    let former = runtime
        .deliveries
        .pin(Arc::new(former_owner), generation.clone())?;
    let mut switched = stop.clone();
    switched.extra = json!(former.id);
    ensure!(
        endpoint.web_lifecycle(switched).await.is_err(),
        "a previous account stopped the current listener"
    );
    drop(former);
    let owner = runtime
        .deliveries
        .pin(Arc::new(event(3, "control")), generation.clone())?;
    let mut pause = stop;
    pause.extra = json!(owner.id);
    let mut injected = pause.clone();
    injected.extra = json!({"packet_id":owner.id,"host":"localhost","port":1});
    ensure!(
        endpoint.web_lifecycle(injected).await.is_err(),
        "accepted worker bind parameters"
    );
    let mut destination = pause.clone();
    destination.text = "/not-a-lifecycle-argument".into();
    ensure!(
        endpoint.web_lifecycle(destination).await.is_err(),
        "accepted a worker path"
    );
    let start = Action {
        op: "pagermaid.web_start".into(),
        ..pause.clone()
    };
    tokio::try_join!(
        endpoint.web_lifecycle(pause.clone()),
        endpoint.web_lifecycle(pause.clone())
    )?;
    assert!(runtime.web_console.get().is_none());
    tokio::try_join!(biased; endpoint.web_lifecycle(start.clone()), endpoint.web_lifecycle(pause), endpoint.web_lifecycle(start.clone()))?;
    drop(owner);
    assert!(request(address, path, &headers)
        .await?
        .starts_with("HTTP/1.1 200"));
    dispatch(&runtime, 4, "modify", "stop").await?;
    assert!(runtime.web_view(log.clone()).await.is_err());
    assert!(!server.is_finished());
    assert!(
        request(other_address, path, &format!("token: {other_key}\r\n"))
            .await?
            .starts_with("HTTP/1.1 200")
    );
    let occupied = TcpListener::bind(address).await?;
    dispatch(&runtime, 5, "pyro", "occupied").await?;
    assert!(runtime.web_console.get().is_none());
    drop(occupied);
    dispatch(&runtime, 6, "modify", "start").await?;
    assert_eq!(runtime.web_view(log).await?, "lifecycle fixture");
    assert!(request(address, path, &headers)
        .await?
        .starts_with("HTTP/1.1 200"));
    assert!(!request(address, path, "token: worker-private-value\r\n")
        .await?
        .starts_with("HTTP/1.1 200"));
    assert!(request(
        address,
        path,
        &format!("{headers}Origin: https://foreign.invalid\r\n")
    )
    .await?
    .starts_with("HTTP/1.1 403"));
    assert!(request(
        address,
        path,
        &format!("{headers}Origin: https://trusted.invalid\r\n")
    )
    .await?
    .starts_with("HTTP/1.1 200"));
    for endpoint in [
        "/worker-only",
        "/pagermaid/api/web_stop",
        "/pagermaid/api/run_sh",
    ] {
        assert!(request(address, endpoint, &headers)
            .await?
            .starts_with("HTTP/1.1 404"));
    }

    let old = runtime.clone();
    let stale = tokio::spawn(async move { dispatch(&old, 7, "pyro", "stale").await });
    wait_for(|| root.path().join("old-ready").is_file()).await?;
    let reload = http(address, "POST", "/pagermaid/api/reload", &headers).await?;
    assert!(
        reload.starts_with("HTTP/1.1 200") && reload.contains("\"status\":0"),
        "{reload}"
    );
    dispatch(&runtime, 8, "modify", "stop").await?;
    dispatch(&runtime, 9, "pyro", "start").await?;
    fs::write(root.path().join("new-ready"), "")?;
    stale.await??;
    assert!(request(address, path, &headers)
        .await?
        .starts_with("HTTP/1.1 200"));
    fs::write(second.path().join("plugins/pyro_probe.py"), code)?;
    fs::write(
        second.path().join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro"}"#,
    )?;
    other.reload().await?;
    dispatch(&other, 11, "pyro", "restricted").await?;
    assert!(TcpListener::bind(other_address).await.is_ok());
    assert!(request(address, path, &headers)
        .await?
        .starts_with("HTTP/1.1 200"));
    dispatch(&runtime, 10, "modify", "stop").await?;
    runtime.stop_web();
    server.await??;
    assert!(endpoint.web_lifecycle(start).await.is_err());
    assert!(runtime.web_console.get().is_none());
    assert!(TcpListener::bind(address).await.is_ok());
    other.stop_web();
    other_server.await??;
    runtime.close_plugins().await?;
    other.close_plugins().await
}
