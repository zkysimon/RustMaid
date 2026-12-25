use super::*;
use crate::{application::framework::WorkerEndpoint, instance::Instance};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums as e, functions as f, types as t, Deserializable, Serializable};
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
    lookup_delay_ms: std::sync::atomic::AtomicU64,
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
        let delay = self
            .lookup_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        if delay != 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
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
        effects: Arc::new(tokio::sync::RwLock::new(true)),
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
        effects: Arc::new(tokio::sync::RwLock::new(true)),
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
        SudoReplyRequired.message(&db.language()?)
    );
    let (cmd, mut changed) = group(28, 42, ",manage add", Some(20));
    changed.message = ",manage remove".into();
    tg.expect_read(changed, group(20, 88, "message", None).1);
    app.dispatch(cmd).await?;
    assert_eq!(db.sudo_members()?, [77]);
    assert_eq!(
        tg.answers.lock().unwrap().last().unwrap().text,
        SudoReplyRequired.message(&db.language()?)
    );
    for text in [",manage list", ",manage uaddp"] {
        let mut packet = group(29, 42, text, Some(20)).0;
        packet.raw.as_mut().unwrap()["users"] =
            json!([STANDARD.encode(e::User::from(named_user(77, "Known")).to_bytes())]);
        app.dispatch(packet).await?;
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
        effects: Arc::new(tokio::sync::RwLock::new(true)),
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

fn named_user(id: i64, name: &str) -> t::User {
    let mut body = vec![0; 8];
    body.extend(id.to_le_bytes());
    let mut user = t::User::from_bytes(&body).unwrap();
    user.first_name = Some(name.into());
    user
}

#[tokio::test]
async fn sudo_list_labels_existing_members_without_mutation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Telegram::default());
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    let db = app.builtins.services();
    for id in [-7, 77, 88] {
        db.set_sudo_member(id, true)?;
    }
    db.set_role("77", "moderators", true)?;
    db.set_permission("77", "modules.status", true)?;
    db.set_alias("sudo", "manage")?;
    let mut event = group(50, 42, ",manage list", None).0;
    let chat = e::Chat::from(t::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        id: 7,
        title: "Example Group".into(),
        photo: e::ChatPhoto::Empty,
        participants_count: 3,
        date: 0,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    });
    let raw = event.raw.as_mut().unwrap();
    raw["users"] = json!([STANDARD.encode(e::User::from(named_user(77, "Alice 🐈")).to_bytes())]);
    raw["chats"] = json!([STANDARD.encode(chat.to_bytes())]);
    // The absent member cannot be resolved. A bounded single-peer read returning
    // an empty result must retain that ID rather than removing the permission.
    let query = f::messages::GetPeerDialogs {
        peers: vec![t::InputDialogPeer {
            peer: t::InputPeerUser {
                user_id: 88,
                access_hash: 0,
            }
            .into(),
        }
        .into()],
    };
    let response = e::messages::PeerDialogs::from(t::messages::PeerDialogs {
        dialogs: vec![],
        messages: vec![],
        users: vec![],
        chats: vec![],
        state: t::updates::State {
            pts: 0,
            qts: 0,
            date: 0,
            seq: 0,
            unread_count: 0,
        }
        .into(),
    });
    tg.reads.lock().unwrap().push_back((
        STANDARD.encode(query.to_bytes()),
        json!({"tl":STANDARD.encode(response.to_bytes())}),
    ));
    let before = db.sudo_members()?;
    app.dispatch(event).await?;
    assert_eq!(db.sudo_members()?, before);
    let answer = tg.answers.lock().unwrap().last().unwrap().clone();
    assert_eq!(tg.answers.lock().unwrap().len(), 1);
    assert_eq!(
        (answer.op.as_str(), answer.chat_id, answer.message_id),
        ("edit", -7, Some(50))
    );
    assert!(answer.text.contains("Example Group -7"), "{}", answer.text);
    assert!(
        answer.text.contains("Alice 🐈 77 - default moderators"),
        "{}",
        answer.text
    );
    assert!(answer.text.contains("• 88"), "{}", answer.text);
    assert!(answer.text.contains("modules.status"));
    assert!(tg.reads.lock().unwrap().is_empty());
    db.set_sudo_enabled(true)?;
    assert!(db.sudo_enabled()?);
    let denied = group(51, 77, "/manage list", None).0;
    assert!(!db.authorized(&denied, "system.list")?);
    let already = tg.answers.lock().unwrap().len();
    app.dispatch(denied).await?;
    assert_eq!(tg.answers.lock().unwrap().len(), already);
    assert_eq!(db.sudo_members()?, before);
    app.close_plugins().await?;
    Ok(())
}

#[tokio::test]
async fn slow_sudo_list_edits_progress_then_numeric_fallback() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tg = Arc::new(Telegram::default());
    let app = Runtime::open(Instance::open(root.path())?, None, tg.clone())?;
    app.start_plugins().await?;
    let db = app.builtins.services();
    db.set_sudo_member(88, true)?;
    let query = f::messages::GetPeerDialogs {
        peers: vec![t::InputDialogPeer {
            peer: t::InputPeerUser {
                user_id: 88,
                access_hash: 0,
            }
            .into(),
        }
        .into()],
    };
    tg.reads
        .lock()
        .unwrap()
        .push_back((STANDARD.encode(query.to_bytes()), Value::Null));
    tg.lookup_delay_ms
        .store(1150, std::sync::atomic::Ordering::Relaxed);
    let expected = db
        .language()?
        .text("account_progress_read", "Getting Telegram information…")
        .to_owned();
    app.dispatch(group(52, 42, ",sudo list", None).0).await?;
    {
        let answers = tg.answers.lock().unwrap();
        assert_eq!(answers.len(), 2, "{answers:?}");
        assert_eq!(answers[0].text, expected);
        assert!(
            answers[1].text.contains("• 88 - default"),
            "{}",
            answers[1].text
        );
        for action in answers.iter() {
            assert_eq!(
                (action.op.as_str(), action.chat_id, action.message_id),
                ("edit", -7, Some(52))
            );
        }
    }
    assert_eq!(db.sudo_members()?, [88]);
    assert!(tg.reads.lock().unwrap().is_empty());
    app.close_plugins().await?;
    Ok(())
}
