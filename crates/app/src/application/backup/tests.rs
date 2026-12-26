use std::{collections::VecDeque, path::PathBuf, sync::Mutex as SyncMutex};

use super::super::framework::WorkerEndpoint;
use super::*;
use crate::instance::Instance;
#[path = "../../../tests/support/backup.rs"]
mod fixture;

#[derive(Default)]
struct Account(SyncMutex<VecDeque<Value>>);

#[async_trait]
impl Transport for Account {
    async fn invoke(&self, _: Action) -> Result<Value> {
        panic!("unbound account action")
    }
    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        assert_eq!(owner, 42);
        let step = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected network action");
        if action.op == "raw" {
            assert_eq!(action.extra["tl"], step["expect"]["extra"]["tl"]);
        } else {
            assert_eq!(action.op, "edit");
            assert_eq!(
                (action.chat_id, action.message_id),
                (42, step["edit"].as_i64())
            );
            if let Some(text) = step["text"].as_str() {
                assert_eq!(action.text, text);
            }
        }
        Ok(step["value"].clone())
    }
}

fn request(id: u64) -> Action {
    Action {
        op: "pagermaid.command".into(),
        chat_id: 888,
        message_id: Some(999),
        text: "untrusted".into(),
        extra: json!({"method":"recovery","packet_id":id,"outgoing":true,"params":{"arguments":""}}),
    }
}

#[tokio::test]
async fn backup_worker_cannot_substitute_an_sdk_message_or_another_workers_delivery() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let runtime = Runtime::open(Instance::open(dir.path())?, None, account.clone())?;
    runtime.reload().await?;
    let generation = runtime.generation().await?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&runtime),
        account,
    };
    for (text, outgoing, sender, kind) in [
        (",recovery", false, 77, "message"),
        (",backup", true, 42, "message"),
        ("unrelated", true, 42, "message"),
        (",recovery", true, 77, "message"),
        (",recovery", true, 42, "edited"),
    ] {
        let (mut event, _) = fixture::packet(20, text, None);
        event.outgoing = outgoing;
        event.sender_id = sender;
        event.kind = kind.into();
        let delivery = runtime
            .deliveries
            .pin(Arc::new(event), generation.clone())?;
        assert!(endpoint.invoke(request(delivery.id)).await.is_err());
    }
    let (event, _) = fixture::packet(21, ",recovery", Some(19));
    let delivery = runtime
        .deliveries
        .pin(Arc::new(event), generation.clone())?;
    let mut injected = request(delivery.id);
    injected.extra["params"]["archive"] = json!("external.tar.gz");
    assert!(endpoint.invoke(injected).await.is_err());
    assert!(runtime
        .run_backup(delivery.id, "recovery", Some(&Arc::new(Mutex::new(()))))
        .await
        .is_err());
    let expired = delivery.id;
    drop(delivery);
    assert!(endpoint.invoke(request(expired)).await.is_err());
    assert!(runtime.take_restore().await.is_none());
    runtime.close_plugins().await
}

#[tokio::test]
#[ignore = "uses the paired native snapshot reader in PAGERMAID_TEST_APP"]
async fn verified_owner_receipt_stages_one_restore_and_never_writes_live_files() -> Result<()> {
    let program = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_APP").context("missing PAGERMAID_TEST_APP")?,
    );
    let temp = tempfile::tempdir()?;
    let instance = Arc::new(Instance::open(temp.path())?);
    let account = Arc::new(Account::default());
    let journal = Arc::new(crate::journal::Journal::open(&instance.root)?);
    let runtime =
        Runtime::open_with_journal(instance.clone(), None, account.clone(), Some(journal))?;
    runtime.reload().await?;
    let asset = instance.root.join("data/asset");
    std::fs::write(&asset, b"approved")?;
    let receipt = pagermaid_backup::command::create(&instance.root, &program)?;
    let saved = Catalog::load(temp.path(), Some("ja"));
    let text = saved.text("backup_receipt", SUCCESS);
    let (source, source_message) = fixture::packet(19, text, None);
    runtime.backup.lock().await.latest = Some((Origin::from_event(&source)?, receipt, text.into()));
    std::fs::write(&asset, b"live")?;
    let generation = runtime.generation().await?;
    let (wrong, wrong_msg) = fixture::packet(20, ",recovery", Some(18));
    account.0.lock().unwrap().extend([
        fixture::read(wrong_msg),
        fixture::read(fixture::packet(18, "unrelated", None).1),
        json!({"edit":20}),
    ]);
    assert!(runtime.dispatch(wrong).await.is_err());
    assert!(runtime.take_restore().await.is_none());
    // Even a matching message ID and text cannot substitute a foreign sender
    // or a delegated business message for the original owner receipt.
    let mut foreign = source_message.clone();
    foreign.from_id = Some(grammers_tl_types::types::PeerUser { user_id: 77 }.into());
    let mut delegated = source_message.clone();
    delegated.via_business_bot_id = Some(88);
    for (id, target) in [(21, foreign), (22, delegated)] {
        let (event, message) = fixture::packet(id, ",recovery", Some(19));
        account.0.lock().unwrap().extend([
            fixture::read(message),
            fixture::read(target),
            json!({"edit":id}),
        ]);
        assert!(runtime.dispatch(event).await.is_err());
        assert!(runtime.take_restore().await.is_none());
        assert_eq!(std::fs::read(&asset)?, b"live");
    }
    let (event, msg) = fixture::packet(23, ",recovery", Some(19));
    account.0.lock().unwrap().extend([
        fixture::read(msg),
        fixture::read(source_message),
        json!({"edit":23}),
    ]);
    let delivery = runtime
        .deliveries
        .pin(Arc::new(event), generation.clone())?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&runtime),
        account: account.clone(),
    };
    let (native, worker) = tokio::join!(
        runtime.run_backup(delivery.id, "recovery", None),
        endpoint.invoke(request(delivery.id))
    );
    native?;
    assert_eq!(worker?["handled"], true);
    assert!(account.0.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&asset)?, b"live");
    let staged = runtime
        .take_restore()
        .await
        .context("expected a verified restore")?;
    assert!(runtime.take_restore().await.is_none());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), runtime.restarting())
            .await
            .is_err()
    );
    drop(delivery);
    tokio::time::timeout(std::time::Duration::from_secs(1), runtime.restarting()).await?;
    drop(generation);
    runtime.stop_web();
    runtime.close_plugins().await?;
    drop(runtime);
    assert!(Instance::acquire(temp.path()).is_err());
    staged.archive.restore()?;
    assert_eq!(std::fs::read(&asset)?, b"approved");
    Ok(())
}

#[tokio::test]
async fn localized_backup_rejection_keeps_the_owner_and_argument_checks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let runtime = Runtime::open(Instance::open(dir.path())?, None, account.clone())?;
    let services = runtime.builtins.services();
    services.set_config("application_language", &json!("ja"))?;
    let (event, original) = fixture::packet(25, ",backup path", None);
    account.0.lock().unwrap().extend([
        fixture::read(original),
        json!({"edit":25, "text": services.language()?.text("backup_no_args", "")}),
    ]);
    let result = runtime
        .archive_command(&event, Origin::from_event(&event)?, "backup", "path")
        .await;
    assert!(result.is_err());
    assert!(account.0.lock().unwrap().is_empty());
    assert!(runtime.backup.lock().await.latest.is_none());
    Ok(())
}

#[tokio::test]
async fn recovery_verification_progress_precedes_only_the_safe_failure_receipt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let runtime = Runtime::open(Instance::open(dir.path())?, None, account.clone())?;
    let (event, _) = fixture::packet(30, ",recovery", Some(19));
    let owner = Owner {
        transport: account.as_ref(),
        id: 42,
    };
    let language = runtime.builtins.services().language()?;
    account.0.lock().unwrap().extend([
        json!({"edit":30,"text":language.text("recovery_verify_progress", "Verifying the local backup…")}),
        json!({"edit":30,"text":language.text("recovery_offline", OFFLINE)}),
    ]);
    let rejected = verify_recovery(&runtime, &event, &owner, &language, async {
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        anyhow::bail!("synthetic internal archive path")
    })
    .await;
    assert!(rejected.is_err());
    assert!(account.0.lock().unwrap().is_empty());
    assert!(runtime.take_restore().await.is_none());
    Ok(())
}
