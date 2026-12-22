use grammers_client::tl::{types as t, Deserializable};
use pagermaid_router::{Dialect, Registration, Router, RouterConfig};

use super::*;
use crate::tests::{decode, PRIVATE, TOPIC_ROOT};

const OWNER: i64 = 99;

fn user(user_id: i64) -> enums::Peer {
    t::PeerUser { user_id }.into()
}

fn saved_help() -> t::Message {
    let enums::Update::NewMessage(update) = decode(PRIVATE) else {
        panic!("expected private message fixture")
    };
    let enums::Message::Message(mut m) = update.message else {
        panic!("expected ordinary message")
    };
    m.out = false;
    m.peer_id = user(OWNER);
    m.message = ",help".into();
    m
}

fn message_updates(message: impl Into<enums::Message>) -> [enums::Update; 2] {
    let message = message.into();
    [
        t::UpdateNewMessage {
            message: message.clone(),
            pts: 1,
            pts_count: 1,
        }
        .into(),
        t::UpdateEditMessage {
            message,
            pts: 2,
            pts_count: 1,
        }
        .into(),
    ]
}

fn receive(update: &enums::Update, self_id: i64) -> Event {
    let bytes = update.to_bytes();
    let received = enums::Update::from_bytes(&bytes).unwrap();
    let state = State {
        date: 1,
        seq: 1,
        message_box: None,
    };
    let event = event_from_update(&received, &state, &Entities::new(&[], &[]), self_id);
    assert_eq!(event.raw.as_ref().unwrap()["tl"], STANDARD.encode(bytes));
    event
}

fn photo() -> enums::Photo {
    t::Photo {
        has_stickers: false,
        id: 432,
        access_hash: 511,
        file_reference: vec![1, 2],
        date: 1,
        sizes: vec![t::PhotoSize {
            r#type: "s".into(),
            w: 32,
            h: 32,
            size: 72,
        }
        .into()],
        video_sizes: None,
        dc_id: 2,
    }
    .into()
}

pub(crate) fn forum_photo_command(command: &str, outgoing: bool) -> Event {
    let message = t::Message {
        id: 37,
        peer_id: t::PeerChannel { channel_id: 777 }.into(),
        from_id: Some(user(if outgoing { OWNER } else { 33 })),
        out: outgoing,
        message: command.into(),
        media: Some(
            t::MessageMediaPhoto {
                spoiler: false,
                live_photo: false,
                photo: Some(photo()),
                ttl_seconds: None,
                video: None,
            }
            .into(),
        ),
        reply_to: Some(
            t::MessageReplyHeader {
                forum_topic: true,
                reply_to_msg_id: Some(8),
                ..t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap()
            }
            .into(),
        ),
        ..saved_help()
    };
    let update = t::UpdateNewChannelMessage {
        message: message.into(),
        pts: 1,
        pts_count: 1,
    };
    receive(&update.into(), OWNER)
}

#[test]
fn rich_editability_follows_the_boxed_message_content() {
    let original = receive(&decode(PRIVATE), OWNER).raw.unwrap();
    assert_eq!(original["tl"], PRIVATE);
    assert!(original.get("rich_editable").is_none());

    let preview = t::MessageMediaWebPage {
        force_large_media: false,
        force_small_media: false,
        manual: false,
        safe: true,
        webpage: t::WebPageEmpty {
            id: 13,
            url: Some("https://example.org/".into()),
        }
        .into(),
    };
    let game = t::MessageMediaGame {
        game: t::Game {
            id: 9,
            access_hash: 17,
            short_name: "test".into(),
            title: "Game".into(),
            description: "Fixture".into(),
            photo: photo(),
            document: None,
        }
        .into(),
    };
    let rich = t::RichMessage {
        rtl: false,
        part: false,
        blocks: vec![t::PageBlockParagraph {
            text: t::TextPlain {
                text: "Existing rich message".into(),
            }
            .into(),
        }
        .into()],
        photos: vec![],
        documents: vec![],
    };
    let document = |video: bool| t::MessageMediaDocument {
        video,
        document: Some(
            t::Document {
                id: 19,
                access_hash: 20,
                file_reference: vec![21],
                date: 1,
                dc_id: 2,
                mime_type: if video { "video/mp4" } else { "text/plain" }.into(),
                size: 128,
                thumbs: None,
                video_thumbs: None,
                attributes: vec![],
            }
            .into(),
        ),
        ..t::MessageMediaDocument::from_bytes(&[0; 4]).unwrap()
    };
    for (label, media, rich, caption) in [
        ("text", None, None, false),
        ("empty media", Some(enums::MessageMedia::Empty), None, false),
        ("web preview", Some(preview.into()), None, false),
        ("game", Some(game.into()), None, false),
        ("existing rich message", None, Some(rich.into()), false),
        ("file", Some(document(false).into()), None, true),
        ("video", Some(document(true).into()), None, true),
    ] {
        let mut message = t::Message {
            media,
            rich_message: rich,
            ..saved_help()
        };
        if message.rich_message.is_some() {
            message.message.clear();
        }
        for update in message_updates(message) {
            let raw = receive(&update, OWNER).raw.unwrap();
            assert_eq!(
                raw.get("rich_editable"),
                caption.then_some(Value::Bool(false)).as_ref(),
                "{label}"
            );
        }
    }
}

fn help_router() -> Router {
    let mut help = Registration::command(Dialect::Pm, "builtin", "help", "help");
    help.builtin = true;
    Router::new(RouterConfig::default(), vec![help]).unwrap()
}

#[test]
fn direct_saved_help_routes_and_edits_the_original_message() {
    let router = help_router();
    for from_id in [None, Some(user(OWNER))] {
        for saved_peer_id in [None, Some(user(OWNER))] {
            let m = t::Message {
                from_id: from_id.clone(),
                saved_peer_id,
                ..saved_help()
            };
            let id = i64::from(m.id);
            for (update, kind) in message_updates(m).iter().zip(["message", "edited"]) {
                let event = receive(update, OWNER);
                assert_eq!(event.kind, kind);
                assert!(event.outgoing);
                assert_eq!((event.sender_id, event.chat_id), (OWNER, OWNER));
                let call = router.route(&event).next().expect("owner ,help");
                assert_eq!(call.matched_command, "help");
                assert!(!call.sudo);
                let action = event.response("help text");
                assert_eq!(action.op, "edit");
                assert_eq!((action.chat_id, action.message_id), (OWNER, Some(id)));
            }
        }
    }
}

#[test]
fn incoming_and_indirect_help_do_not_reach_the_owner_route() {
    let router = help_router();
    let cases: &[(&str, fn(&mut t::Message))] = &[
        ("private inbox", |m| m.peer_id = user(33)),
        ("group inbox", |m| {
            m.peer_id = t::PeerChat { chat_id: OWNER }.into();
        }),
        ("other sender", |m| m.from_id = Some(user(33))),
        ("send as channel", |m| {
            m.from_id = Some(t::PeerChannel { channel_id: OWNER }.into());
        }),
        ("forwarded", |m| {
            m.fwd_from = Some(t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap().into());
        }),
        ("inline bot", |m| m.via_bot_id = Some(33)),
        ("business bot", |m| m.via_business_bot_id = Some(33)),
        ("guest chat", |m| m.guestchat_via_from = Some(user(33))),
        ("channel post", |m| m.post = true),
        ("signed channel post", |m| {
            m.post_author = Some("name".into());
        }),
        ("foreign saved dialog", |m| m.saved_peer_id = Some(user(33))),
        ("saved channel", |m| {
            m.saved_peer_id = Some(t::PeerChannel { channel_id: OWNER }.into());
        }),
        ("automated message", |m| m.offline = true),
        ("scheduled delivery", |m| m.from_scheduled = true),
        ("quick reply template", |m| {
            m.quick_reply_shortcut_id = Some(7);
        }),
    ];
    for &(label, change) in cases {
        for from_id in [None, Some(user(OWNER))] {
            let mut m = t::Message {
                from_id,
                ..saved_help()
            };
            change(&mut m);
            for update in message_updates(m) {
                let event = receive(&update, OWNER);
                assert!(!event.outgoing, "{label}");
                assert!(router.route(&event).next().is_none(), "{label}");
            }
        }
    }
    let mut m = saved_help();
    m.from_id = Some(user(OWNER));
    for update in message_updates(m) {
        for self_id in [0, 33] {
            let event = receive(&update, self_id);
            assert!(!event.outgoing);
            assert!(router.route(&event).next().is_none());
        }
    }
}

#[test]
fn only_ordinary_new_and_edited_updates_infer_saved_direction() {
    let enums::Update::NewChannelMessage(root) = decode(TOPIC_ROOT) else {
        panic!("expected channel update fixture")
    };
    let enums::Message::Service(mut service) = root.message else {
        panic!("expected service message")
    };
    service.out = false;
    service.peer_id = user(OWNER);
    service.from_id = Some(user(OWNER));
    for update in message_updates(service) {
        assert!(!receive(&update, OWNER).outgoing);
    }

    let scheduled = t::UpdateNewScheduledMessage {
        message: saved_help().into(),
    };
    let channel = t::UpdateNewChannelMessage {
        message: saved_help().into(),
        pts: 1,
        pts_count: 1,
    };
    let notification = t::UpdateServiceNotification {
        popup: false,
        invert_media: false,
        inbox_date: None,
        r#type: "notice".into(),
        message: ",help".into(),
        media: enums::MessageMedia::Empty,
        entities: vec![],
    };
    for update in [scheduled.into(), channel.into(), notification.into()] {
        assert!(!receive(&update, OWNER).outgoing);
    }

    let mut m = saved_help();
    m.out = true;
    m.via_bot_id = Some(33);
    for update in message_updates(m) {
        assert!(receive(&update, OWNER).outgoing);
    }
}
