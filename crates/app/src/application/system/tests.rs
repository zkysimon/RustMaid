use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance, journal::Journal};
use std::{collections::HashMap, fs, sync::Mutex as StdMutex};

#[derive(Default)]
struct Account {
    edits: StdMutex<HashMap<(i64, i64), String>>,
    calls: StdMutex<Vec<Action>>,
    lose_next: std::sync::atomic::AtomicBool,
    delay_next_raw: std::sync::atomic::AtomicBool,
    uploads: StdMutex<Vec<Value>>,
}

#[async_trait]
impl Transport for Account {
    fn verify_command_owner(&self, owner: i64) -> Result<()> {
        ensure!(owner == 42, "switched account");
        Ok(())
    }

    async fn invoke(&self, action: Action) -> Result<Value> {
        self.calls.lock().unwrap().push(action.clone());
        anyhow::bail!("unbound system action {}", action.op)
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        ensure!(owner == 42, "switched account");
        self.calls.lock().unwrap().push(action.clone());
        if action.op == "raw" {
            if self
                .delay_next_raw
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                tokio::time::sleep(Duration::from_millis(1300)).await;
            }
            let step = self
                .uploads
                .lock()
                .unwrap()
                .pop()
                .context("unexpected raw operation")?;
            if let Some(expected) = step.get("expect") {
                assert_eq!(action.extra, expected["extra"]);
                if let Some(chat) = expected["chat_id"].as_i64() {
                    assert_eq!(action.chat_id, chat);
                }
                ensure!(
                    step["lost_ack"] != true,
                    "synthetic acknowledgement lost after edit"
                );
                return Ok(step["value"].clone());
            }
            return Ok(step);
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

fn restart_read(chat: i64, id: i32, body: &str, quote: Option<(i32, i32)>) -> Value {
    use grammers_tl_types::types as t;
    let (_, mut message) = telegram_fixture::packet(id, body, None);
    if chat < 0 {
        message.peer_id = t::PeerChat { chat_id: -chat }.into();
        message.from_id = Some(t::PeerUser { user_id: 42 }.into());
    }
    message.entities = quote.map(|(offset, length)| {
        vec![t::MessageEntityBlockquote {
            collapsed: false,
            offset,
            length,
        }
        .into()]
    });
    let mut step = telegram_fixture::read(message);
    step["expect"]["chat_id"] = chat.into();
    step
}

fn restart_write(chat: i64, id: i32, body: &str, label: &str) -> Value {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use grammers_tl_types::{enums as e, functions as f, types as t, Serializable};
    let edit = f::messages::EditMessage {
        no_webpage: true,
        invert_media: false,
        peer: if chat < 0 {
            t::InputPeerChat { chat_id: -chat }.into()
        } else {
            e::InputPeer::PeerSelf
        },
        id,
        message: Some(format!("{body}\n\n{label}")),
        media: None,
        reply_markup: None,
        entities: Some(vec![t::MessageEntityBlockquote {
            collapsed: false,
            offset: body.encode_utf16().count() as i32 + 2,
            length: label.encode_utf16().count() as i32,
        }
        .into()]),
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    };
    json!({"expect":{"chat_id":chat,"extra":{"tl":STANDARD.encode(edit.to_bytes())}},
           "value":{"tl":STANDARD.encode(e::Updates::TooLong.to_bytes())}})
}

#[tokio::test]
async fn authorized_restart_waits_for_dispatch_and_keeps_unconfirmed_edits_across_reopen(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.yml"), "application_language: en\n")?;
    let account = Arc::new(Account::default());
    let message = event(",restart", -7, 10);
    {
        let app = open(dir.path(), account.clone())?;
        app.start_plugins().await?;
        let generation = app.generation().await?;
        let endpoint = WorkerEndpoint {
            effects: Arc::new(tokio::sync::RwLock::new(true)),
            worker_updates: generation.worker_updates.clone(),
            runtime: Arc::downgrade(&app),
            account: account.clone(),
        };
        for bad in [
            event(",help", -7, 10),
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
            effects: Arc::new(tokio::sync::RwLock::new(true)),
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
        let mut write = restart_write(-7, 10, "RustMaid restarts.", "RustMaid has been restarted.");
        write["lost_ack"] = true.into();
        account
            .uploads
            .lock()
            .unwrap()
            .extend([write, restart_read(-7, 10, "RustMaid restarts.", None)]);
        assert!(app.complete_restart(42, &rows[0]).await.is_err());
        assert_eq!(app.pending_restarts(42).await?.len(), 2);
    }
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let notice = "RustMaid restarts.";
    let label = "RustMaid has been restarted.";
    account.uploads.lock().unwrap().extend([
        restart_write(42, 11, notice, label),
        // A pending row may have survived even if the initial notice did not.
        restart_read(42, 11, ",restart", None),
        // Telegram applied the first edit before its acknowledgement was lost.
        restart_read(
            -7,
            10,
            &format!("{notice}\n\n{label}"),
            Some((notice.len() as i32 + 2, label.len() as i32)),
        ),
    ]);
    tokio::time::timeout(
        Duration::from_secs(2),
        app.complete_restarts(42, app.pending_restarts(42).await?),
    )
    .await??;
    assert!(app.pending_restarts(42).await?.is_empty());
    assert!(account.uploads.lock().unwrap().is_empty());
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
async fn existing_native_receipt_uses_the_fetched_caption_limit() -> Result<()> {
    use grammers_tl_types::{types as t, Deserializable};
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let db = app.builtins.services();
    let notice = "😀".repeat(512);
    let target = Target::new(Some(42), 42, 21)?;
    db.remember_restart(&target, Some(&notice), "好😀")?;
    db.accept_restart(&target)?;
    let (_, mut message) = telegram_fixture::packet(21, &notice, None);
    message.media = Some(t::MessageMediaPhoto::from_bytes(&[0; 4])?.into());
    account.uploads.lock().unwrap().extend([
        restart_write(42, 21, &"😀".repeat(509), "好😀"),
        telegram_fixture::read(message),
    ]);
    let rows = app.pending_restarts(42).await?;
    assert_eq!(rows.len(), 1);
    app.complete_restart(42, &rows[0]).await?;
    assert!(account.uploads.lock().unwrap().is_empty());
    assert!(app.pending_restarts(42).await?.is_empty());
    Ok(())
}

#[allow(dead_code)]
#[path = "../../../tests/support/backup.rs"]
mod telegram_fixture;

fn execution_request(packet: u64, name: &str) -> Action {
    let mut action = command(packet, name);
    action.chat_id = 0;
    action.message_id = None;
    action
}

fn with_telegram_message(event: &Event, message: grammers_tl_types::types::Message) -> Event {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use grammers_tl_types::{enums::Update, types::UpdateNewMessage, Serializable};
    let update = Update::from(UpdateNewMessage {
        message: message.into(),
        pts: 1,
        pts_count: 1,
    });
    let mut event = event.clone();
    event.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    event
}

#[tokio::test]
async fn saved_commands_execute_from_the_original_route_once_even_after_a_lost_ack() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let generation = app.generation().await?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&app),
        account: account.clone(),
    };
    for (id, text, expected) in [
        (
            10,
            ",sh version",
            format!("RustMaid {}", pagermaid_model::VERSION),
        ),
        (11, ",sh echo hello | sort", "hello".into()),
        (12, ",sh echo error >&2", "error".into()),
    ] {
        let (event, mut message) = telegram_fixture::packet(id, text, None);
        message.out = false;
        message.saved_peer_id = Some(grammers_tl_types::types::PeerUser { user_id: 42 }.into());
        app.dispatch(with_telegram_message(&event, message)).await?;
        assert_eq!(
            account.edits.lock().unwrap()[&(42, i64::from(id))],
            expected
        );
    }
    app.builtins.services().set_alias("sh", "run")?;
    let (event, _) = telegram_fixture::packet(13, ",run echo 3.5", None);
    let delivery = app.deliveries.pin(Arc::new(event), generation.clone())?;
    let (worker, native) = tokio::join!(
        endpoint.invoke(execution_request(delivery.id, "sh")),
        app.run_system(delivery.id, "sh", None)
    );
    worker?;
    native?;
    assert_eq!(account.edits.lock().unwrap()[&(42, 13)], "3.5");

    let (event, _) = telegram_fixture::packet(14, ",run echo ran>>counter && echo once", None);
    let lost = app.deliveries.pin(Arc::new(event), generation)?;
    account
        .lose_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        assert!(endpoint
            .invoke(execution_request(lost.id, "sh"))
            .await
            .is_err());
    }
    assert_eq!(account.edits.lock().unwrap()[&(42, 14)], "once");
    assert_eq!(
        fs::read_to_string(dir.path().join("counter"))?
            .lines()
            .count(),
        1
    );
    let calls = account.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    for edit in calls.iter() {
        assert_eq!((edit.op.as_str(), edit.chat_id), ("edit", 42));
        let spans = edit.extra["entities"]
            .as_array()
            .expect("literal command output");
        assert_eq!(
            spans.as_slice(),
            &[json!({
                "type": "code", "offset": 0, "length": edit.text.encode_utf16().count()
            })]
        );
        assert!(edit.extra.get("tl").is_none() && edit.extra.get("params").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn saved_shell_urls_run_with_or_without_a_telegram_preview() -> Result<()> {
    use grammers_tl_types::types as t;

    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let url = "https://example.org/path";
    let text = format!("-sh echo {url}");
    for (id, page) in [
        (20, None),
        (21, Some(t::WebPageEmpty { id: 123, url: None }.into())),
        (
            22,
            Some(
                t::WebPagePending {
                    id: 124,
                    url: Some(url.into()),
                    date: 1,
                }
                .into(),
            ),
        ),
    ] {
        let (event, mut message) = telegram_fixture::packet(id, &text, None);
        message.out = false;
        message.entities = Some(vec![t::MessageEntityUrl {
            offset: 9,
            length: url.len() as i32,
        }
        .into()]);
        message.media = page.map(|webpage| {
            t::MessageMediaWebPage {
                force_large_media: false,
                force_small_media: false,
                manual: false,
                safe: false,
                webpage,
            }
            .into()
        });
        let event = with_telegram_message(&event, message);
        // Other operations still require an attachment-free Saved Messages command.
        assert_eq!(
            pagermaid_user_commands::original_saved_text(&event, 42),
            id == 20
        );
        app.dispatch(event).await?;
        assert_eq!(account.edits.lock().unwrap()[&(42, i64::from(id))], url);
    }
    let calls = account.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|edit| edit.extra["no_webpage"] == true));
    Ok(())
}

#[tokio::test]
async fn refused_commands_issue_no_outbound_actions() -> Result<()> {
    use grammers_tl_types::{types as t, Deserializable};

    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let generation = app.generation().await?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&app),
        account: account.clone(),
    };
    let (source, original) = telegram_fixture::packet(17, ",sh version", None);
    let mut rejected = vec![
        Event {
            outgoing: false,
            sender_id: 77,
            ..source.clone()
        },
        Event {
            sender_id: 77,
            ..source.clone()
        },
        Event {
            chat_id: 77,
            ..source.clone()
        },
        Event {
            chat_id: -7,
            ..source.clone()
        },
        Event {
            kind: "edited".into(),
            ..source.clone()
        },
        Event {
            topic_id: Some(7),
            ..source.clone()
        },
        Event {
            text: ",sh echo forged".into(),
            ..source.clone()
        },
        Event {
            id: 99,
            ..source.clone()
        },
        Event {
            raw: None,
            ..source.clone()
        },
        Event {
            raw: Some(json!({"self_id":42})),
            ..source.clone()
        },
    ];
    for (key, field) in [
        ("self_id", json!(77)),
        ("post", json!(true)),
        ("forwarded", json!(true)),
        ("via_bot_id", json!(55)),
        ("tl", json!("invalid")),
    ] {
        let mut denied = source.clone();
        denied.raw.as_mut().unwrap()[key] = field;
        rejected.push(denied);
    }
    // Forging the normalized flags cannot conceal the actual origin in the Telegram update.
    let mut forwarded = original.clone();
    forwarded.fwd_from = Some(t::MessageFwdHeader::from_bytes(&[0; 8])?.into());
    let mut delegated = original.clone();
    delegated.via_business_bot_id = Some(77);
    let mut subdialog = original.clone();
    subdialog.saved_peer_id = Some(t::PeerUser { user_id: 77 }.into());
    let mut foreign = original.clone();
    foreign.from_id = Some(t::PeerUser { user_id: 77 }.into());
    let mut edited = original.clone();
    edited.edit_date = Some(1);
    let mut caption = original.clone();
    caption.media = Some(t::MessageMediaPhoto::from_bytes(&[0; 4])?.into());
    for mut msg in [forwarded, delegated, subdialog, foreign, edited, caption] {
        rejected.push(with_telegram_message(&source, msg.clone()));
        msg.out = false;
        rejected.push(with_telegram_message(&source, msg));
    }
    // Even a consistent pinned identity cannot edit through another account's current lease.
    let mut switched = original;
    switched.peer_id = t::PeerUser { user_id: 99 }.into();
    let mut event = with_telegram_message(&source, switched);
    event.chat_id = 99;
    event.sender_id = 99;
    event.raw.as_mut().unwrap()["self_id"] = 99.into();
    rejected.push(event);
    for denied in rejected {
        let delivery = app.deliveries.pin(Arc::new(denied), generation.clone())?;
        assert!(endpoint
            .invoke(execution_request(delivery.id, "sh"))
            .await
            .is_err());
    }

    for (text, method) in [
        ("unrelated callback", "sh"),
        (",sh version", "eval"),
        (",eval print(1)", "sh"),
    ] {
        let (event, _) = telegram_fixture::packet(18, text, None);
        let delivery = app.deliveries.pin(Arc::new(event), generation.clone())?;
        assert!(endpoint
            .invoke(execution_request(delivery.id, method))
            .await
            .is_err());
    }
    let delivery = app.deliveries.pin(Arc::new(source), generation.clone())?;
    let mut args = execution_request(delivery.id, "sh");
    args.extra["params"]["arguments"] = "echo forged".into();
    let mut destination = execution_request(delivery.id, "sh");
    destination.extra["params"]["chat_id"] = 77.into();
    let mut envelope = execution_request(delivery.id, "sh");
    envelope.extra["owner"] = 42.into();
    let mut body = execution_request(delivery.id, "sh");
    body.text = "echo forged".into();
    for action in [
        args,
        destination,
        envelope,
        body,
        command(delivery.id, "sh"),
    ] {
        assert!(endpoint.invoke(action).await.is_err());
    }
    let foreign = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: Arc::new(Mutex::new(())),
        runtime: Arc::downgrade(&app),
        account: account.clone(),
    };
    assert!(foreign
        .invoke(execution_request(delivery.id, "sh"))
        .await
        .is_err());
    app.builtins
        .services()
        .set_config("disabled_cmd", &json!(["sh"]))?;
    assert!(endpoint
        .invoke(execution_request(delivery.id, "sh"))
        .await
        .is_err());
    let expired = delivery.id;
    drop(delivery);
    assert!(endpoint
        .invoke(execution_request(expired, "sh"))
        .await
        .is_err());
    assert!(account.calls.lock().unwrap().is_empty());
    assert!(account.edits.lock().unwrap().is_empty());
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
    account.uploads.lock().unwrap().extend([
        restart_write(-7, 19, "existing", "PagerMaid has been restarted."),
        json!({"tl":OWN}),
    ]);
    tokio::time::timeout(
        Duration::from_secs(2),
        app.complete_restarts(42, app.pending_restarts(42).await?),
    )
    .await??;
    assert!(account.uploads.lock().unwrap().is_empty());
    assert!(app.pending_restarts(42).await?.is_empty());
    assert!(app
        .builtins
        .services()
        .legacy_get_raw("exit_msg")?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn explicit_log_messages_use_the_triggering_account_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.yml"), "log: true\nlog_chatid: -8\n")?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let mut previous = event(",uslog note", -7, 1);
    previous.sender_id = 99;
    previous.raw = Some(json!({"self_id":99}));
    assert!(app.dispatch(previous).await.is_err());
    assert!(account.calls.lock().unwrap().is_empty());
    account
        .uploads
        .lock()
        .unwrap()
        .push(json!({"tl":"fq8X4w=="}));
    app.dispatch(event(",uslog note", -7, 2)).await?;
    let calls = account.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|a| a.op.as_str()).collect::<Vec<_>>(),
        ["raw", "edit"]
    );
    Ok(())
}

#[tokio::test]
async fn send_log_rejects_configured_external_chats_before_reading_and_sends_only_to_self(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("config.yml"),
        "application_language: en\nlog: true\nlog_chatid: -7\n",
    )?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    let db = app.builtins.services();
    db.set_sudo_member(77, true)?;
    db.set_sudo_enabled(true)?;
    for (permission, text) in [
        ("system.send_log", "/send_log"),
        ("modules.log", "/log note"),
        ("modules.uslog", "/uslog note"),
    ] {
        db.set_permission("77", permission, true)?;
        let mut incoming = event(text, 42, 8);
        incoming.sender_id = 77;
        incoming.outgoing = false;
        app.dispatch(incoming).await?;
    }
    assert!(account.calls.lock().unwrap().is_empty());
    let log = dir.path().join("data/pagermaid.log.txt");
    // A read here would fail. Denial must come from the destination check first.
    fs::create_dir(&log)?;
    let denied = app.dispatch(event(",send_log", -7, 6)).await.unwrap_err();
    assert!(format!("{denied:#}").contains("Saved Messages"));
    for ev in [
        event(",send_log", -8, 1),
        event(",send_log data/private", 42, 2),
        Event {
            sender_id: 90,
            ..event(",send_log", 42, 3)
        },
    ] {
        assert!(app.dispatch(ev).await.is_err());
    }
    db.set_config("log_chatid", &json!("@former_log_chat"))?;
    assert!(app.dispatch(event(",send_log", 77, 7)).await.is_err());
    assert!(account.calls.lock().unwrap().is_empty());
    fs::remove_dir(&log)?;
    app.dispatch(event(",send_log", 42, 4)).await?;
    assert_eq!(
        account.edits.lock().unwrap()[&(42, 4)],
        "No log entries found."
    );
    let input = "[1] Account authorized; plugin dispatcher ready\n[2] failed: token=synthetic\n[3] opaque private text\n[4] Restart confirmation is pending: secret\n[id] Restart confirmation is pending\n[5] Restarting account, plugins and Web interface\n";
    fs::write(log, input)?;
    // Synthetic layer-233 responses for SaveFilePart, SendMedia and DeleteMessages.
    *account.uploads.lock().unwrap() = vec![
        json!({"tl":"hZHRhAAAAAAAAAAA"}),
        json!({"tl":"fq8X4w=="}),
        json!({"tl":"tXVymQ=="}),
    ];
    app.dispatch(event(",send_log", 42, 5)).await?;
    assert!(account.uploads.lock().unwrap().is_empty());
    let calls = account.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .skip(1)
            .map(|a| (a.op.as_str(), a.chat_id))
            .collect::<Vec<_>>(),
        [("raw", 42); 3]
    );
    Ok(())
}

#[tokio::test]
async fn slow_filtered_log_export_edits_once_then_preserves_the_document_receipt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.yml"), "application_language: en\n")?;
    let account = Arc::new(Account::default());
    let app = open(dir.path(), account.clone())?;
    app.start_plugins().await?;
    fs::write(
        dir.path().join("data/pagermaid.log.txt"),
        "[1] Restart confirmation is pending\n[2] token=synthetic-private\n",
    )?;
    *account.uploads.lock().unwrap() = vec![
        json!({"tl":"hZHRhAAAAAAAAAAA"}),
        json!({"tl":"fq8X4w=="}),
        json!({"tl":"tXVymQ=="}),
    ];
    account
        .delay_next_raw
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let generation = app.generation().await?;
    let delivery = app
        .deliveries
        .pin(Arc::new(event(",send_log", 42, 10)), generation.clone())?;
    let endpoint = WorkerEndpoint {
        effects: Arc::new(tokio::sync::RwLock::new(true)),
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&app),
        account: account.clone(),
    };
    let (native, sdk) = tokio::join!(
        app.run_system(delivery.id, "send_log", None),
        endpoint.invoke(command(delivery.id, "send_log")),
    );
    native?;
    assert_eq!(sdk?["handled"], true);
    assert!(account.uploads.lock().unwrap().is_empty());
    let calls = account.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|a| a.op.as_str()).collect::<Vec<_>>(),
        ["raw", "edit", "raw", "raw"]
    );
    assert_eq!(calls[1].chat_id, 42);
    assert_eq!(calls[1].message_id, Some(10));
    assert_eq!(calls[1].text, "Preparing the filtered log file…");
    assert!(!calls[1].text.contains("synthetic-private"));
    drop(calls);
    account.calls.lock().unwrap().clear();
    account
        .delay_next_raw
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // A missing upload receipt fails preparation before any visible file.
    assert!(app.dispatch(event(",send_log", 42, 11)).await.is_err());
    let calls = account.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|a| a.op.as_str()).collect::<Vec<_>>(),
        ["raw", "edit", "edit"]
    );
    assert_eq!(calls[2].text, "Could not prepare the filtered log file.");
    assert_eq!(calls[2].message_id, Some(11));

    Ok(())
}

#[tokio::test]
#[ignore = "requires rebuilt legacy host and pinned SDKs"]
async fn owner_eval_works_without_plugins_and_with_the_resident_sdk() -> Result<()> {
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("select worker")?;
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::default());
    let app = Runtime::open(
        Instance::open(dir.path())?,
        Some(std::path::Path::new(&host)),
        account.clone(),
    )?;
    app.start_plugins().await?;
    for (id, code, expected) in [
        (51, "sum(i*i for i in range(5))", "30"),
        (
            52,
            "import asyncio\nawait asyncio.sleep(0)\nprint(message.id, chat.id, client is bot)",
            "52 42 True",
        ),
        (53, "1 / 0", "ZeroDivisionError: division by zero"),
    ] {
        if id == 52 {
            fs::write(dir.path().join("plugins/sample.py"), "pass\n")?;
            app.reload().await?;
        }
        let (mut ev, _) = telegram_fixture::packet(id, &format!(",eval\n{code}"), None);
        ev.raw.as_mut().unwrap()["users"] =
            json!(["g8y4sQMEAAAAAAAAKgAAAAAAAAAfAgAAAAAAAAVPd25lcgAA"]);
        app.dispatch(ev).await?;
        let text = account.edits.lock().unwrap()[&(42, i64::from(id))].clone();
        assert!(text.ends_with(expected), "{text}");
    }
    app.close_plugins().await
}

#[tokio::test]
async fn shell_reports_silent_exit_and_preserves_multiline_output() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for code in [0, 7] {
        let output = shell(dir.path(), &format!("exit {code}")).await?;
        assert!(output.ends_with(&code.to_string()), "{output}");
    }
    let text = shell(dir.path(), "echo first&& echo second").await?;
    assert_eq!(text.lines().collect::<Vec<_>>(), ["first", "second"]);
    Ok(())
}
