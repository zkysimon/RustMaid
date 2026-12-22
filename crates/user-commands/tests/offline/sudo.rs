use super::*;
use pagermaid_user_commands::sudo_reply_target;

const TOPIC: i32 = 23;
const SELECTED: i32 = 150;

fn packet(message: &t::Message) -> Event {
    let mut ev = event(FORUM, None, Some(TOPIC.into()));
    ev.kind = "edited".into();
    ev.text.clone_from(&message.message);
    let update = e::Update::from(t::UpdateEditChannelMessage {
        message: message.clone().into(),
        pts: 2,
        pts_count: 1,
    });
    let e::Chat::Channel(mut chat) = forum(false) else {
        unreachable!()
    };
    chat.access_hash = Some(978);
    let raw = ev.raw.as_mut().unwrap();
    raw["tl"] = boxed(update)["tl"].clone();
    raw["chats"] = json!([boxed(e::Chat::Channel(chat))["tl"]]);
    ev
}

fn command() -> t::Message {
    let mut m = msg(213, peer_forum(), 42, Some(TOPIC));
    m.message = ",sudo add".into();
    let Some(e::MessageReplyHeader::Header(h)) = &mut m.reply_to else {
        unreachable!()
    };
    h.reply_to_top_id = Some(TOPIC);
    h.reply_to_msg_id = Some(SELECTED);
    m
}

async fn resolve(event: &Event, messages: Option<Vec<t::Message>>) -> Result<i64> {
    let steps = messages.map(|rows| {
        raw::<f::channels::GetMessages>(page(rows, vec![]), |r| {
            assert_eq!(r.channel, channel());
            assert_eq!(
                r.id,
                [213, SELECTED].map(|id| e::InputMessage::from(t::InputMessageId { id }))
            );
        })
    });
    let host = Offline {
        steps: Mutex::new(steps.into_iter().collect()),
        language: Catalog::default(),
    };
    let result = sudo_reply_target(event, &host).await;
    assert!(host.steps.lock().unwrap().is_empty());
    result
}

#[tokio::test]
async fn edited_forum_reply_requires_both_original_messages_in_the_same_topic() {
    let current = command();
    let mut ev = packet(&current);
    ev.raw.as_mut().unwrap()["reply_sender_id"] = json!(999);
    let mut target = msg(SELECTED, peer_forum(), 88, Some(TOPIC));
    let mut fwd = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
    fwd.from_id = Some(peer_user(999));
    target.fwd_from = Some(fwd.into());
    assert_eq!(
        resolve(&ev, Some(vec![target.clone(), current.clone()]))
            .await
            .unwrap(),
        88
    );

    let mut changed = current.clone();
    changed.message = ",sudo remove".into();
    let mut retargeted = current.clone();
    retargeted.reply_to = None;
    for rows in [
        vec![target.clone()],
        vec![changed, target.clone()],
        vec![retargeted, target],
        vec![current.clone(), msg(SELECTED, peer_chat(), 88, Some(TOPIC))],
        vec![current.clone(), msg(SELECTED, peer_forum(), 88, Some(25))],
        vec![current.clone(), msg(149, peer_forum(), 88, Some(TOPIC))],
    ] {
        assert!(resolve(&ev, Some(rows)).await.is_err());
    }
}

#[tokio::test]
async fn unknown_channel_does_not_search_other_dialogs() {
    let mut ev = packet(&command());
    ev.raw.as_mut().unwrap()["chats"] = json!([]);
    let step = raw::<f::messages::GetPeerDialogs>(peer_dialogs(vec![], vec![]), |query| {
        assert_eq!(
            query.peers,
            [e::InputDialogPeer::from(t::InputDialogPeer {
                peer: t::InputPeerChannel {
                    channel_id: 7,
                    access_hash: 0
                }
                .into()
            })]
        );
    });
    let host = Offline {
        steps: Mutex::new([step].into()),
        language: Catalog::default(),
    };
    assert!(sudo_reply_target(&ev, &host).await.is_err());
    assert!(host.steps.lock().unwrap().is_empty());
}

#[tokio::test]
async fn automatic_topic_headers_and_invalid_packets_make_no_target_rpc() {
    let ordinary = msg(213, peer_forum(), 42, Some(TOPIC));
    assert_eq!(resolve(&packet(&ordinary), None).await.unwrap(), FORUM);
    let mut quoted_root = ordinary;
    let Some(e::MessageReplyHeader::Header(h)) = &mut quoted_root.reply_to else {
        unreachable!()
    };
    h.quote = true;
    assert!(resolve(&packet(&quoted_root), None).await.is_err());
    let mut external = command();
    let Some(e::MessageReplyHeader::Header(h)) = &mut external.reply_to else {
        unreachable!()
    };
    h.reply_to_peer_id = Some(peer_user(999));
    assert!(resolve(&packet(&external), None).await.is_err());
    let valid = packet(&command());
    for changed in [
        Event {
            id: 211,
            ..valid.clone()
        },
        Event {
            chat_id: -7,
            ..valid.clone()
        },
        Event {
            sender_id: 77,
            ..valid.clone()
        },
        Event {
            topic_id: Some(25),
            ..valid.clone()
        },
        Event {
            text: ",sudo remove".into(),
            ..valid.clone()
        },
        Event {
            kind: "message".into(),
            ..valid
        },
    ] {
        assert!(resolve(&changed, None).await.is_err());
    }
}
