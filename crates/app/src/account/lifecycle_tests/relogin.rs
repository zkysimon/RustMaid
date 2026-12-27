use super::*;
use pagermaid_web::{LoginState as Reply, LoginStep, Relogin};
use std::{fs, path::PathBuf};

const ID: &str = "0123456789abcdef0123456789abcdef";

fn step(step: LoginStep) -> Relogin {
    Relogin::Step {
        id: ID.into(),
        step,
    }
}

fn confirm() -> Relogin {
    Relogin::Confirm {
        id: ID.into(),
        owner: 42,
    }
}

async fn stage(f: &Fixture, server: &Arc<Mutex<Server>>) -> Result<PathBuf> {
    f.account
        .replacement
        .stage_for_test(
            ID,
            f.account.active_owner()?,
            Box::new(Scripted(server.clone())),
        )
        .await
}

#[tokio::test]
async fn string_session_blocks_replacement_before_creating_a_login() -> Result<()> {
    let f = Fixture::open(Some(42)).await?;
    f.op("account.start").await?;
    let mut config = AccountConfig::new(f.directory.path().join("unused.session"), 1, "test");
    config.session_string = Some("opaque".into());
    let replacement = Arc::new(crate::account::relogin::Replacement::new(&config));
    assert!(matches!(
        replacement.handle(&f.account, Relogin::Status).await?,
        Reply::Current {
            owner: Some(42),
            string_session: true
        }
    ));
    let start = Relogin::Start {
        id: ID.into(),
        owner: 42,
        step: LoginStep::Qr,
    };
    assert!(replacement.handle(&f.account, start).await.is_err());
    assert!(!config.session_path.exists());
    assert_eq!(f.account.active_owner()?, 42);
    f.account.close().await
}

#[tokio::test]
async fn replace_only_after_verification_and_confirmation() -> Result<()> {
    let mut f = Fixture::open(Some(77)).await?;
    f.op("account.start").await?;
    f.event().await?;
    let live = f.directory.path().join("pagermaid-rust.session");
    let original = fs::read(&live)?;
    let server = Arc::new(Mutex::new(Server {
        logins: VecDeque::from([
            ("phone", Ok(LoginState::CodeSent)),
            (
                "code",
                Ok(LoginState::PasswordRequired {
                    hint: Some("fixture".into()),
                }),
            ),
            ("password", Err(TransportError::InvalidPassword)),
            ("password", Ok(LoginState::Authorized)),
        ]),
        ..Server::default()
    }));
    let temp = stage(&f, &server).await?;
    fs::write(&temp, b"verified fixture")?;
    let account = &f.account;
    assert!(matches!(
        account.relogin(Relogin::Status).await?,
        Reply::Current {
            owner: Some(77),
            string_session: false
        }
    ));
    assert!(matches!(
        account
            .relogin(step(LoginStep::Phone("+15550100".into())))
            .await?,
        Reply::CodeSent
    ));
    assert!(matches!(account.relogin(confirm()).await?, Reply::Expired));
    assert!(matches!(
        account.relogin(step(LoginStep::Code("123".into()))).await?,
        Reply::PasswordRequired { .. }
    ));
    assert!(
        matches!(account.relogin(step(LoginStep::Password("bad".into()))).await?, Reply::PasswordRequired { hint } if hint == "fixture")
    );
    assert!(matches!(
        account
            .relogin(step(LoginStep::Password("correct".into())))
            .await?,
        Reply::Review { owner: 42 }
    ));
    for stale in [
        Relogin::Confirm {
            id: "other tab".into(),
            owner: 42,
        },
        Relogin::Confirm {
            id: ID.into(),
            owner: 77,
        },
        step(LoginStep::Qr),
    ] {
        assert!(matches!(account.relogin(stale).await?, Reply::Expired));
    }
    assert_eq!(account.active_owner()?, 77);
    f.op("raw").await?;
    assert_eq!(fs::read(&live)?, original);
    assert!(matches!(
        account.relogin(confirm()).await?,
        Reply::Restarting { installed: true }
    ));
    assert_eq!(fs::read(&live)?, b"verified fixture");
    assert!(!temp.exists());
    assert!(f.op("raw").await.is_err());
    assert!(matches!(account.relogin(confirm()).await?, Reply::Expired));
    assert_eq!(
        f.server.lock().unwrap().calls,
        ["probe", "start", "execute", "checkpoint", "disconnect"]
    );
    assert!(!server.lock().unwrap().calls.contains(&"start"));
    let contender = File::open(f.directory.path().join(".pagermaid-session.lock"))?;
    assert!(FileExt::try_lock_exclusive(&contender).is_err());
    account.close().await?;
    FileExt::try_lock_exclusive(&contender)?;
    Ok(())
}

#[tokio::test]
async fn cancelled_expired_or_invalid_candidate_preserves_the_pump_and_original_file() -> Result<()>
{
    let mut f = Fixture::open(Some(42)).await?;
    f.op("account.start").await?;
    f.event().await?;
    let account = &f.account;
    let live = f.directory.path().join("pagermaid-rust.session");
    let original = fs::read(&live)?;
    assert!(account
        .relogin(Relogin::Start {
            id: ID.into(),
            owner: 77,
            step: LoginStep::Qr
        })
        .await
        .is_err());
    for reason in ["cancel", "timeout", "revoked", "changed"] {
        let server = Arc::new(Mutex::new(Server {
            logins: VecDeque::from([
                (
                    "qr",
                    Ok(LoginState::Qr {
                        url: "tg://login?token=test".into(),
                        expires: 123,
                    }),
                ),
                ("qr", Ok(LoginState::Authorized)),
            ]),
            ..Server::default()
        }));
        let temp = stage(&f, &server).await?;
        assert!(matches!(
            account.relogin(step(LoginStep::Qr)).await?,
            Reply::Qr(_)
        ));
        assert!(matches!(
            account.relogin(step(LoginStep::Qr)).await?,
            Reply::Review { owner: 42 }
        ));
        match reason {
            "cancel" => assert!(matches!(
                account.relogin(Relogin::Cancel { id: ID.into() }).await?,
                Reply::Cancelled
            )),
            "timeout" => {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(301)).await;
                tokio::task::yield_now().await;
                tokio::time::resume();
            }
            _ => {
                server.lock().unwrap().owner = (reason == "changed").then_some(999);
                assert!(account.relogin(confirm()).await.is_err());
            }
        }
        assert!(matches!(account.relogin(confirm()).await?, Reply::Expired));
        if matches!(reason, "cancel" | "timeout") {
            assert!(server.lock().unwrap().calls.contains(&"logout"));
        }
        assert!(!temp.exists());
        assert_eq!(fs::read(&live)?, original);
        assert_eq!(account.active_owner()?, 42);
        f.op("raw").await?;
    }
    assert!(!f.server.lock().unwrap().calls.contains(&"checkpoint"));
    assert!(!f.server.lock().unwrap().calls.contains(&"logout"));
    account.close().await
}

#[tokio::test]
async fn old_sqlite_companions_block_install_even_after_shutdown() -> Result<()> {
    let mut f = Fixture::open(Some(77)).await?;
    f.op("account.start").await?;
    f.event().await?;
    let live = f.directory.path().join("pagermaid-rust.session");
    let original = fs::read(&live)?;
    let server = Arc::new(Mutex::new(Server {
        logins: VecDeque::from([("qr", Ok(LoginState::Authorized))]),
        ..Server::default()
    }));
    let temp = stage(&f, &server).await?;
    fs::write(&temp, b"replacement")?;
    fs::write(live.with_extension("session-wal"), b"fixture")?;
    assert!(matches!(
        f.account.relogin(step(LoginStep::Qr)).await?,
        Reply::Review { .. }
    ));
    assert!(matches!(
        f.account.relogin(confirm()).await?,
        Reply::Restarting { installed: false }
    ));
    assert_eq!(fs::read(live)?, original);
    assert!(!temp.exists());
    f.account.close().await
}
