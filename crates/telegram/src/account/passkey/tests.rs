use super::*;
use crate::{AccountConfig, AccountSession, RpcError};
use base64::engine::general_purpose::STANDARD;
use grammers_client::session::types::{PeerId, PeerInfo};
use serde_json::json;
use std::future::ready;

fn reply(options: Value) -> tl::enums::auth::PasskeyLoginOptions {
    tl::types::auth::PasskeyLoginOptions {
        options: tl::types::DataJson {
            data: options.to_string(),
        }
        .into(),
    }
    .into()
}

fn options() -> Value {
    json!({"challenge":"fixture", "rpId":"example.invalid", "timeout":45000, "userVerification":"required",
        "hints":["security-key"], "extensions":{"uvm":true},
        "allowCredentials":[{"type":"public-key","id":"fixture-id","transports":["usb"]}]})
}

// Non-verifiable transport markers. Only the scripted Telegram reply supplies an identity.
fn assertion() -> Value {
    json!({"id":"device-id","type":"public-key","rawId":"/w==", "response":{
        "authenticatorData":"+/8=", "signature":"-w",
        "clientDataJSON":STANDARD.encode(b"{ \"fixture\" : true }\r\n"),
        "userHandle":STANDARD.encode("device-handle"),
    }})
}

fn failure(code: i32, name: &str) -> InvocationError {
    InvocationError::Rpc(RpcError {
        code,
        name: name.into(),
        value: None,
        caused_by: None,
    })
}

async fn open() -> (tempfile::TempDir, AccountSession, Account) {
    let dir = tempfile::tempdir().unwrap();
    let source = AccountSession::new(AccountConfig::new(
        dir.path().join("fixture.session"),
        42,
        "fixture-app",
    ))
    .unwrap();
    let account = source.connect().await.unwrap();
    // Even calls outside the scripted RPCs (e.g. fetching a password hint) stay offline.
    account.close().await.unwrap();
    (dir, source, account)
}

async fn begin(account: &mut Account) -> i32 {
    let dc = account.pool.session.home_dc_id().unwrap();
    let mut data = options();
    data["timeout"] = "45000".into();
    data["api_hash"] = "private-server-marker".into();
    let result = account
        .begin_passkey(|actual, init| {
            assert_eq!(actual, dc);
            assert_eq!(init.api_id, 42);
            assert_eq!(init.api_hash, "fixture-app");
            ready(Ok(reply(
                json!({"publicKey":data, "other":"private-marker"}),
            )))
        })
        .await
        .unwrap();
    let LoginState::PasskeyOptions(result) = result else {
        panic!("expected options")
    };
    assert_eq!(result, options());
    dc
}

#[tokio::test]
async fn passkey_reuses_options_and_finishes_once_on_the_issuing_dc() {
    let (_dir, _source, mut account) = open().await;
    let dc = begin(&mut account).await;
    let LoginState::PasskeyOptions(cached) = account.passkey_options().await.unwrap() else {
        panic!("expected cached options")
    };
    assert_eq!(cached, options());

    let state = account
        .finish_passkey(&assertion(), |actual, finish| {
            assert_eq!(actual, dc);
            assert!(finish.from_dc_id.is_none() && finish.from_auth_key_id.is_none());
            let tl::enums::InputPasskeyCredential::PublicKey(key) = finish.credential;
            assert_eq!(key.id, "device-id");
            assert_eq!(key.raw_id, "_w");
            let tl::enums::InputPasskeyResponse::Login(response) = key.response else {
                panic!("expected login")
            };
            let tl::enums::DataJson::Json(data) = response.client_data;
            assert_eq!(data.data.as_bytes(), b"{ \"fixture\" : true }\r\n");
            assert_eq!(response.authenticator_data, [251, 255]);
            assert_eq!(response.signature, [251]);
            assert_eq!(response.user_handle, "device-handle");
            ready(Ok(tl::types::auth::Authorization {
                setup_password_required: false,
                otherwise_relogin_days: None,
                tmp_sessions: None,
                future_auth_token: None,
                user: super::super::tests::user(33, true),
            }
            .into()))
        })
        .await
        .unwrap();
    assert!(matches!(state, LoginState::Authorized));
    assert!(matches!(
        account
            .pool
            .session
            .peer(PeerId::self_user())
            .await
            .unwrap(),
        Some(PeerInfo::User { id: 33, .. })
    ));
    assert!(matches!(
        account.sign_in_passkey(&assertion()).await,
        Ok(LoginState::Expired)
    ));
}

#[tokio::test]
async fn passkey_rejects_an_expired_changed_dc_or_reopened_challenge_locally() {
    let (_dir, source, mut account) = open().await;
    begin(&mut account).await;
    let Challenge::Passkey(pending) = &mut account.challenge else {
        panic!("expected challenge")
    };
    pending.deadline = Instant::now();
    assert!(matches!(
        account.sign_in_passkey(&assertion()).await,
        Ok(LoginState::Expired)
    ));
    let dc = begin(&mut account).await;
    account
        .pool
        .session
        .set_home_dc_id(if dc == 2 { 4 } else { 2 })
        .await
        .unwrap();
    assert!(matches!(
        account.sign_in_passkey(&assertion()).await,
        Ok(LoginState::Expired)
    ));
    begin(&mut account).await;
    drop(account);
    let mut next = source.connect().await.unwrap();
    next.close().await.unwrap();
    assert!(matches!(
        next.sign_in_passkey(&assertion()).await,
        Ok(LoginState::Expired)
    ));
}

#[tokio::test]
async fn passkey_propagates_2fa_expiry_and_safe_rejections() {
    let (_dir, _source, mut account) = open().await;
    begin(&mut account).await;
    let state = account
        .finish_passkey(&assertion(), |_, _| {
            ready(Err(failure(401, "SESSION_PASSWORD_NEEDED")))
        })
        .await
        .unwrap();
    assert!(matches!(state, LoginState::PasswordRequired { .. }));
    assert!(matches!(account.challenge, Challenge::Password(_)));
    begin(&mut account).await;
    let state = account
        .finish_passkey(&assertion(), |_, _| ready(Err(failure(500, "TIMEOUT"))))
        .await
        .unwrap();
    assert!(matches!(state, LoginState::Expired));
    for (code, error) in [
        (303, "USER_MIGRATE"),
        (400, "PASSKEY_ORIGIN_MISMATCH"),
        (400, "private-marker"),
    ] {
        let dc = begin(&mut account).await;
        let result = account
            .finish_passkey(&assertion(), |_, _| ready(Err(failure(code, error))))
            .await;
        assert!(!result
            .err()
            .expect("expected RPC rejection")
            .to_string()
            .contains("private-marker"));
        assert!(matches!(account.challenge, Challenge::None));
        assert_eq!(account.pool.session.home_dc_id().unwrap(), dc);
    }
    begin(&mut account).await;
    let result = account
        .finish_passkey(&assertion(), |_, _| {
            ready(Ok(tl::types::auth::AuthorizationSignUpRequired {
                terms_of_service: None,
            }
            .into()))
        })
        .await;
    assert!(result.is_err());
    assert!(account
        .pool
        .session
        .peer(PeerId::self_user())
        .await
        .unwrap()
        .is_none());
}

#[test]
fn passkey_malformed_input_and_options_omit_supplied_data_from_errors() {
    for (key, value) in [
        ("signature", json!("private-marker!")),
        ("clientDataJSON", json!("/w==")),
        ("userHandle", json!("/w==")),
    ] {
        let mut credential = assertion();
        credential["response"][key] = value;
        assert_eq!(
            finish_request(&credential).err().unwrap().to_string(),
            INVALID_ASSERTION
        );
    }
    let mut credential = assertion();
    credential["response"]["userHandle"] = Value::Null;
    assert!(finish_request(&credential)
        .err()
        .unwrap()
        .to_string()
        .contains("user handle"));
    let mut credential = assertion();
    credential["type"] = "private-marker".into();
    assert!(finish_request(&credential).is_err());
    let malformed = reply(json!({"publicKey":{"rpId": "private-marker"}}));
    assert_eq!(
        Pending::from_reply(2, malformed).err().unwrap().to_string(),
        INVALID_OPTIONS
    );
}
