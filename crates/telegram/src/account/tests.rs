use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_client::tl::Deserializable;

pub(super) fn user(id: i64, is_self: bool) -> tl::enums::User {
    let bytes = STANDARD
        .decode("g8y4sQMAAAAAAAAAIQAAAAAAAADbAwAAAAAAAAZUZXN0ZXIA")
        .unwrap();
    let tl::enums::User::User(mut user) = tl::enums::User::from_bytes(&bytes).unwrap() else {
        panic!("expected user fixture")
    };
    user.id = id;
    user.is_self = is_self;
    user.into()
}

#[tokio::test]
async fn memory_session_restarts_keep_cursors_and_owner_until_logout() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("untouched.session");
    std::fs::write(&path, b"other storage").unwrap();
    let mut config = AccountConfig::new(&path, 123, "fixture");
    config.session_string = Some(crate::session_tests::pyro_string(18, 8, true));
    let mut store = AccountSession::new(config).unwrap();
    let (mut output, dispatcher) = mpsc::channel(1);
    for old in 0..4 {
        let mut account = store.connect().await.unwrap();
        assert!(account.accept_owner(&user(99, true)).await.is_err());
        assert!(account.accept_owner(&user(33, false)).await.is_err());
        assert_eq!(account.accept_owner(&user(33, true)).await.unwrap(), 33);
        let session = &account.pool.session;
        assert_eq!(session.updates_state().await.unwrap().pts, old);
        assert!(session.dc_option(2).unwrap().unwrap().auth_key == Some([18; 256]));
        session
            .set_update_state(UpdateState::Primary {
                pts: old + 1,
                date: 123,
                seq: old + 1,
            })
            .await
            .unwrap();
        let events = account.resume_updates(33).await.unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        stop.send(()).unwrap();
        output = events.forward(output, stopped).await.unwrap();
        assert!(!dispatcher.is_closed());
        account.close().await.unwrap();
        assert!(account.authorized_handle().await.is_err());
        assert!(account.logout().await.is_err());
    }
    store.clear_after_logout().await.unwrap();
    let fresh = store.connect().await.unwrap();
    assert!(fresh
        .pool
        .session
        .dc_option(2)
        .unwrap()
        .unwrap()
        .auth_key
        .is_none());
    assert_eq!(fresh.pool.session.updates_state().await.unwrap().pts, 0);
    assert_eq!(fresh.accept_owner(&user(99, true)).await.unwrap(), 99);
    fresh.close().await.unwrap();
    let reopened = store.connect().await.unwrap();
    assert!(reopened.accept_owner(&user(33, true)).await.is_err());
    reopened.close().await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"other storage");
}

#[test]
fn premium_requires_the_verified_full_user_and_tracks_subscription_changes() {
    let tl::enums::User::User(mut me) = user(33, true) else {
        unreachable!()
    };
    me.premium = true;
    assert_eq!(owner_premium(&me.clone().into(), 33), Some(true));
    assert_eq!(owner_premium(&me.clone().into(), 99), None);
    me.is_self = false;
    assert_eq!(owner_premium(&me.clone().into(), 33), None);
    me.is_self = true;
    me.min = true;
    assert_eq!(owner_premium(&me.clone().into(), 33), None);
    me.min = false;
    me.bot = true;
    assert_eq!(owner_premium(&me.clone().into(), 33), Some(false));
    me.bot = false;
    me.premium = false;
    assert_eq!(owner_premium(&me.into(), 33), Some(false));
}

#[tokio::test]
async fn invalid_code_is_retryable_but_expired_code_invalidates_the_challenge() {
    let dir = tempfile::tempdir().unwrap();
    let config = AccountConfig::new(dir.path().join("account.session"), 123, "fixture");
    let mut account = Account::connect(config).await.unwrap();
    account.challenge = Challenge::Code {
        phone: "fixture".into(),
        hash: "fixture".into(),
        email_code: false,
    };
    for name in [
        "PHONE_CODE_INVALID",
        "EMAIL_VERIFY_CODE_INVALID",
        "PHONE_CODE_EXPIRED",
    ] {
        let error = crate::RpcError {
            code: 400,
            name: name.into(),
            value: None,
            caused_by: None,
        };
        let result = account
            .code_response(Err(InvocationError::Rpc(error)))
            .await;
        let error = result.err().expect("code rejection");
        assert!(error.rpc_error().unwrap().is(name));
        assert_eq!(
            matches!(account.challenge, Challenge::Code { .. }),
            name != "PHONE_CODE_EXPIRED"
        );
    }
    assert!(matches!(
        account.sign_in_code("expired").await,
        Err(TransportError::Invalid("Request a sign-in code first"))
    ));
    assert!(matches!(
        account.sign_in_password("unrequested").await,
        Err(TransportError::Invalid(_))
    ));
    account.close().await.unwrap();
}
