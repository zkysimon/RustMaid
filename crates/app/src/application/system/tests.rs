use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance, journal::Journal};
use std::{collections::HashMap, fs, sync::Mutex as StdMutex};

#[derive(Default)]
struct Account {
    edits: StdMutex<HashMap<(i64, i64), String>>,
    calls: StdMutex<Vec<Action>>,
    lose_next: std::sync::atomic::AtomicBool,
    uploads: StdMutex<Vec<Value>>,
}

#[async_trait]
impl Transport for Account {
    async fn invoke(&self, action: Action) -> Result<Value> {
        anyhow::bail!("unbound system action {}", action.op)
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        ensure!(owner == 42, "switched account");
        self.calls.lock().unwrap().push(action.clone());
        if action.op == "raw" {
            return self
                .uploads
                .lock()
                .unwrap()
                .pop()
                .context("unexpected raw operation");
        }
        assert_eq!(action.op, "edit");
        let previous = self.edits.lock().unwrap().insert(
            (action.chat_id, action.message_id.unwrap()),
            action.text.clone(),
        );
        if self
            .lose_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("synthetic acknowledgement lost after edit");
        }
        if previous == Some(action.text) {
            return Err(
                pagermaid_telegram::TransportError::Rpc(pagermaid_telegram::RpcError {
                    code: 400,
                    name: "MESSAGE_NOT_MODIFIED".into(),
                    value: None,
                    caused_by: None,
                })
                .into(),
            );
        }
        Ok(json!({"chat_id": action.chat_id, "message_id": action.message_id}))
    }
}

fn event(text: &str, chat: i64, id: i64) -> Event {
    serde_json::from_value(json!({"id":id,"chat_id":chat,"sender_id":42,"outgoing":true,"text":text,"raw":{"self_id":42}})).unwrap()
}

fn command(id: u64, method: &str) -> Action {
    Action {
        op: "pagermaid.command".into(),
        chat_id: 999,
        message_id: Some(999),
        text: String::new(),
        extra: json!({"packet_id":id,"method":method,"params":{"arguments":""}}),
    }
}

fn open(root: &std::path::Path, account: Arc<Account>) -> Result<Arc<Runtime>> {
    let instance = Instance::open(root)?;
    let journal = Journal::open(&instance.root)?;
    Runtime::open_with_journal(Arc::new(instance), None, account, Some(Arc::new(journal)))
}

#[tokio::test]
async fn authorized_restart_waits_for_dispatch_and_keeps_unconfirmed_edits_across_reopen(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.yml"), "application_language: en\n")?;
    let account = Arc::new(Account::default());
    let message = event(",pm:restart", -7, 10);
    {
        let app = open(dir.path(), account.clone())?;
        app.start_plugins().await?;
        let generation = app.generation().await?;
        let endpoint = WorkerEndpoint {
            worker_updates: generation.worker_updates.clone(),
            runtime: Arc::downgrade(&app),
            account: account.clone(),
        };
        for bad in [
            event(",pm:help", -7, 10),
            Event {
                outgoing: false,
                ..message.clone()
            },
            Event {
                sender_id: 90,
                ..message.clone()
            },
            Event {
                raw: Some(json!({"self_id":42,"forwarded":true})),
                ..message.clone()
            },
        ] {
            let pin = app.deliveries.pin(Arc::new(bad), generation.clone())?;
            assert!(endpoint.invoke(command(pin.id, "restart")).await.is_err());
            assert!(account.calls.lock().unwrap().is_empty());
        }
        let pin = app
            .deliveries
            .pin(Arc::new(message.clone()), generation.clone())?;
        let foreign = WorkerEndpoint {
            worker_updates: Arc::new(Mutex::new(())),
            runtime: Arc::downgrade(&app),
            account: account.clone(),
        };
        assert!(foreign.invoke(command(pin.id, "restart")).await.is_err());
        let mut forged = command(pin.id, "restart");
        forged.extra["params"]["chat_id"] = 777.into();
        assert!(endpoint.invoke(forged).await.is_err());
        let db = app.builtins.services();
        db.set_config("disabled_cmd", &json!(["restart"]))?;
        assert!(endpoint.invoke(command(pin.id, "restart")).await.is_err());
        db.set_config("disabled_cmd", &json!([]))?;
        let target = Target::new(Some(42), -7, 10)?;
        db.remember_restart(&target, None, "PagerMaid has been restarted.")?;
        endpoint.invoke(command(pin.id, "restart")).await?;
        assert!(db.sdk_restart_receipts(42, "complete")?.is_empty());
        app.run_system(pin.id, "restart", None).await?;
        assert_eq!(account.calls.lock().unwrap().len(), 1);
        assert_eq!(
            account.edits.lock().unwrap()[&(-7, 10)],
            "RustMaid restarts."
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(3), app.restarting())
                .await
                .is_err()
        );
        let expired = pin.id;
        drop(pin);
        tokio::time::timeout(Duration::from_secs(1), app.restarting()).await?;
        assert!(endpoint.invoke(command(expired, "restart")).await.is_err());
        app.dispatch(event(",restart", 42, 11)).await?;
        assert_eq!(app.pending_restarts(42).await?.len(), 2);
        assert!(app.pending_restarts(99).await?.is_empty());
    }
    {
        let app = open(dir.path(), account.clone())?;
        app.start_plugins().await?;
        let rows = app.pending_restarts(42).await?;
        let before = account.calls.lock().unwrap().len();
        app.dispatch(message.clone()).await?;
        assert_eq!(account.calls.lock().unwrap().len(), before);
        assert!(
            tokio::time::timeout(Duration::from_millis(3), app.restarting())
                .await
                .is_err()
        );
        account
            .lose_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(app.complete_restart(42, &rows[0]).await.is_err());
        assert_eq!(app.pending_restarts(42).await?.len(), 2);
    }
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    app.complete_restarts(42, app.pending_restarts(42).await?)
        .await?;
    assert!(app.pending_restarts(42).await?.is_empty());
    let final_text = "RustMaid restarts.\n\n> RustMaid has been restarted.";
    assert_eq!(account.edits.lock().unwrap()[&(-7, 10)], final_text);
    assert_eq!(account.edits.lock().unwrap()[&(42, 11)], final_text);
    let before = account.calls.lock().unwrap().len();
    app.dispatch(message).await?;
    assert_eq!(before, account.calls.lock().unwrap().len());
    assert!(
        tokio::time::timeout(Duration::from_millis(3), app.restarting())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn cold_start_without_a_worker_recovers_an_old_sqlitedict_receipt() -> Result<()> {
    const MARKER: &[u8] = b"(dp0\nVcid\np1\nI-7\nsVmid\np2\nI19\ns.";
    // Synthetic Pyrogram messages.Messages for peer -7, message 19: first
    // another user's message, then the owner's. No SDK or session is opened.
    const OTHER: &str = "6udzHRXEtRwBAAAA07kAdgABAAAAAAAAEwAAACIXUVlRAAAAAAAAAJoBxjYHAAAAAAAAAAAAAAAIZXhpc3RpbmcAAAAVxLUcAAAAABXEtRwAAAAAFcS1HAAAAAA=";
    const OWN: &str = "6udzHRXEtRwBAAAA07kAdgIBAAAAAAAAEwAAACIXUVkqAAAAAAAAAJoBxjYHAAAAAAAAAAAAAAAIZXhpc3RpbmcAAAAVxLUcAAAAABXEtRwAAAAAFcS1HAAAAAA=";
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.yml"), "application_language: en\n")?;
    let account = Arc::new(Account::default());
    {
        let app = open(dir.path(), account.clone())?;
        let db = app.builtins.services();
        db.legacy_put_raw("exit_msg", MARKER)?;
        // An unrelated native restart must leave the historical marker's translation intact.
        db.remember_restart(
            &Target::new(Some(99), -7, 20)?,
            Some("RustMaid restarts."),
            "RustMaid has been restarted.",
        )?;
        app.start_plugins().await?;
        let rows = app.pending_restarts(42).await?;
        assert_eq!(rows.len(), 1);
        account.uploads.lock().unwrap().push(json!({"tl":OTHER}));
        assert!(app.complete_restart(42, &rows[0]).await.is_err());
        assert!(account.edits.lock().unwrap().is_empty());
        assert_eq!(
            app.builtins
                .services()
                .legacy_get_raw("exit_msg")?
                .as_deref(),
            Some(MARKER)
        );
    }
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    account.uploads.lock().unwrap().push(json!({"tl":OWN}));
    tokio::time::timeout(
        Duration::from_secs(2),
        app.complete_restarts(42, app.pending_restarts(42).await?),
    )
    .await??;
    assert_eq!(
        account.edits.lock().unwrap()[&(-7, 19)],
        "existing\n\n> PagerMaid has been restarted."
    );
    assert!(app.pending_restarts(42).await?.is_empty());
    assert!(app
        .builtins
        .services()
        .legacy_get_raw("exit_msg")?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn send_log_uses_only_verified_destinations_and_fixed_public_records() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("config.yml"),
        "application_language: en\nlog: true\nlog_chatid: -7\n",
    )?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    for ev in [
        event(",send_log", -8, 1),
        event(",send_log data/private", -7, 2),
        Event {
            sender_id: 90,
            ..event(",send_log", -7, 3)
        },
    ] {
        assert!(app.dispatch(ev).await.is_err());
    }
    assert!(account.calls.lock().unwrap().is_empty());
    app.dispatch(event(",send_log", 42, 4)).await?;
    assert_eq!(
        account.edits.lock().unwrap()[&(42, 4)],
        "The log file does not exist."
    );
    let input = "[1] Account authorized; plugin dispatcher ready\n[2] failed: token=synthetic\n[3] opaque private text\n[4] Restart confirmation is pending: secret\n[id] Restart confirmation is pending\n[5] Restarting account, plugins and Web interface\n";
    fs::write(dir.path().join("data/pagermaid.log.txt"), input)?;
    // Synthetic layer-233 responses for SaveFilePart, SendMedia and DeleteMessages.
    *account.uploads.lock().unwrap() = vec![
        json!({"tl":"hZHRhAAAAAAAAAAA"}),
        json!({"tl":"fq8X4w=="}),
        json!({"tl":"tXVymQ=="}),
    ];
    app.dispatch(event(",pm:send_log", -7, 5)).await?;
    assert!(account.uploads.lock().unwrap().is_empty());
    let calls = account.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .skip(1)
            .map(|a| (a.op.as_str(), a.chat_id))
            .collect::<Vec<_>>(),
        [("raw", -7); 3]
    );
    Ok(())
}
