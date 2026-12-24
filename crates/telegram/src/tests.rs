use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_client::{
    sender::{RpcError, UpdatesConfiguration, UpdatesReceiver},
    session::{
        storages::MemorySession,
        types::{PeerId, PeerInfo},
        updates::UpdatesLike,
        Session,
    },
    tl::{self, enums, Deserializable},
    InvocationError, SenderPool,
};
use tokio::sync::mpsc;

use crate::{EventReceiver, TransportError, TL_LAYER};

// Generated offline by the pinned Pyrogram SDK and independently read and
// reserialized by Telethon. All IDs, access hashes and texts are synthetic.
const EDIT: &str = "900/G9O5AHaIgQAAAAAAACUAAAAiF1FZIQAAAAAAAAAeN6WiCQMAAAAAAAB1q7XdGgAAABAAAAAIAAAA0gQAAA5lZGl0ZWQgL3N0YXR1cwAVxLUcAQAAAMkLYb0AAAAABgAAAC4WAABHAAAAAQAAAA==";
const USER: &str = "g8y4sQMAAAAAAAAAIQAAAAAAAADbAwAAAAAAAAZUZXN0ZXIA";
const EXTRA_USER: &str = "eku803AAAAAAAAAA";
const CHAT: &str = "1ZPUFwABAAAJAwAAAAAAAHgDAAAAAAAAB0ZpeHR1cmU=";
pub(super) const PRIVATE: &str =
    "/QorH9O5AHYCAAAAAAAAADQAAAAiF1FZWAAAAAAAAADTBAAABWhlbGxvAABIAAAAAQAAAA==";
pub(super) const TOPIC_ROOT: &str =
    "2QS6YgoOgHoAAAAAWwAAAB43paIJAwAAAAAAAOgDAABWkpkNAAAAAAV0b3BpYwAAiBEAAEkAAAABAAAA";

pub(super) fn decode<T: Deserializable>(boxed: &str) -> T {
    T::from_bytes(&STANDARD.decode(boxed).unwrap()).unwrap()
}

// Feed the real grammers update gap/order machinery from a local channel. No
// sender runner is started, so no Telegram connection can be opened by this test.
async fn receiver(updates: Vec<enums::Update>) -> (EventReceiver, Arc<MemorySession>) {
    let session = Arc::new(MemorySession::default());
    let pool = SenderPool::new(session.clone(), 123);
    let (input, raw) = mpsc::channel(2);
    let source = UpdatesReceiver::create(
        pool.handle.thin.clone(),
        pool.handle.session.clone(),
        raw,
        UpdatesConfiguration { catch_up: false },
    )
    .await
    .unwrap();
    let peers = vec![decode(USER), decode(EXTRA_USER)];
    input
        .send(UpdatesLike::Updates(
            tl::types::Updates {
                updates,
                users: peers,
                chats: vec![decode(CHAT)],
                date: 5678,
                seq: 1,
            }
            .into(),
        ))
        .await
        .unwrap();
    (
        EventReceiver::new(source, pool.handle.session, 99, Arc::default()),
        session,
    )
}

#[tokio::test]
async fn boxed_update_and_all_attached_entities_survive_dispatch() {
    let (mut events, session) = receiver(vec![decode(EDIT), decode(PRIVATE)]).await;
    let event = events.next().await.unwrap();
    assert_eq!(TL_LAYER, 233);
    assert_eq!(
        (
            event.kind.as_str(),
            event.id,
            event.chat_id,
            event.sender_id
        ),
        ("edited", 37, -1_000_000_000_777, 33)
    );
    assert_eq!(event.text, "edited /status");
    assert_eq!(event.topic_id, Some(8));
    assert!(!event.outgoing);
    let raw = event.raw.unwrap();
    assert_eq!(raw["tl"], EDIT);
    assert_eq!(raw["users"], serde_json::json!([USER, EXTRA_USER]));
    assert_eq!(raw["chats"], serde_json::json!([CHAT]));
    assert_eq!(raw["edit_date"], 5678);
    assert_eq!(raw["reply_to_message_id"], 16);
    assert_eq!(raw["self_id"], 99);
    assert!(
        matches!(session.peer(PeerId::user(33).unwrap()).await.unwrap(),
        Some(PeerInfo::User {auth:Some(auth),..}) if auth.hash() == 987)
    );

    // A checkpoint must not skip the unread private message.
    events.sync_update_state().await.unwrap();
    assert_eq!(session.updates_state().await.unwrap().seq, 0);
    let private = events.next().await.unwrap();
    assert!(private.outgoing);
    assert_eq!(
        (private.kind.as_str(), private.sender_id, private.chat_id),
        ("message", 99, 88)
    );
    assert!(private.topic_id.is_none());
    events.sync_update_state().await.unwrap();
    assert_eq!(session.updates_state().await.unwrap().seq, 1);
}

#[tokio::test]
async fn forum_creation_and_unmodeled_updates_keep_their_wire_data() {
    let root: enums::Update = decode(TOPIC_ROOT);
    let other = tl::types::UpdateUserPhone {
        user_id: 33,
        phone: "00000".into(),
    }
    .into();
    let (mut events, _) = receiver(vec![root, other]).await;
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(events.next().await.unwrap());
    }
    let root = seen.iter().find(|event| event.id == 91).unwrap();
    assert_eq!(root.kind, "message");
    assert_eq!(root.topic_id, Some(91));
    assert_eq!(root.raw.as_ref().unwrap()["service"], true);
    let other = seen.iter().find(|event| event.kind == "raw").unwrap();
    let raw = other.raw.as_ref().unwrap();
    assert!(matches!(
        decode::<enums::Update>(raw["tl"].as_str().unwrap()),
        enums::Update::UserPhone(_)
    ));
}

#[tokio::test]
async fn reactions_and_nonlocal_replies_remain_distinguishable_for_routing() {
    let mut edit: enums::Update = decode(EDIT);
    let enums::Update::EditChannelMessage(u) = &mut edit else {
        panic!("expected edited channel fixture")
    };
    let enums::Message::Message(m) = &mut u.message else {
        panic!("expected message fixture")
    };
    let Some(enums::MessageReplyHeader::Header(header)) = &mut m.reply_to else {
        panic!("expected reply fixture")
    };
    header.reply_to_top_id = None;
    header.reply_to_peer_id = Some(tl::types::PeerChannel { channel_id: 125 }.into());
    m.reactions = Some(
        tl::types::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: false,
            results: vec![],
            recent_reactions: None,
            top_reactors: None,
        }
        .into(),
    );
    let (mut events, _) = receiver(vec![edit]).await;
    let event = events.next().await.unwrap();
    assert!(event.topic_id.is_none());
    let raw = event.raw.unwrap();
    assert_eq!(raw["reacted"], true);
    assert_eq!(raw["reply_to_peer_id"], -1_000_000_000_125_i64);
}

#[test]
fn error_for_legacy_sdks_retains_telegram_name_code_and_value() {
    let error = TransportError::from(InvocationError::Rpc(RpcError {
        code: 420,
        name: "FLOOD_WAIT".into(),
        value: Some(31),
        caused_by: Some(0x11223344),
    }));
    assert!(error.to_string().starts_with("rpc error 420: FLOOD_WAIT"));
    let wire = error.as_json();
    assert_eq!(wire["message"], "FLOOD_WAIT_31");
    assert_eq!(wire["code"], 420);
    assert_eq!(wire["value"], 31);
    assert_eq!(wire["caused_by"], 0x11223344);
}

#[tokio::test]
async fn forwarder_pauses_under_backpressure_and_reuses_the_dispatcher_channel() {
    let (mut output, mut dispatcher) = mpsc::channel(1);
    for partial in [true, false, true, false] {
        let mut batch = vec![decode(EDIT)];
        if partial {
            batch.push(decode(PRIVATE));
        }
        let (events, session) = receiver(batch).await;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(events.forward(output, stopped));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while dispatcher.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // The dispatcher has no spare capacity and has not consumed the first event.
        stop.send(()).unwrap();
        output = task.await.unwrap().unwrap();
        assert_eq!(dispatcher.recv().await.unwrap().id, 37);
        assert_eq!(
            session.updates_state().await.unwrap().seq,
            i32::from(!partial)
        );
        assert!(matches!(
            dispatcher.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    drop(output);
    assert!(dispatcher.recv().await.is_none());
}
