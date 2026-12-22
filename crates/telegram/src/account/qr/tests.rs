use super::*;
use crate::{AccountConfig, RpcError};
use std::future::ready;

fn migrate(dc: i32) -> LoginToken {
    tl::types::auth::LoginTokenMigrateTo {
        dc_id: dc,
        token: vec![1, 2],
    }
    .into()
}

fn rejected(code: i32, name: &str) -> InvocationError {
    InvocationError::Rpc(RpcError {
        code,
        name: name.into(),
        value: None,
        caused_by: None,
    })
}

#[tokio::test]
async fn qr_import_uses_the_requested_dc_and_retains_only_a_confirmed_home() {
    let root = tempfile::tempdir().unwrap();
    let mut account = Account::connect(AccountConfig::new(
        root.path().join("qr.session"),
        42,
        "fixture",
    ))
    .await
    .unwrap();
    // All Telegram replies below are scripted. Even a hint lookup stays offline.
    account.close().await.unwrap();
    let original = account.pool.session.home_dc_id().unwrap();
    let dc = if original == 4 { 2 } else { 4 };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i32;
    let token = tl::types::auth::LoginToken {
        token: vec![1, 2],
        expires: now + 60,
    };
    let state = account
        .qr_response(Ok(token.into()), 0, |_, _| async { unreachable!() })
        .await
        .unwrap();
    assert!(matches!(&state, LoginState::Qr { url, .. } if url == "tg://login?token=AQI"));
    assert!(state == account.qr_login().await.unwrap());
    assert!(account.migrate_to_dc(dc).await.is_err()); // no connection to acknowledge it
    assert_eq!(account.pool.session.home_dc_id().unwrap(), original);

    let state = account
        .qr_response(Ok(migrate(dc)), 1, |actual_dc, request| {
            assert_eq!(actual_dc, dc);
            assert_eq!(request.token, [1, 2]);
            ready(Err(rejected(400, "AUTH_TOKEN_EXPIRED")))
        })
        .await
        .unwrap();
    assert!(state == LoginState::Expired);
    assert_eq!(account.pool.session.home_dc_id().unwrap(), original);
    assert!(account
        .qr_response(Ok(migrate(999)), 1, |_, _| async { unreachable!() })
        .await
        .is_err());
    let state = account
        .qr_response(Ok(migrate(dc)), 2, |_, _| {
            ready(Err(rejected(401, "SESSION_PASSWORD_NEEDED")))
        })
        .await
        .unwrap();
    assert!(matches!(state, LoginState::PasswordRequired { .. }));
    assert_eq!(account.pool.session.home_dc_id().unwrap(), dc);
    assert!(matches!(account.challenge, Challenge::Password(_)));
    assert!(account.migrate_to_dc(original).await.is_err());

    let accepted = tl::types::auth::Authorization {
        setup_password_required: false,
        otherwise_relogin_days: None,
        tmp_sessions: None,
        future_auth_token: None,
        user: crate::account::tests::user(42, true),
    };
    account
        .accept_owner(&crate::account::tests::user(42, true))
        .await
        .unwrap();
    let mut other = accepted.clone();
    other.user = crate::account::tests::user(99, true);
    assert!(account
        .qr_response(Ok(migrate(original)), 3, |_, _| ready(Ok(
            tl::types::auth::LoginTokenSuccess {
                authorization: other.into()
            }
            .into(),
        )))
        .await
        .is_err());
    assert_eq!(account.pool.session.home_dc_id().unwrap(), dc);
    let state = account
        .qr_response(Ok(migrate(original)), 3, |actual, import| {
            assert_eq!(actual, original);
            assert_eq!(import.token, [1, 2]);
            ready(Ok(tl::types::auth::LoginTokenSuccess {
                authorization: accepted.into(),
            }
            .into()))
        })
        .await
        .unwrap();
    assert!(state == LoginState::Authorized);
    assert_eq!(account.pool.session.home_dc_id().unwrap(), original);
    assert!(matches!(account.challenge, Challenge::None));
}

#[tokio::test]
async fn direct_migration_confirms_the_endpoint_before_persisting_it_on_reopen() {
    let root = tempfile::tempdir().unwrap();
    let source = crate::AccountSession::new(AccountConfig::new(
        root.path().join("qr.session"),
        42,
        "fixture",
    ))
    .unwrap();
    let mut account = source.connect().await.unwrap();
    account.close().await.unwrap();
    let old = account.pool.session.home_dc_id().unwrap();
    let dc = if old == 4 { 2 } else { 4 };
    let remote = |id| {
        tl::types::NearestDc {
            country: "ZZ".into(),
            this_dc: id,
            nearest_dc: id,
        }
        .into()
    };
    let pending = "tg://login?token=pending";
    account.challenge = Challenge::Qr {
        url: pending.to_owned(),
        expires: i32::MAX,
        seen: 0,
    };
    assert!(account
        .migrate_pending(dc, |_, _| ready(Ok(remote(old))))
        .await
        .is_err());
    assert_eq!(account.pool.session.home_dc_id().unwrap(), old);
    assert!(matches!(&account.challenge, Challenge::Qr {url, ..} if url == pending));
    let expected = account.pool.session.dc_option(dc).unwrap().unwrap().ipv4;
    let response = account
        .migrate_pending(dc, |selected, _| {
            assert_eq!(selected, dc);
            ready(Ok(remote(dc)))
        })
        .await
        .unwrap();
    assert_eq!(response, std::net::SocketAddr::V4(expected));
    assert!(matches!(account.challenge, Challenge::None));
    drop(account);
    let reopened = source.connect().await.unwrap();
    assert_eq!(reopened.pool.session.home_dc_id().unwrap(), dc);
    reopened.close().await.unwrap();
}
