use std::{collections::VecDeque, sync::Mutex};

use super::*;
use pagermaid_telegram::RpcError;

mod qr_sdk;
mod relogin;

fn rpc(code: i32, name: &str) -> TransportError {
    TransportError::Rpc(RpcError {
        code,
        name: name.into(),
        value: None,
        caused_by: None,
    })
}

#[derive(Default)]
struct Server {
    owner: Option<i64>,
    calls: Vec<&'static str>,
    logins: VecDeque<(
        &'static str,
        std::result::Result<LoginState, TransportError>,
    )>,
    start_error: Option<TransportError>,
    logout_error: Option<TransportError>,
    logout_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    login_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    update_failure: Option<oneshot::Receiver<(TransportError, oneshot::Sender<()>)>>,
    clear_fails: bool,
    sdk_fixture: bool,
}

struct Scripted(Arc<Mutex<Server>>);

#[async_trait]
impl Session for Scripted {
    async fn probe(&mut self) -> Result<Option<i64>> {
        let mut server = self.0.lock().unwrap();
        server.calls.push("probe");
        Ok(server.owner)
    }

    async fn start(&mut self, output: mpsc::Sender<Event>) -> Result<(i64, Pump)> {
        let (id, sequence, failure) = {
            let mut server = self.0.lock().unwrap();
            server.calls.push("start");
            if let Some(error) = server.start_error.take() {
                return Err(error.into());
            }
            let id = server.owner.context("no authenticated owner")?;
            let sequence = server.calls.iter().filter(|call| **call == "start").count();
            (id, sequence, server.update_failure.take())
        };
        let event = serde_json::from_value(json!({"id":sequence,"chat_id":id,"sender_id":id}))?;
        let (stop, mut stopped) = oneshot::channel();
        let server = self.0.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = &mut stopped => (),
                result = output.send(event) => {
                    result?;
                    if let Some(failure) = failure {
                        tokio::select! {
                            _ = stopped => (),
                            failure = failure => {
                                let (error, finished) = failure?;
                                drop(output);
                                let _ = finished.send(());
                                return Err(error.into());
                            }
                        }
                    } else {
                        let _ = stopped.await;
                    }
                }
            }
            server.lock().unwrap().calls.push("checkpoint");
            Ok(output)
        });
        Ok((
            id,
            Pump {
                stop: Some(stop),
                task,
            },
        ))
    }

    async fn login(&mut self, operation: &str, params: &Value) -> Result<LoginState> {
        let gate = self.0.lock().unwrap().login_gate.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.await?;
        }
        let mut server = self.0.lock().unwrap();
        let (expected, response) = server.logins.pop_front().expect("unexpected login RPC");
        assert_eq!(operation, expected);
        if server.sdk_fixture && operation == "password" {
            let accepted = matches!(response, Ok(LoginState::Authorized));
            ensure!(
                params["password"]
                    == if accepted {
                        "correct fixture"
                    } else {
                        "wrong fixture"
                    },
                "unexpected password submission"
            );
        }
        let state = response?;
        if state == LoginState::Authorized {
            server.owner = Some(42);
        }
        Ok(state)
    }

    async fn migrate_to_dc(&mut self, dc: i32) -> Result<std::net::SocketAddr> {
        if dc == 3 && self.0.lock().unwrap().sdk_fixture {
            return Err(rpc(400, "DC_ID_INVALID").into());
        }
        ensure!(dc == 4, "Unknown Telegram login data center");
        self.0.lock().unwrap().calls.push("migrate");
        Ok("127.0.0.1:443".parse()?)
    }

    async fn execute(&self, action: Action) -> Result<Value> {
        let mut server = self.0.lock().unwrap();
        server.calls.push("execute");
        if server.sdk_fixture {
            return qr_sdk::sdk_reply(&action);
        }
        Ok(json!(42))
    }

    async fn logout(&self) -> Result<()> {
        let gate = {
            let mut server = self.0.lock().unwrap();
            server.calls.push("logout");
            if let Some(error) = server.logout_error.take() {
                return Err(error.into());
            }
            server.logout_gate.take()
        };
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.await?;
        }
        self.0.lock().unwrap().owner = None;
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.0.lock().unwrap().calls.push("disconnect");
        Ok(())
    }

    async fn clear(&mut self) -> Result<()> {
        let mut server = self.0.lock().unwrap();
        server.calls.push("clear");
        ensure!(
            !std::mem::take(&mut server.clear_fails),
            "injected local reset failure"
        );
        Ok(())
    }
}

struct Fixture {
    account: Arc<Account>,
    events: mpsc::Receiver<Event>,
    server: Arc<Mutex<Server>>,
    directory: tempfile::TempDir,
}

fn action(op: &str) -> Action {
    Action {
        op: op.into(),
        chat_id: 0,
        message_id: None,
        text: String::new(),
        extra: json!({}),
    }
}

impl Fixture {
    async fn open(owner: Option<i64>) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let settings =
            Settings::from_sources(directory.path(), &serde_yaml_ng::Value::Null, |_| None)?;
        let (account, events) = Account::from_settings(directory.path(), settings).await?;
        let server = Arc::new(Mutex::new(Server {
            owner,
            ..Server::default()
        }));
        {
            let mut flow = account.flow.write().await;
            flow.session.disconnect().await?;
            flow.session = Box::new(Scripted(server.clone()));
        }
        Ok(Self {
            account,
            events,
            server,
            directory,
        })
    }

    async fn op(&self, name: &str) -> Result<Value> {
        self.account.invoke(action(name)).await
    }

    async fn event(&mut self) -> Result<Event> {
        tokio::time::timeout(Duration::from_secs(3), self.events.recv())
            .await?
            .context("update stream closed")
    }
}

#[tokio::test]
async fn recovery_stops_only_the_verified_owner_and_keeps_the_session_lease() -> Result<()> {
    let mut f = Fixture::open(Some(42)).await?;
    f.op("account.start").await?;
    f.event().await?;
    assert!(f.account.close_for_restore(77).await.is_err());
    assert!(f.account.invoke_as_owner(77, action("raw")).await.is_err());
    assert_eq!(f.account.invoke_as_owner(42, action("raw")).await?, 42);
    let retained = f.account.close_for_restore(42).await?;
    assert!(f.events.recv().await.is_none());
    assert!(f.account.invoke_as_owner(42, action("raw")).await.is_err());
    let contender = File::open(f.directory.path().join(".pagermaid-session.lock"))?;
    assert!(FileExt::try_lock_exclusive(&contender).is_err());
    drop(retained);
    FileExt::try_lock_exclusive(&contender)?;
    Ok(())
}

#[tokio::test]
async fn repeated_pause_connect_and_start_keep_one_receiver_and_one_pump() -> Result<()> {
    let mut f = Fixture::open(Some(42)).await?;
    for cycle in 1..=4 {
        if cycle % 2 == 1 {
            let connected = f.op("account.connect").await?;
            assert_eq!(connected["state"], "connected");
            assert_eq!(connected["initialized"], false);
            assert_eq!(f.op("raw").await?, 42);
        }
        let (first, second) = tokio::join!(f.op("account.start"), f.op("account.start"));
        let running = first?;
        assert_eq!(running, second?);
        assert_eq!(running["state"], "running");
        assert_eq!(running["self_id"], 42);
        assert_eq!(f.event().await?.id, cycle);

        let paused = f.op("account.disconnect").await?;
        assert_eq!(
            paused,
            json!({"state":"paused","connected":false,"authorized":true,
            "initialized":false,"self_id":42})
        );
        assert_eq!(f.op("account.disconnect").await?, paused);
        let before = f.server.lock().unwrap().calls.clone();
        assert_eq!(f.op("account.status").await?, paused);
        assert!(f.op("raw").await.is_err());
        assert_eq!(f.server.lock().unwrap().calls, before);
        assert!(matches!(
            f.events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let lease = File::open(f.directory.path().join(".pagermaid-session.lock"))?;
        assert!(FileExt::try_lock_exclusive(&lease).is_err());
    }
    let calls = f.server.lock().unwrap().calls.clone();
    for name in ["start", "checkpoint"] {
        assert_eq!(calls.iter().filter(|call| **call == name).count(), 4);
    }
    f.account.close().await?;
    assert!(f.events.recv().await.is_none());
    assert_eq!(f.op("account.status").await?["state"], "closed");
    assert!(f.op("account.start").await.is_err());
    Ok(())
}

#[tokio::test]
async fn rejected_logout_keeps_updates_and_accepted_logout_retries_only_local_cleanup() -> Result<()>
{
    let mut f = Fixture::open(Some(42)).await?;
    f.op("account.start").await?;
    f.server.lock().unwrap().logout_error = Some(rpc(401, "SESSION_PASSWORD_NEEDED"));
    let rejected = f.op("account.logout").await.unwrap_err();
    assert!(rejected
        .downcast_ref::<TransportError>()
        .unwrap()
        .rpc_error()
        .unwrap()
        .is("SESSION_PASSWORD_NEEDED"));
    assert_eq!(f.op("account.status").await?["state"], "running");
    assert_eq!(f.op("raw").await?, 42);
    assert_eq!(f.event().await?.id, 1);
    assert!(!f.server.lock().unwrap().calls.contains(&"clear"));

    f.server.lock().unwrap().clear_fails = true;
    assert!(f.op("account.logout").await.is_err());
    assert!(f.op("raw").await.is_err());
    let logged_out = f.op("account.logout").await?;
    assert_eq!(logged_out["state"], "logged_out");
    assert_eq!(logged_out["authorized"], false);
    assert!(logged_out["self_id"].is_null());
    assert_eq!(f.op("account.status").await?, logged_out);
    assert!(f.server.lock().unwrap().calls.ends_with(&[
        "logout",
        "checkpoint",
        "disconnect",
        "clear",
        "clear"
    ]));
    assert_eq!(f.op("account.start").await?["state"], "unauthorized");
    assert!(matches!(
        f.events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

#[tokio::test]
async fn cancelled_logout_caller_does_not_cancel_an_accepted_transition() -> Result<()> {
    let f = Fixture::open(Some(42)).await?;
    f.op("account.connect").await?;
    let (entered, started) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    f.server.lock().unwrap().logout_gate = Some((entered, gate));
    let account = f.account.clone();
    let caller = tokio::spawn(async move { account.invoke(action("account.logout")).await });
    started.await?;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert_eq!(f.op("account.status").await?["state"], "logged_out");
    assert!(f
        .server
        .lock()
        .unwrap()
        .calls
        .ends_with(&["logout", "disconnect", "clear"]));
    Ok(())
}

#[tokio::test]
async fn failed_start_wrong_owner_and_revocation_never_grant_an_action_handle() -> Result<()> {
    let mut f = Fixture::open(Some(42)).await?;
    f.server.lock().unwrap().start_error = Some(rpc(401, "AUTH_KEY_UNREGISTERED"));
    assert!(f.op("account.start").await.is_err());
    assert!(f.op("raw").await.is_err());
    assert!(matches!(
        f.events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    f.op("account.start").await?;
    f.event().await?;
    f.op("account.disconnect").await?;
    f.server.lock().unwrap().owner = Some(99);
    assert!(f.op("account.connect").await.is_err());
    assert_eq!(f.op("account.status").await?["self_id"], 42);
    assert!(f.op("raw").await.is_err());
    f.server.lock().unwrap().owner = Some(42);
    f.op("account.start").await?;
    f.event().await?;
    f.server.lock().unwrap().owner = None;
    let revoked = f.op("account.status").await?;
    assert_eq!(revoked["authorized"], false);
    assert!(f.op("raw").await.is_err());
    f.account.flow.write().await.require_string_auth = true;
    assert!(f
        .op("account.start")
        .await
        .unwrap_err()
        .to_string()
        .contains("STRING_SESSION"));
    assert!(!f.server.lock().unwrap().calls.contains(&"clear"));
    Ok(())
}

#[tokio::test]
async fn login_failures_leave_only_the_retryable_challenge_and_start_once_on_success() -> Result<()>
{
    let mut f = Fixture::open(None).await?;
    f.server.lock().unwrap().logins.extend([
        ("bot", Err(rpc(401, "ACCESS_TOKEN_INVALID"))),
        (
            "qr",
            Ok(LoginState::Qr {
                url: "test-login-token".into(),
                expires: 77,
            }),
        ),
        ("qr", Ok(LoginState::Expired)),
        ("phone", Ok(LoginState::CodeSent)),
        ("code", Err(rpc(400, "PHONE_CODE_INVALID"))),
        ("code", Err(rpc(400, "PHONE_CODE_EXPIRED"))),
        ("phone", Ok(LoginState::CodeSent)),
        (
            "code",
            Ok(LoginState::PasswordRequired {
                hint: Some("private hint".into()),
            }),
        ),
        ("password", Err(TransportError::InvalidPassword)),
        ("password", Ok(LoginState::Authorized)),
    ]);
    let login = |method| {
        f.account.login(
            method,
            match method {
                "phone" => json!({"phone":"+15550100"}),
                "code" => json!({"code":"00000"}),
                "bot" => json!({"token":"fixture-token"}),
                "password" => json!({"password":"fixture-password"}),
                _ => Value::Null,
            },
        )
    };
    assert!(login("bot").await.is_err());
    assert_eq!(login("qr").await?["state"], "qr");
    assert!(f.op("account.status").await?.get("url").is_none());
    assert_eq!(login("qr").await?["state"], "expired");
    assert_eq!(login("phone").await?["state"], "code_sent");
    assert!(login("code").await.is_err());
    assert_eq!(login("status").await?["state"], "code_sent");
    assert!(login("code").await.is_err());
    assert_eq!(login("status").await?["state"], "unauthorized");
    login("phone").await?;
    assert_eq!(login("code").await?["state"], "password_required");
    assert_eq!(login("password").await?["state"], "password_required");
    assert!(f.op("account.status").await?.get("hint").is_none());
    assert!(f.op("raw").await.is_err());
    assert_eq!(login("password").await?["state"], "authorized");
    assert_eq!(f.event().await?.id, 1);
    assert!(f.server.lock().unwrap().logins.is_empty());
    Ok(())
}

#[tokio::test]
async fn passkey_shares_login_state_but_keeps_options_out_of_status() -> Result<()> {
    let mut f = Fixture::open(None).await?;
    let options = || {
        LoginState::PasskeyOptions(json!({"challenge":"device-fixture","rpId":"example.invalid"}))
    };
    f.server.lock().unwrap().logins.extend([
        ("passkey_options", Ok(options())),
        ("phone", Ok(LoginState::CodeSent)),
        ("passkey_options", Ok(options())),
        ("passkey", Ok(LoginState::Expired)),
        ("passkey_options", Ok(options())),
        (
            "passkey",
            Ok(LoginState::PasswordRequired {
                hint: Some("test hint".into()),
            }),
        ),
        ("password", Err(TransportError::InvalidPassword)),
        ("password", Ok(LoginState::Authorized)),
    ]);
    let login = |operation| f.account.login(operation, Value::Null);
    assert_eq!(login("passkey").await?["state"], "expired");
    let issued = login("passkey_options").await?;
    assert_eq!(issued["options"]["challenge"], "device-fixture");
    assert!(login("status").await?.get("options").is_none());
    assert_eq!(f.op("account.status").await?["state"], "unauthorized");
    assert!(f.op("raw").await.is_err());
    // A timer queued by the previous QR phase must not replace this challenge.
    login("poll_qr").await?;
    assert_eq!(login("phone").await?["state"], "code_sent");
    assert_eq!(login("passkey").await?["state"], "expired");
    assert_eq!(login("status").await?["state"], "code_sent");

    login("passkey_options").await?;
    assert_eq!(login("passkey").await?["state"], "expired");
    assert_eq!(login("passkey").await?["state"], "expired");
    login("passkey_options").await?;
    let (a, b) = tokio::join!(login("passkey"), login("passkey"));
    let password = a?;
    assert_eq!(password["state"], "password_required");
    assert_eq!(b?, password);
    assert_eq!(login("passkey_options").await?, password);
    assert_eq!(login("qr").await?, password);
    assert_eq!(login("password").await?, password);
    assert!(f.op("account.status").await?.get("hint").is_none());
    assert!(f.op("raw").await.is_err());
    assert_eq!(login("password").await?["state"], "authorized");
    for operation in ["passkey_options", "passkey", "password"] {
        assert_eq!(login(operation).await?["already_authorized"], true);
    }
    assert_eq!(f.event().await?.sender_id, 42);
    assert!(f.server.lock().unwrap().logins.is_empty());
    f.account.close().await?;
    Ok(())
}

#[tokio::test]
async fn passkey_timeout_probes_for_a_late_authorization_before_issuing_new_options() -> Result<()>
{
    let f = Fixture::open(None).await?;
    f.server.lock().unwrap().logins.extend([
        (
            "passkey_options",
            Ok(LoginState::PasskeyOptions(json!({"challenge":"fixture"}))),
        ),
        ("passkey", Ok(LoginState::Expired)),
    ]);
    f.account.login("passkey_options", Value::Null).await?;
    assert_eq!(
        f.account.login("passkey", Value::Null).await?["state"],
        "expired"
    );
    assert!(f.op("raw").await.is_err());
    f.server.lock().unwrap().owner = Some(42);
    let observed = f.account.login("passkey_options", Value::Null).await?;
    assert_eq!(observed["already_authorized"], true);
    assert_eq!(observed["self_id"], 42);
    assert!(f.server.lock().unwrap().logins.is_empty());
    f.account.close().await?;
    Ok(())
}

#[tokio::test]
async fn passkey_finishes_once_when_a_console_disconnects_during_submission() -> Result<()> {
    let f = Fixture::open(None).await?;
    f.server.lock().unwrap().logins.extend([
        (
            "passkey_options",
            Ok(LoginState::PasskeyOptions(json!({"challenge":"fixture"}))),
        ),
        ("passkey", Ok(LoginState::Authorized)),
    ]);
    f.account.login("passkey_options", Value::Null).await?;
    let (entered, started) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    f.server.lock().unwrap().login_gate = Some((entered, gate));
    let account = Arc::clone(&f.account);
    let caller = tokio::spawn(async move { account.login("passkey", Value::Null).await });
    started.await?;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert_eq!(
        f.account.login("passkey", Value::Null).await?["already_authorized"],
        true
    );
    let calls = f.server.lock().unwrap().calls.clone();
    assert_eq!(calls.iter().filter(|call| **call == "start").count(), 1);
    assert!(f.server.lock().unwrap().logins.is_empty());
    f.account.close().await?;
    Ok(())
}

#[tokio::test]
async fn revocation_seen_by_update_reader_during_logout_keeps_dispatcher_open() -> Result<()> {
    let mut f = Fixture::open(Some(42)).await?;
    let (fail, failure) = oneshot::channel();
    f.server.lock().unwrap().update_failure = Some(failure);
    f.op("account.start").await?;
    f.event().await?;
    let (entered, started) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    f.server.lock().unwrap().logout_gate = Some((entered, gate));
    let account = f.account.clone();
    let logout = tokio::spawn(async move { account.invoke(action("account.logout")).await });
    started.await?;
    let (finished, exited) = oneshot::channel();
    fail.send((rpc(401, "AUTH_KEY_UNREGISTERED"), finished))
        .unwrap();
    exited.await?;
    assert!(!f.events.is_closed());
    release.send(()).unwrap();
    assert_eq!(logout.await??["state"], "logged_out");
    f.server.lock().unwrap().owner = Some(77);
    let restarted = f.op("account.start").await?;
    assert_eq!(restarted["self_id"], 77);
    assert_eq!(f.event().await?.sender_id, 77);
    Ok(())
}

#[tokio::test]
async fn live_connect_and_start_surface_proxy_failure_and_release_the_sender_pool() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let directory = tempfile::tempdir()?;
    let mut settings =
        Settings::from_sources(directory.path(), &serde_yaml_ng::Value::Null, |_| None)?;
    settings.telegram.socks5_proxy = Some(format!("socks5://{address}"));
    let (account, mut events) = Account::from_settings(directory.path(), settings).await?;
    for name in ["account.connect", "account.start"] {
        let reject = async {
            let (mut socket, _) = listener.accept().await?;
            let mut header = [0; 2];
            socket.read_exact(&mut header).await?;
            assert_eq!(header[0], 5);
            let mut methods = vec![0; usize::from(header[1])];
            socket.read_exact(&mut methods).await?;
            socket.write_all(&[5, 0xff]).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (rejected, receipt) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(reject, account.invoke(action(name)))
        })
        .await?;
        rejected?;
        assert!(receipt
            .unwrap_err()
            .downcast_ref::<TransportError>()
            .is_some());
        assert_eq!(
            account.invoke(action("account.status")).await?["state"],
            "paused"
        );
        assert!(account.invoke(action("raw")).await.is_err());
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    account.close().await?;
    assert!(events.recv().await.is_none());
    Ok(())
}

#[tokio::test]
async fn final_close_keeps_the_directory_lease_while_logout_cleanup_needs_retry() -> Result<()> {
    let f = Fixture::open(Some(42)).await?;
    // A worker being spawned can briefly hold a duplicate of the open file.
    let _duplicate = f
        .account
        .flow
        .read()
        .await
        .lease
        .as_ref()
        .unwrap()
        .try_clone()?;
    f.op("account.connect").await?;
    f.server.lock().unwrap().clear_fails = true;
    assert!(f.op("account.logout").await.is_err());
    f.server.lock().unwrap().clear_fails = true;
    assert!(f.account.close().await.is_err());
    let lease = File::open(f.directory.path().join(".pagermaid-session.lock"))?;
    assert!(FileExt::try_lock_exclusive(&lease).is_err());
    f.account.close().await?;
    FileExt::try_lock_exclusive(&lease)?;
    assert_eq!(
        f.server
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| **call == "logout")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn direct_dc_migration_reprobes_and_preserves_other_login_methods() -> Result<()> {
    let fixture = Fixture::open(None).await?;
    let migrate = |dc| {
        let mut request = action("account.migrate_to_dc");
        request.extra = json!({"dc_id":dc});
        fixture.account.invoke(request)
    };
    assert!(migrate(-1).await.is_err());
    fixture.server.lock().unwrap().logins.extend([
        (
            "qr",
            Ok(LoginState::Qr {
                url: "fixture scan".into(),
                expires: 77,
            }),
        ),
        ("phone", Ok(LoginState::CodeSent)),
    ]);
    fixture.account.login("qr", Value::Null).await?;
    assert!(migrate(999).await.is_err());
    assert_eq!(
        fixture.account.login("status", Value::Null).await?["state"],
        "qr"
    );
    assert_eq!(
        migrate(4).await?,
        json!({"dc_id":4,"server_address":"127.0.0.1","port":443})
    );
    assert_eq!(
        fixture.account.login("status", Value::Null).await?["state"],
        "unauthorized"
    );
    fixture
        .account
        .login("phone", json!({"phone":"+15550100"}))
        .await?;
    assert!(migrate(4).await.is_err());
    assert_eq!(
        fixture.account.login("status", Value::Null).await?["state"],
        "code_sent"
    );
    fixture.server.lock().unwrap().owner = Some(42);
    assert!(migrate(4).await.is_err());
    assert_eq!(fixture.op("account.start").await?["self_id"], 42);
    assert_eq!(
        fixture
            .server
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|&&op| op == "migrate")
            .count(),
        1
    );
    fixture.account.close().await?;
    Ok(())
}

#[tokio::test]
async fn qr_retry_recovers_a_late_authorization_before_exporting_another_token() -> Result<()> {
    let mut f = Fixture::open(None).await?;
    f.server
        .lock()
        .unwrap()
        .logins
        .push_back(("qr", Ok(LoginState::Expired)));
    assert_eq!(
        f.account.login("qr", Value::Null).await?["state"],
        "expired"
    );
    f.server.lock().unwrap().owner = Some(42);
    let observed = f.account.login("qr", Value::Null).await?;
    assert_eq!(observed["self_id"], 42);
    assert_eq!(f.event().await?.sender_id, 42);
    f.account.close().await
}
#[tokio::test(start_paused = true)]
async fn tiny_terminal_can_resize_or_switch_to_phone_without_restarting() -> Result<()> {
    for switch in [false, true] {
        let f = Fixture::open(None).await?;
        let qr = || {
            Ok(LoginState::Qr {
                url: "login-token".into(),
                expires: 77,
            })
        };
        let mut answers = VecDeque::from(["1", ""]);
        {
            let mut server = f.server.lock().unwrap();
            server.logins.extend([("qr", qr()), ("qr", qr())]);
            if switch {
                answers.extend(["2", "+15550100"]);
                server
                    .logins
                    .push_back(("phone", Ok(LoginState::Authorized)));
            } else {
                server.logins.push_back(("qr", Ok(LoginState::Authorized)));
            }
        }
        let mut attempts = 0;
        f.account
            .authorize_with(
                true,
                async |_, _| Ok(answers.pop_front().unwrap().into()),
                |_| {
                    attempts += 1;
                    Ok((attempts == 1 || switch).then_some((38, 20)))
                },
            )
            .await?;
        assert_eq!(attempts, 2);
        assert_eq!(f.account.active_owner()?, 42);
        assert!(answers.is_empty());
        f.account.close().await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn terminal_flow_refreshes_qr_or_retries_phone_then_verifies_password() -> Result<()> {
    for qr in [true, false] {
        let f = Fixture::open(None).await?;
        let challenge = LoginState::PasswordRequired { hint: None };
        let mut answers = VecDeque::new();
        {
            let mut server = f.server.lock().unwrap();
            if qr {
                answers.push_back(("1", false));
                for url in ["first", "replacement"] {
                    server.logins.push_back((
                        "qr",
                        Ok(LoginState::Qr {
                            url: url.into(),
                            expires: 77,
                        }),
                    ));
                }
                server.logins.push_back(("qr", Ok(challenge)));
            } else {
                answers.extend([
                    ("invalid", false),
                    ("2", false),
                    ("bad", false),
                    ("+15550100", false),
                    ("00000", true),
                    ("00001", true),
                ]);
                server.logins.extend([
                    ("phone", Err(rpc(400, "PHONE_NUMBER_INVALID"))),
                    ("phone", Ok(LoginState::CodeSent)),
                    ("code", Err(rpc(400, "PHONE_CODE_INVALID"))),
                    ("code", Ok(challenge)),
                ]);
            }
            server.logins.extend([
                ("password", Err(TransportError::InvalidPassword)),
                ("password", Ok(LoginState::Authorized)),
            ]);
        }
        answers.extend([("incorrect", true), ("correct", true)]);
        let mut images = Vec::new();
        f.account
            .authorize_with(
                true,
                async |_, hidden| {
                    let (answer, sensitive) = answers.pop_front().expect("unexpected login prompt");
                    assert_eq!(hidden, sensitive);
                    Ok(answer.to_owned())
                },
                |url| {
                    images.push(url.to_owned());
                    Ok(None)
                },
            )
            .await?;
        assert_eq!(f.account.active_owner()?, 42);
        assert!(answers.is_empty());
        assert!(f.server.lock().unwrap().logins.is_empty());
        if qr {
            assert_eq!(images, ["first", "replacement"]);
        } else {
            assert!(images.is_empty());
        }
        // Resuming a signed-in account must not prompt or issue a new QR.
        f.account
            .authorize_with(
                true,
                async |_, _| panic!("unexpected prompt"),
                |_| panic!("unexpected QR"),
            )
            .await?;
        f.account.close().await?;
        assert!(f.server.lock().unwrap().calls.contains(&"checkpoint"));
    }
    Ok(())
}
