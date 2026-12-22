use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums as e, functions as f, types as t, Serializable};
use pagermaid_model::Action;
use serde_json::json;
use std::{collections::VecDeque, sync::Mutex as StdMutex};

#[allow(dead_code)]
#[path = "../../../tests/support/backup.rs"]
mod fixture;

#[derive(Default)]
struct Telegram {
    reads: StdMutex<VecDeque<(String, Value)>>,
    answers: StdMutex<Vec<Action>>,
    revoke_on_read: StdMutex<Option<pagermaid_services::Services>>,
}

impl Telegram {
    fn expect_read(&self, current: t::Message, selected: t::Message) {
        let request = f::messages::GetMessages {
            id: [current.id, selected.id]
                .map(|id| t::InputMessageId { id }.into())
                .into(),
        };
        let page = e::messages::Messages::from(t::messages::Messages {
            messages: vec![selected.into(), current.into()],
            topics: vec![],
            chats: vec![],
            users: vec![],
        });
        self.reads.lock().unwrap().push_back((
            STANDARD.encode(request.to_bytes()),
            json!({"tl":STANDARD.encode(page.to_bytes())}),
        ));
    }
}

#[async_trait]
impl Transport for Telegram {
    async fn invoke(&self, action: Action) -> Result<Value> {
        assert!(matches!(action.op.as_str(), "edit" | "reply"));
        self.answers.lock().unwrap().push(action);
        Ok(Value::Null)
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        assert_eq!(owner, 42);
        if action.op != "raw" {
            return self.invoke(action).await;
        }
        assert_eq!(action.chat_id, -7);
        let (query, reply) = self
            .reads
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected lookup");
        assert_eq!(action.extra["tl"], query);
        if let Some(db) = self.revoke_on_read.lock().unwrap().take() {
            db.set_permission("77", "-system.add", true)?;
        }
        Ok(reply)
    }
}

fn group(id: i32, sender: i64, text: &str, reply: Option<i32>) -> (Event, t::Message) {
    let (mut packet, mut message) = fixture::packet(id, text, reply);
    message.peer_id = t::PeerChat { chat_id: 7 }.into();
    message.from_id = Some(t::PeerUser { user_id: sender }.into());
    message.out = sender == 42;
    packet.chat_id = -7;
    packet.sender_id = sender;
    packet.outgoing = message.out;
    let tl = e::Update::from(t::UpdateNewMessage {
        message: message.clone().into(),
        pts: 1,
        pts_count: 1,
    });
    let raw = packet.raw.as_mut().unwrap();
    raw["tl"] = STANDARD.encode(tl.to_bytes()).into();
    raw["reply_to_message_id"] = json!(reply);
    (packet, message)
}

fn request(id: u64, handler: &str, args: &str) -> Action {
    Action {
        op: "pagermaid.command".into(),
        chat_id: 0,
        message_id: None,
        text: String::new(),
        extra: json!({"packet_id":id,"method":handler,"params":{"arguments":args}}),
    }
}

#[tokio::test]
async fn native_and_sdk_use_only_the_authorized_packets_reply() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Telegram::default());
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    let db = app.builtins.services();
    let (direct, current) = group(21, 42, ",sudo add", Some(19));
    tg.expect_read(current, group(19, 77, "message", None).1);
    app.dispatch(direct).await?;
    assert_eq!(db.sudo_members()?, [77]);

    db.set_sudo_enabled(true)?;
    db.set_alias("sudo", "manage")?;
    let generation = app.generation().await?;
    let endpoint = WorkerEndpoint {
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&app),
        account: tg.clone(),
    };
    let (event, current) = group(22, 77, "/manage add", Some(20));
    db.set_permission("77", "-system.add", true)?;
    app.dispatch(event.clone()).await?;
    let pin = app.deliveries.pin(Arc::new(event), generation.clone())?;
    assert!(endpoint
        .invoke(request(pin.id, "sudo.add", ""))
        .await
        .is_err());
    db.set_permission("77", "-system.add", false)?;
    db.set_permission("77", "system.add", true)?;
    for (handler, args) in [("sudo.remove", ""), ("sudo.add", "999")] {
        assert!(endpoint
            .invoke(request(pin.id, handler, args))
            .await
            .is_err());
    }
    let mut spoof = request(pin.id, "sudo.add", "");
    spoof.extra["params"]["reply_sender_id"] = 999.into();
    assert!(endpoint.invoke(spoof).await.is_err());
    let foreign = WorkerEndpoint {
        worker_updates: Arc::new(Mutex::new(())),
        runtime: Arc::downgrade(&app),
        account: tg.clone(),
    };
    assert!(foreign
        .invoke(request(pin.id, "sudo.add", ""))
        .await
        .is_err());

    tg.expect_read(current, group(20, 88, "message", None).1);
    let (sdk, native) = tokio::join!(
        endpoint.invoke(request(pin.id, "sudo.add", "")),
        app.run_sudo(pin.id, "sudo.add", "", None)
    );
    assert_eq!(sdk?["handled"], true);
    assert!(native?.handled);
    assert_eq!(db.sudo_members()?, [77, 88]);
    let id = pin.id;
    drop(pin);
    assert!(endpoint.invoke(request(id, "sudo.add", "")).await.is_err());
    let answers = tg.answers.lock().unwrap().clone();
    assert_eq!(answers.len(), 2);
    assert_eq!(
        (
            answers[1].op.as_str(),
            answers[1].chat_id,
            answers[1].message_id
        ),
        ("reply", -7, Some(22))
    );

    app.dispatch(group(23, 42, ",manage remove 88", Some(20)).0)
        .await?;
    assert_eq!(db.sudo_members()?, [77]);
    let status = group(25, 77, "/status", None).0;
    assert!(!db.authorized(&status, "modules.status")?);
    let (cmd, current) = group(24, 42, ",manage uaddp modules.status", Some(19));
    tg.expect_read(current, group(19, 77, "message", None).1);
    app.dispatch(cmd).await?;
    assert!(db.authorized(&status, "modules.status")?);
    let (cmd, current) = group(26, 77, "/manage add", Some(20));
    tg.expect_read(current, group(20, 88, "message", None).1);
    *tg.revoke_on_read.lock().unwrap() = Some(db.clone());
    app.dispatch(cmd).await?;
    assert_eq!(db.sudo_members()?, [77]);
    let (mut unverifiable, _) = group(27, 42, ",manage add", Some(20));
    unverifiable.raw = Some(json!({"reply_to_message_id":20,"reply_sender_id":999}));
    app.dispatch(unverifiable).await?;
    assert_eq!(db.sudo_members()?, [77]);
    assert_eq!(
        tg.answers.lock().unwrap().last().unwrap().text,
        SudoReplyRequired.to_string()
    );
    let (cmd, mut changed) = group(28, 42, ",manage add", Some(20));
    changed.message = ",manage remove".into();
    tg.expect_read(changed, group(20, 88, "message", None).1);
    app.dispatch(cmd).await?;
    assert_eq!(db.sudo_members()?, [77]);
    assert_eq!(
        tg.answers.lock().unwrap().last().unwrap().text,
        SudoReplyRequired.to_string()
    );
    for text in [",manage list", ",manage uaddp"] {
        app.dispatch(group(29, 42, text, Some(20)).0).await?;
    }
    assert!(tg.reads.lock().unwrap().is_empty());
    app.close_plugins().await?;
    Ok(())
}

#[tokio::test]
async fn bare_apt_alias_is_preserved_in_native_and_sdk_examples() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Telegram::default());
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    app.builtins.services().set_alias("apt", "pkg")?;
    let generation = app.generation().await?;
    let endpoint = WorkerEndpoint {
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&app),
        account: tg.clone(),
    };
    for (index, args) in ["", "help"].iter().enumerate() {
        let text = format!("-PKG {args}");
        let event = group(30 + index as i32, 42, text.trim_end(), None).0;
        app.dispatch(event.clone()).await?;
        let pin = app.deliveries.pin(Arc::new(event), generation.clone())?;
        endpoint.invoke(request(pin.id, "apt", "")).await?;
    }
    app.close_plugins().await?;
    let answers = tg.answers.lock().unwrap();
    assert_eq!(answers.len(), 4);
    for action in answers.iter() {
        assert!(
            action.text.lines().any(|line| line.starts_with("-PKG ")),
            "{}",
            action.text
        );
    }
    Ok(())
}
