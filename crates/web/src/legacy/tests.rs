use super::*;
use crate::{
    Change, LoginState, LoginStep, Management, ManagementError, Query, WebConfig, WebResult,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::watch;

const PRIVATE: &str = "first-offline-native-console-test-key-32";
const ROTATED: &str = "second-offline-native-console-test-key-32";

#[derive(Default)]
struct Account(AtomicUsize);

#[async_trait::async_trait]
impl Management for Account {
    async fn query(&self, _: Query) -> WebResult<Value> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(ManagementError::Unavailable)
    }

    async fn apply(&self, _: Change) -> WebResult<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn login(&self, step: LoginStep) -> WebResult<LoginState> {
        self.0.fetch_add(1, Ordering::Relaxed);
        match step {
            LoginStep::Qr => Ok(LoginState::Qr("tg://login?token=fixture".into())),
            LoginStep::Password(pw) if pw == "rescan" => {
                Ok(LoginState::Qr("tg://login?token=fixture".into()))
            }
            LoginStep::Password(pw) if pw == "fixture" => Ok(LoginState::Authorized),
            LoginStep::Password(_) => Ok(LoginState::PasswordRequired {
                hint: "fixture hint".into(),
            }),
            LoginStep::PasskeyOptions => {
                Ok(LoginState::PasskeyOptions(json!({"challenge":"offline"})))
            }
            LoginStep::Passkey(assertion) => {
                let expected = assertion_fixture();
                if serde_json::to_value(assertion).unwrap() != expected {
                    return Err(ManagementError::Rejected("Invalid test assertion"));
                }
                Ok(LoginState::Authorized)
            }
            _ => Err(ManagementError::Unsupported),
        }
    }
}

fn assertion_fixture() -> Value {
    json!({"id":"opaque","rawId":"raw","type":"public-key","response":{
        "clientDataJSON":"opaque JSON","authenticatorData":"opaque data",
        "signature":"opaque assertion","userHandle":"opaque handle"
    }})
}

fn packet(view: &str, data: Value, headers: Value) -> Value {
    json!({"view":view, "data":data, "headers":headers})
}

#[tokio::test]
async fn only_the_active_native_console_session_can_forward_login() {
    let (keys, rx) = watch::channel(PRIVATE.to_string());
    let mut config = WebConfig::from_watch(rx, 1514);
    config.allowed_origins = vec!["*".into()];
    let backend = Arc::new(Account::default());
    let router = crate::build("127.0.0.1:1234".parse().unwrap(), backend.clone(), config).unwrap();
    let forward = LegacyConsole::new(router.clone());
    let request = Request::post("/pagermaid/api/login")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"password":PRIVATE}).to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let session: Value = serde_json::from_slice(&bytes).unwrap();
    let token = session["data"]["token"].as_str().unwrap();
    let browser = json!({"host":"localhost","token_ck":token,"origin":"http://localhost"});
    let steps = [
        ("web_login_qrcode", Value::Null, 1, "未扫码"),
        (
            "web_login_password",
            json!({"password":"retry"}),
            2,
            "密码错误",
        ),
        (
            "web_login_password",
            json!({"password":"rescan"}),
            1,
            "需要重新扫码",
        ),
        ("get_passkey_parameters", Value::Null, 1, "Success"),
        ("verify_passkey", assertion_fixture(), 0, "登录成功"),
        ("verify_2fa", json!({"password":"fixture"}), 0, "登录成功"),
    ];
    for (view, data, status, msg) in &steps {
        let reply = forward
            .forward(packet(view, data.clone(), browser.clone()))
            .await
            .unwrap();
        assert_eq!(reply["status"], *status);
        assert_eq!(reply["msg"], *msg);
    }
    let calls = || backend.0.load(Ordering::Relaxed);
    assert_eq!(calls(), steps.len());
    for (view, data, _, _) in &steps {
        for headers in [
            json!({"host":"localhost"}),
            json!({"host":"localhost","token":"invalid"}),
            json!({"host":"localhost","token_ck":token,"origin":"https://other.invalid"}),
            json!({"host":"localhost","token":"invalid","token_ck":token}),
        ] {
            assert!(forward
                .forward(packet(view, data.clone(), headers))
                .await
                .is_err());
        }
    }
    assert!(forward
        .forward(packet(
            "verify_2fa",
            json!({"password":"fixture"}),
            json!({"host":"localhost","token_ck":token,"sec_fetch_site":"cross-site"})
        ))
        .await
        .is_err());
    assert_eq!(calls(), steps.len());

    // Rotate at the running router. A once-valid cookie may not authorize any step.
    keys.send_replace(ROTATED.into());
    for (view, data, _, _) in &steps {
        assert!(forward
            .forward(packet(view, data.clone(), browser.clone()))
            .await
            .is_err());
    }
    assert_eq!(calls(), steps.len());

    let management_steps = [
        ("add_command_alias", json!({"items":[]})),
        ("set_ignore_group_status", json!({"id":-42,"status":true})),
        ("clear_ignore_group", json!({})),
        (
            "set_local_plugin_status",
            json!({"plugin":"fixture","status":true}),
        ),
        ("remove_local_plugin", json!({"plugin":"fixture"})),
        ("get_remote_plugins", Value::Null),
        ("get_log", json!(3)),
    ];
    for weak in [
        "secret_key",
        " RANDOM_STRING_HERE ",
        "short",
        "                                ",
        "",
    ] {
        keys.send_replace(weak.into());
        // Keyless loopback traditionally accepts direct native requests. The
        // forwarder still requires the native guard's private-key snapshot.
        let headers =
            json!({"host":"localhost","token":if weak.is_empty() { "test" } else { weak }});
        for (view, data) in management_steps
            .iter()
            .map(|(v, d)| (*v, d))
            .chain(steps.iter().map(|(v, d, _, _)| (*v, d)))
        {
            assert!(
                forward
                    .forward(packet(view, data.clone(), headers.clone()))
                    .await
                    .is_err(),
                "{view}"
            );
        }
    }
    assert_eq!(calls(), steps.len());
    let direct = Request::get("/pagermaid/api/web_login")
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(direct).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(calls(), steps.len() + 1);
}
