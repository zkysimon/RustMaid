use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{
    enums as e, functions as f, types as t, Deserializable, Identifiable, RemoteCall, Serializable,
};
use pagermaid_model::{Action, Event};
use pagermaid_services::{i18n::Catalog, Services};
use pagermaid_user_commands::{invoke, local_operation, registrations, Host};
use serde_json::{json, Value};

#[path = "offline/identity_cases.rs"]
mod identity_cases;
#[path = "offline/log_notes.rs"]
mod log_notes;
#[path = "offline/plugin_document.rs"]
mod plugin_document;
#[path = "offline/saved_messages.rs"]
mod saved_messages;
mod status;
#[path = "offline/sudo.rs"]
mod sudo;

type Step = Box<dyn FnOnce(Action) -> Result<Value> + Send>;
struct Offline {
    steps: Mutex<VecDeque<Step>>,
    language: Catalog,
}

#[async_trait]
impl Host for Offline {
    async fn language(&self) -> Result<Catalog> {
        Ok(self.language.clone())
    }

    async fn invoke(&self, action: Action) -> Result<Value> {
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected {} request", action.op));
        step(action)
    }
}

#[test]
fn translated_usage_separates_reply_context_from_text_arguments() -> Result<()> {
    let root = tempfile::tempdir()?;
    for code in ["en", "zh-cn", "zh-tw", "ja"] {
        let language = Catalog::load(root.path(), Some(code));
        let rows = pagermaid_user_commands::registrations_for(&language);
        let usage = |name: &str| {
            rows.iter()
                .find(|row| row["command"] == name)
                .and_then(|row| row["parameters"].as_str())
                .expect("registered chat command with help metadata")
        };
        for name in ["pfp", "del", "prune"] {
            assert_eq!(usage(name), "", "{code} {name}");
        }
        for name in ["name", "username", "bio"] {
            assert_eq!(
                usage(name),
                language.text(&format!("{name}_parameters"), ""),
                "{code} {name}"
            );
        }
        for name in [
            "re",
            "selfprune",
            "profile",
            "block",
            "unblock",
            "log",
            "uslog",
        ] {
            let hint = usage(name);
            assert!(
                hint.starts_with('[') && hint.ends_with(']'),
                "{code} {name}: {hint}"
            );
        }
        let required = usage("yourprune");
        assert!(
            required.starts_with('<') && required.ends_with('>'),
            "{code}: {required}"
        );
    }
    Ok(())
}

fn styled_parts(action: &Action) -> Vec<(&str, String)> {
    let utf16: Vec<_> = action.text.encode_utf16().collect();
    action.extra["entities"]
        .as_array()
        .expect("formatting entities")
        .iter()
        .map(|span| {
            let offset = usize::try_from(span["offset"].as_u64().unwrap()).unwrap();
            let length = usize::try_from(span["length"].as_u64().unwrap()).unwrap();
            let text = String::from_utf16(&utf16[offset..offset + length]).unwrap();
            (span["type"].as_str().unwrap(), text)
        })
        .collect()
}

fn assert_styled_reply(actions: &[Action], event: &Event, text: &str, parts: &[(&str, &str)]) {
    let [action] = actions else {
        panic!("expected exactly one formatted reply")
    };
    let expected = event.response(text);
    assert_eq!(action.op, expected.op);
    assert_eq!(action.chat_id, expected.chat_id);
    assert_eq!(action.message_id, expected.message_id);
    assert_eq!(action.extra.get("topic_id"), expected.extra.get("topic_id"));
    assert_eq!(action.text, text);
    assert_eq!(
        styled_parts(action),
        parts
            .iter()
            .map(|&(kind, value)| (kind, value.to_owned()))
            .collect::<Vec<_>>()
    );
}

fn boxed<T: Serializable>(value: T) -> Value {
    json!({"tl": STANDARD.encode(value.to_bytes())})
}

fn raw<T>(response: T::Return, check: impl FnOnce(T) + Send + 'static) -> Step
where
    T: RemoteCall + Identifiable + Deserializable,
    T::Return: Serializable,
{
    let response = boxed(response);
    Box::new(move |action| {
        assert_eq!(action.op, "raw");
        let bytes = STANDARD.decode(action.extra["tl"].as_str().unwrap())?;
        // Reading the box verifies the actual method constructor as well as its fields.
        check(T::from_boxed_bytes(&bytes)?);
        Ok(response)
    })
}

fn peer_user(id: i64) -> e::Peer {
    t::PeerUser { user_id: id }.into()
}
fn peer_chat() -> e::Peer {
    t::PeerChat { chat_id: 7 }.into()
}
fn peer_forum() -> e::Peer {
    t::PeerChannel { channel_id: 7 }.into()
}
fn input_chat() -> e::InputPeer {
    t::InputPeerChat { chat_id: 7 }.into()
}
fn input_forum() -> e::InputPeer {
    t::InputPeerChannel {
        channel_id: 7,
        access_hash: 978,
    }
    .into()
}
fn channel() -> e::InputChannel {
    t::InputChannel {
        channel_id: 7,
        access_hash: 978,
    }
    .into()
}
const FORUM: i64 = -1_000_000_000_007;

fn peer_dialogs(users: Vec<e::User>, chats: Vec<e::Chat>) -> e::messages::PeerDialogs {
    t::messages::PeerDialogs {
        dialogs: vec![],
        messages: vec![],
        users,
        chats,
        state: t::updates::State {
            pts: 0,
            qts: 0,
            date: 0,
            seq: 0,
            unread_count: 0,
        }
        .into(),
    }
    .into()
}
fn resolve_forum() -> Step {
    let e::Chat::Channel(mut data) = forum(false) else {
        unreachable!()
    };
    data.access_hash = Some(978);
    raw::<f::messages::GetPeerDialogs>(peer_dialogs(vec![], vec![data.into()]), |r| {
        assert_eq!(
            r.peers,
            [e::InputDialogPeer::from(t::InputDialogPeer {
                peer: t::InputPeerChannel {
                    channel_id: 7,
                    access_hash: 0
                }
                .into(),
            })]
        );
    })
}
fn event(chat_id: i64, reply: Option<i32>, topic: Option<i64>) -> Event {
    serde_json::from_value(
        json!({"id":213,"chat_id":chat_id,"sender_id":42,"text":",command",
        "outgoing":true,"topic_id":topic,"raw":{"self_id":42,"reply_to_message_id":reply}}),
    )
    .unwrap()
}
fn registration(name: &str) -> Value {
    registrations()
        .into_iter()
        .find(|v| v["handler"] == name)
        .unwrap()
}
async fn run(name: &str, ev: &Event, args: &str, steps: Vec<Step>) -> Vec<Action> {
    localized(name, ev, args, steps, Catalog::default()).await
}

async fn localized(
    name: &str,
    ev: &Event,
    args: &str,
    steps: Vec<Step>,
    language: Catalog,
) -> Vec<Action> {
    let mut reg = registration(name);
    reg["matched_prefix"] = json!(ev.text.chars().next());
    let host = Offline {
        language,
        steps: Mutex::new(steps.into()),
    };
    let result = invoke(&reg, ev, args, &host)
        .await
        .unwrap()
        .unwrap_or_default();
    assert!(host.steps.lock().unwrap().is_empty(), "expected more calls");
    result
}

// Start with the minimal schema-valid body. The generated types then encode
// the complete boxed responses, including all flags for optional fields.
fn user(id: i64, name: &str) -> t::User {
    let mut bytes = vec![];
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(id.to_le_bytes());
    let mut user = t::User::from_bytes(&bytes).unwrap();
    user.first_name = Some(name.to_owned());
    user
}
fn msg(id: i32, peer: e::Peer, sender: i64, topic: Option<i32>) -> t::Message {
    let mut bytes = vec![];
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(id.to_le_bytes());
    bytes.extend(peer.to_bytes());
    bytes.extend(0i32.to_le_bytes());
    bytes.extend("fixture".to_owned().to_bytes());
    let mut m = t::Message::from_bytes(&bytes).unwrap();
    m.out = sender == 42;
    m.from_id = Some(peer_user(sender));
    if let Some(topic) = topic {
        let mut header = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
        header.forum_topic = true;
        header.reply_to_msg_id = Some(topic);
        m.reply_to = Some(header.into());
    }
    m
}
fn group(admin: bool, protected: bool) -> e::Chat {
    t::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: protected,
        id: 7,
        title: "Group".into(),
        photo: e::ChatPhoto::Empty,
        participants_count: 10,
        date: 0,
        version: 1,
        migrated_to: None,
        admin_rights: admin.then(|| {
            t::ChatAdminRights::from_bytes(&8u32.to_le_bytes())
                .unwrap()
                .into()
        }),
        default_banned_rights: None,
    }
    .into()
}
fn forum(admin: bool) -> e::Chat {
    let mut bytes = vec![];
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(7i64.to_le_bytes());
    bytes.extend("Forum".to_owned().to_bytes());
    bytes.extend(e::ChatPhoto::Empty.to_bytes());
    bytes.extend(0i32.to_le_bytes());
    let mut chat = t::Channel::from_bytes(&bytes).unwrap();
    chat.forum = true;
    chat.megagroup = true;
    chat.creator = admin;
    chat.into()
}
fn page(messages: Vec<t::Message>, chats: Vec<e::Chat>) -> e::messages::Messages {
    t::messages::Messages {
        messages: messages.into_iter().map(Into::into).collect(),
        topics: vec![],
        chats,
        users: vec![],
    }
    .into()
}
fn chats(chats: Vec<e::Chat>) -> e::messages::Chats {
    t::messages::Chats { chats }.into()
}
fn affected() -> e::messages::AffectedMessages {
    t::messages::AffectedMessages {
        pts: 10,
        pts_count: 1,
    }
    .into()
}
fn reply_read(id: i32, reply: t::Message, chats: Vec<e::Chat>) -> Step {
    raw::<f::messages::GetMessages>(page(vec![reply], chats), move |r| {
        assert_eq!(r.id, vec![e::InputMessage::from(t::InputMessageId { id })]);
    })
}
fn forum_reply(id: i32, reply: t::Message) -> Step {
    raw::<f::channels::GetMessages>(page(vec![reply], vec![]), move |r| {
        assert_eq!(r.channel, channel());
        assert_eq!(r.id, vec![e::InputMessage::from(t::InputMessageId { id })]);
    })
}
fn original(ev: &Event, text: &str) -> Step {
    let peer = if ev.chat_id == FORUM {
        peer_forum()
    } else {
        peer_chat()
    };
    let id = ev.id as i32;
    let mut m = msg(id, peer, 42, ev.topic_id.map(|n| n as i32));
    m.message = text.to_owned();
    if ev.chat_id == FORUM {
        forum_reply(id, m)
    } else {
        reply_read(id, m, vec![])
    }
}
fn mark_command(ev: &Event, status: &'static str) -> Step {
    let expected = ev.response(status);
    Box::new(move |action| {
        assert_eq!(action, expected);
        Ok(json!({"message_id":213}))
    })
}
fn delete(ids: Vec<i32>) -> Step {
    raw::<f::messages::DeleteMessages>(affected(), move |r| {
        assert!(r.revoke);
        assert_eq!(r.id, ids);
    })
}
fn forum_delete(ids: Vec<i32>) -> Step {
    raw::<f::channels::DeleteMessages>(affected(), move |r| {
        assert_eq!(r.channel, channel());
        assert_eq!(r.id, ids);
    })
}
fn notice(chat: i64, topic: Option<i64>, expected: &'static str, message_id: Option<i32>) -> Step {
    Box::new(move |action| {
        assert_eq!(
            (action.op.as_str(), action.chat_id, action.message_id),
            ("send", chat, None)
        );
        assert_eq!(action.extra["topic_id"].as_i64(), topic);
        assert_eq!(action.text, expected);
        Ok(json!({"chat_id": chat, "message_id": message_id}))
    })
}
fn photo(id: i64, size: i32) -> e::Photo {
    t::Photo {
        id,
        access_hash: id + 1,
        file_reference: vec![1, 2],
        date: 1,
        has_stickers: false,
        sizes: vec![t::PhotoSize {
            r#type: "y".into(),
            w: 300,
            h: 300,
            size,
        }
        .into()],
        video_sizes: None,
        dc_id: 2,
    }
    .into()
}

#[tokio::test]
async fn registration_and_direction_guards() {
    let rows = registrations();
    for row in &rows {
        let read_only = matches!(
            row["command"].as_str(),
            Some("stats" | "pingdc" | "connection")
        );
        assert_eq!(row["sudo"], read_only);
        assert_eq!(row["kind"], if read_only { "messages" } else { "message" });
        assert_eq!(row["dialect"], "pm");
        assert_eq!(row["plugin"], "@pagermaid-account");
    }
    let names: BTreeSet<_> = rows.iter().filter_map(|v| v["command"].as_str()).collect();
    assert_eq!(names.len(), 20);
    for name in [
        "id", "help", "ping", "status", "prefix", "sudo", "apt", "time",
    ] {
        assert!(!names.contains(name));
    }
    let mut ev = event(-7, None, None);
    ev.outgoing = false;
    for name in names {
        assert!(run(name, &ev, "true", vec![]).await.is_empty());
    }
    ev.outgoing = true;
    ev.sender_id = 99;
    assert!(run("bio", &ev, "new", vec![]).await.is_empty());
    ev.sender_id = 42;
    ev.kind = "edited".into();
    assert!(run("del", &ev, "", vec![]).await.is_empty());
    ev.kind = "message".into();
    ev.raw.as_mut().unwrap()["forwarded"] = true.into();
    assert!(run("name", &ev, "new", vec![]).await.is_empty());
}

#[tokio::test]
async fn profile_updates_preserve_arguments_and_report_rpc_errors() {
    let ev = event(FORUM, None, Some(4));
    let actions = run(
        "bio",
        &ev,
        "one  two\nthree",
        vec![raw::<f::account::UpdateProfile>(
            user(42, "Me").into(),
            |r| {
                assert_eq!(r.first_name, None);
                assert_eq!(r.last_name, None);
                assert_eq!(r.about.as_deref(), Some("one  two\nthree"));
            },
        )],
    )
    .await;
    assert_eq!(actions, vec![ev.response("Biography updated.")]);
    let name = run(
        "name",
        &ev,
        "Ada",
        vec![raw::<f::account::UpdateProfile>(
            user(42, "Ada").into(),
            |r| {
                assert_eq!(r.first_name.as_deref(), Some("Ada"));
                assert_eq!(r.last_name.as_deref(), Some(" "));
                assert_eq!(r.about, None);
            },
        )],
    )
    .await;
    assert_eq!(name, vec![ev.response("Name updated.")]);
    let clear = run(
        "username",
        &ev,
        "",
        vec![raw::<f::account::UpdateUsername>(
            user(42, "Ada").into(),
            |r| assert!(r.username.is_empty()),
        )],
    )
    .await;
    assert_eq!(clear, vec![ev.response("Username cleared.")]);
    let failure = run(
        "username",
        &ev,
        "taken",
        vec![Box::new(|_| anyhow::bail!("400 USERNAME_OCCUPIED"))],
    )
    .await;
    assert!(failure[0].text.contains("already in use"));
    assert!(run("name", &ev, "one two three", vec![]).await[0]
        .text
        .contains("Usage"));
}

#[tokio::test]
async fn remove_photos_only_uses_selected_references_and_confirmed_ids() {
    let ev = event(-7, None, None);
    let page = t::photos::Photos {
        users: vec![],
        photos: vec![photo(10, 10), photo(20, 10), photo(30, 10)],
    }
    .into();
    let actions = run(
        "rmpfp",
        &ev,
        "2",
        vec![
            raw::<f::photos::GetUserPhotos>(page, |r| {
                assert_eq!(
                    (r.user_id, r.limit, r.offset, r.max_id),
                    (e::InputUser::UserSelf, 2, 0, 0)
                );
            }),
            original(&ev, &ev.text),
            mark_command(&ev, "Removing the selected profile photos…"),
            raw::<f::photos::DeletePhotos>(vec![20], |r| {
                let ids: Vec<_> =
                    r.id.into_iter()
                        .map(|p| match p {
                            e::InputPhoto::Photo(p) => {
                                assert_eq!(p.access_hash, p.id + 1);
                                assert_eq!(p.file_reference, [1, 2]);
                                p.id
                            }
                            _ => panic!("missing photo reference"),
                        })
                        .collect();
                assert_eq!(ids, [10, 20]);
            }),
        ],
    )
    .await;
    assert_styled_reply(
        &actions,
        &ev,
        "Removed 1 profile photo.",
        &[("code", "Removed 1 profile photo.")],
    );
    assert!(run("rmpfp", &ev, "0", vec![]).await[0]
        .text
        .contains("0 profile"));
}

#[tokio::test]
async fn contact_resolution_uses_exact_peer_and_access_hash() {
    let mut contact = user(77, "Ada");
    contact.access_hash = Some(987);
    let peer: e::contacts::ResolvedPeer = t::contacts::ResolvedPeer {
        peer: peer_user(77),
        chats: vec![],
        users: vec![contact.into()],
    }
    .into();
    for prefix in [",", "-"] {
        let mut ev = event(77, None, None);
        ev.text = format!("{prefix}block @ada_user");
        let actions = run(
            "block",
            &ev,
            "@ada_user",
            vec![
                raw::<f::contacts::ResolveUsername>(peer.clone(), |r| {
                    assert_eq!(r.username, "ada_user")
                }),
                raw::<f::contacts::Block>(true, |r| {
                    assert_eq!(
                        r.id,
                        e::InputPeer::from(t::InputPeerUser {
                            user_id: 77,
                            access_hash: 987
                        })
                    );
                    assert!(!r.my_stories_from);
                }),
            ],
        )
        .await;
        assert_styled_reply(&actions, &ev, "Blocked user 77.", &[("code", "77")]);
    }
    let reply = event(-7, Some(11), None);
    let unblocked = run(
        "unblock",
        &reply,
        "",
        vec![
            reply_read(11, msg(11, peer_chat(), 77, None), vec![]),
            raw::<f::contacts::Unblock>(true, |r| {
                let e::InputPeer::UserFromMessage(p) = r.id else {
                    panic!("expected peer from reply")
                };
                assert_eq!((p.user_id, p.msg_id, p.peer), (77, 11, input_chat()));
            }),
        ],
    )
    .await;
    assert_styled_reply(&unblocked, &reply, "Unblocked user 77.", &[("code", "77")]);
}

#[tokio::test]
async fn protected_or_cross_peer_targets_cannot_be_copied_or_deleted() {
    let mut ev = event(-7, Some(10), None);
    let mut protected = msg(10, peer_chat(), 88, None);
    protected.noforwards = true;
    for name in ["pfp", "re"] {
        let result = run(
            name,
            &ev,
            "",
            vec![reply_read(10, protected.clone(), vec![])],
        )
        .await;
        assert!(result[0].text.contains("protected"));
    }
    for name in ["del", "prune"] {
        let result = run(
            name,
            &ev,
            "",
            vec![reply_read(10, msg(10, peer_user(88), 88, None), vec![])],
        )
        .await;
        assert!(result[0].text.contains("unavailable"));
    }
    ev.raw.as_mut().unwrap()["reply_to_peer_id"] = 88.into();
    assert!(run("del", &ev, "", vec![]).await[0]
        .text
        .contains("this conversation"));
}

#[tokio::test]
async fn repeat_forwards_in_topic_with_attribution_and_distinct_ids() {
    let ev = event(FORUM, Some(12), Some(5));
    assert!(run("re", &ev, "101", vec![]).await[0].text.contains("100"));
    let random_ids = Arc::new(Mutex::new(BTreeSet::new()));
    let mut steps = vec![
        resolve_forum(),
        forum_reply(12, msg(12, peer_forum(), 77, Some(5))),
    ];
    for _ in 0..2 {
        let ids = random_ids.clone();
        steps.push(raw::<f::messages::ForwardMessages>(
            e::Updates::TooLong,
            move |r| {
                assert_eq!(
                    (r.from_peer, r.to_peer, r.id, r.top_msg_id),
                    (input_forum(), input_forum(), vec![12], Some(5))
                );
                assert!(!r.drop_author && !r.drop_media_captions && !r.from_ephemeral);
                assert_eq!(r.random_id.len(), 1);
                assert!(ids.lock().unwrap().insert(r.random_id[0]));
            },
        ));
    }
    steps.push(forum_delete(vec![213]));
    assert!(run("re", &ev, "2", steps).await.is_empty());
}

#[tokio::test]
async fn delete_checks_group_rights_before_deleting_another_senders_message() {
    let ev = event(-7, Some(15), None);
    for admin in [false, true] {
        let mut steps = vec![
            reply_read(15, msg(15, peer_chat(), 77, None), vec![]),
            raw::<f::messages::GetChats>(chats(vec![group(admin, false)]), |r| {
                assert_eq!(r.id, [7])
            }),
        ];
        if admin {
            steps.push(delete(vec![15, 213]));
        }
        let actions = run("del", &ev, "", steps).await;
        if admin {
            assert!(actions.is_empty());
        } else {
            assert!(actions[0].text.contains("permission"));
        }
    }
}

#[tokio::test]
async fn selfprune_deduplicates_history_and_search_and_rechecks_sender() {
    let ev = event(-7, None, None);
    let actions = run(
        "selfprune",
        &ev,
        "3",
        vec![
            raw::<f::messages::GetHistory>(
                page(
                    vec![
                        msg(212, peer_chat(), 42, None),
                        msg(211, peer_chat(), 77, None),
                    ],
                    vec![],
                ),
                |r| {
                    assert_eq!(
                        (r.peer, r.max_id, r.offset_id, r.min_id),
                        (input_chat(), 213, 213, 0)
                    )
                },
            ),
            raw::<f::messages::Search>(
                page(
                    vec![
                        msg(212, peer_chat(), 42, None),
                        msg(211, peer_chat(), 77, None),
                        msg(210, peer_chat(), 42, None),
                        msg(209, peer_chat(), 42, None),
                        msg(208, peer_chat(), 42, None),
                    ],
                    vec![],
                ),
                |r| {
                    assert_eq!(
                        (r.peer, r.from_id, r.max_id, r.top_msg_id),
                        (input_chat(), Some(e::InputPeer::PeerSelf), 213, None)
                    );
                },
            ),
            original(&ev, &ev.text),
            mark_command(&ev, "Deleting the selected messages…"),
            delete(vec![212, 210, 209]),
            delete(vec![213]),
            notice(-7, None, "Deleted 3 / 3 messages.", None),
        ],
    )
    .await;
    assert!(actions.is_empty());
    assert!(run("selfprune", &ev, "-1", vec![]).await[0]
        .text
        .contains("count"));
}

#[tokio::test]
async fn prune_pages_the_topic_before_deleting_and_never_crosses_boundaries() {
    let ev = event(FORUM, Some(10), Some(3));
    let messages: Vec<_> = (10..213)
        .rev()
        .map(|id| {
            let topic = if id == 90 { Some(8) } else { Some(3) };
            let peer = if id == 63 { peer_user(7) } else { peer_forum() };
            msg(id, peer, 77, topic)
        })
        .collect();
    let mut steps = vec![
        resolve_forum(),
        forum_reply(10, msg(10, peer_forum(), 77, Some(3))),
    ];
    let mut next_offset = 213;
    for chunk in messages.chunks(100) {
        let offset = next_offset;
        next_offset = chunk.last().unwrap().id;
        steps.push(raw::<f::messages::GetReplies>(
            page(chunk.to_vec(), vec![]),
            move |r| {
                assert_eq!(
                    (r.peer, r.msg_id, r.offset_id, r.min_id, r.max_id, r.limit),
                    (input_forum(), 3, offset, 9, 213, 100)
                );
            },
        ));
    }
    steps.push(raw::<f::channels::GetChannels>(
        chats(vec![forum(true)]),
        |r| assert_eq!(r.id, [channel()]),
    ));
    let expected: Vec<_> = (10..213).rev().filter(|&i| i != 90 && i != 63).collect();
    for batch in expected.chunks(100) {
        steps.push(forum_delete(batch.to_vec()));
    }
    steps.push(forum_delete(vec![213]));
    steps.push(notice(
        FORUM,
        Some(3),
        "Deleted 202 / 202 messages.",
        Some(217),
    ));
    steps.push(forum_delete(vec![217]));
    assert!(run("prune", &ev, "", steps).await.is_empty());
}

#[tokio::test]
async fn yourprune_limits_the_explicit_sender_and_keeps_the_topic() {
    let ev = event(FORUM, Some(190), Some(3));
    let selected = vec![
        msg(212, peer_forum(), 88, Some(3)),
        msg(211, peer_forum(), 77, Some(4)),
        msg(210, peer_forum(), 77, Some(3)),
        msg(209, peer_forum(), 77, Some(3)),
    ];
    let actions = run(
        "yourprune",
        &ev,
        "1",
        vec![
            resolve_forum(),
            forum_reply(190, msg(190, peer_forum(), 77, Some(3))),
            raw::<f::messages::GetReplies>(page(selected, vec![]), |r| assert_eq!(r.msg_id, 3)),
            raw::<f::channels::GetChannels>(chats(vec![forum(true)]), |_| {}),
            original(&ev, &ev.text),
            mark_command(&ev, "Deleting the selected messages…"),
            forum_delete(vec![210]),
            forum_delete(vec![213]),
            notice(FORUM, Some(3), "Deleted 1 / 1 messages.", None),
        ],
    )
    .await;
    assert!(actions.is_empty());
}

#[tokio::test]
async fn logging_commands_honor_enabled_flag_and_configured_destination() {
    let ev = event(-7, None, None);
    let disabled = run(
        "uslog",
        &ev,
        "hello",
        vec![Box::new(|a| {
            assert_eq!(a.op, "account.log_target");
            Ok(json!(false))
        })],
    )
    .await;
    assert!(disabled[0].text.contains("disabled"));

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("config.yml"),
        "log: true\nlog_chatid: -8\n",
    )
    .unwrap();
    let store = Services::open(temp.path()).unwrap();
    let enabled = || -> Step {
        let store = store.clone();
        Box::new(move |a| {
            assert_eq!(a.op, "account.log_target");
            local_operation(&store, &a)
        })
    };
    for ev in [
        Event {
            outgoing: false,
            sender_id: 77,
            ..ev.clone()
        },
        Event {
            sender_id: 77,
            ..ev.clone()
        },
        Event {
            raw: None,
            ..ev.clone()
        },
    ] {
        assert!(run("uslog", &ev, "hello", vec![]).await.is_empty());
    }
    let done = run(
        "log",
        &ev,
        "multi  line\nlog",
        vec![
            enabled(),
            raw::<f::messages::SendMessage>(e::Updates::TooLong, |r| {
                assert_eq!(
                    (r.peer, r.reply_to, r.message.as_str()),
                    (
                        t::InputPeerChat { chat_id: 8 }.into(),
                        None,
                        "multi  line\nlog"
                    )
                );
                assert!(r.entities.is_none());
            }),
            delete(vec![213]),
        ],
    )
    .await;
    assert!(done.is_empty());
    let source = event(FORUM, Some(11), Some(3));
    let result = run(
        "uslog",
        &source,
        "**ignored when replying**",
        vec![
            enabled(),
            resolve_forum(),
            forum_reply(11, msg(11, peer_forum(), 77, Some(3))),
            raw::<f::messages::ForwardMessages>(e::Updates::TooLong, |r| {
                assert_eq!(
                    (r.from_peer, r.to_peer, r.id, r.top_msg_id),
                    (
                        input_forum(),
                        t::InputPeerChat { chat_id: 8 }.into(),
                        vec![11],
                        None
                    )
                );
            }),
        ],
    )
    .await;
    assert_eq!(result, vec![source.response("Logged.")]);
}

#[tokio::test]
async fn ghost_and_deny_reuse_legacy_sqlitedict_and_filter_incoming_by_peer_and_kind() {
    let temp = tempfile::tempdir().unwrap();
    let store = Services::open(temp.path()).unwrap();
    // pickle.dumps(True, protocol=4), as stored in older installations.
    store
        .legacy_put_raw("ghosted.chat_id.-7", &[0x80, 4, 0x88, 0x2e])
        .unwrap();
    fn local(s: &Services) -> Step {
        let s = s.clone();
        Box::new(move |a| local_operation(&s, &a))
    }
    let owner = event(-7, None, None);
    assert!(run("ghost", &owner, "status", vec![local(&store)]).await[0]
        .text
        .contains("enabled"));
    assert!(run(
        "deny",
        &owner,
        "true",
        vec![raw::<f::messages::GetChats>(
            chats(vec![group(false, false)]),
            |_| {}
        ),]
    )
    .await[0]
        .text
        .contains("permission"));
    assert!(run(
        "deny",
        &owner,
        "true",
        vec![
            raw::<f::messages::GetChats>(chats(vec![group(true, false)]), |_| {}),
            local(&store),
            delete(vec![213]),
        ]
    )
    .await
    .is_empty());
    drop(store);
    let store = Services::open(temp.path()).unwrap();
    assert!(serde_pickle::from_slice::<bool>(
        &store.legacy_get_raw("denied.chat_id.-7").unwrap().unwrap(),
        Default::default()
    )
    .unwrap());
    let mut incoming = owner.clone();
    incoming.outgoing = false;
    incoming.sender_id = 77;
    assert!(run(
        "chat_rules",
        &incoming,
        "",
        vec![
            local(&store),
            raw::<f::messages::ReadHistory>(affected(), |r| assert_eq!(
                (r.peer, r.max_id),
                (input_chat(), 213)
            )),
            raw::<f::messages::GetChats>(chats(vec![group(true, false)]), |_| {}),
            delete(vec![213]),
        ]
    )
    .await
    .is_empty());
    incoming.kind = "edited".into();
    assert!(run("chat_rules", &incoming, "", vec![]).await.is_empty());
    incoming.kind = "message".into();
    incoming.chat_id = -8;
    assert!(run("chat_rules", &incoming, "", vec![local(&store)])
        .await
        .is_empty());
    assert!(run(
        "deny",
        &owner,
        "false",
        vec![local(&store), delete(vec![213])]
    )
    .await
    .is_empty());
    assert!(store.legacy_get_raw("denied.chat_id.-7").unwrap().is_none());
    assert!(
        run("ghost", &event(42, None, None), "true", vec![]).await[0]
            .text
            .contains("Saved Messages")
    );
}

#[tokio::test]
async fn ghost_acknowledges_only_the_active_topic_through_this_message() {
    let mut ev = event(FORUM, None, Some(3));
    ev.outgoing = false;
    ev.sender_id = 77;
    run(
        "chat_rules",
        &ev,
        "",
        vec![
            Box::new(|_| Ok(json!({"ghost":true,"deny":false}))),
            resolve_forum(),
            raw::<f::messages::ReadDiscussion>(true, |r| {
                assert_eq!((r.peer, r.msg_id, r.read_max_id), (input_forum(), 3, 213));
            }),
        ],
    )
    .await;
}

#[tokio::test]
async fn profile_photo_uses_the_media_dc_and_uploads_through_the_home_account() {
    let ev = event(-7, Some(14), None);
    let mut media = msg(14, peer_chat(), 77, None);
    let avatar = photo(24, 4);
    media.media = Some(
        t::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            photo: Some(avatar.clone()),
            ttl_seconds: None,
            video: None,
        }
        .into(),
    );
    let protected = run(
        "pfp",
        &ev,
        "",
        vec![reply_read(14, media.clone(), vec![group(true, true)])],
    )
    .await;
    assert!(protected[0].text.contains("protected"));
    let file_id = Arc::new(Mutex::new(None));
    let captured = file_id.clone();
    let result = run(
        "pfp",
        &ev,
        "",
        vec![
            reply_read(14, media, vec![group(true, false)]),
            original(&ev, &ev.text),
            mark_command(&ev, "Updating the profile photo…"),
            Box::new(|a| {
                assert_eq!((a.op.as_str(), &a.extra["dc_id"]), ("raw", &json!(2)));
                let request = f::upload::GetFile::from_boxed_bytes(
                    &STANDARD.decode(a.extra["tl"].as_str().unwrap())?,
                )?;
                assert_eq!((request.offset, request.limit), (0, 512 * 1024));
                assert!(!request.cdn_supported);
                let e::InputFileLocation::InputPhotoFileLocation(loc) = request.location else {
                    panic!("wrong file location")
                };
                assert_eq!(
                    (loc.id, loc.access_hash, loc.file_reference, loc.thumb_size),
                    (24, 25, vec![1, 2], "y".into())
                );
                Ok(boxed(e::upload::File::from(t::upload::File {
                    r#type: e::storage::FileType::FileJpeg,
                    mtime: 1,
                    bytes: b"pic!".to_vec(),
                })))
            }),
            raw::<f::upload::SaveFilePart>(true, move |r| {
                assert_eq!(r.file_part, 0);
                assert_eq!(r.bytes, b"pic!");
                *captured.lock().unwrap() = Some(r.file_id);
            }),
            raw::<f::photos::UploadProfilePhoto>(
                t::photos::Photo {
                    photo: avatar,
                    users: vec![],
                }
                .into(),
                move |r| {
                    let Some(e::InputFile::File(file)) = r.file else {
                        panic!("expected uploaded photo")
                    };
                    assert_eq!(Some(file.id), *file_id.lock().unwrap());
                    assert_eq!((file.parts, file.name.as_str()), (1, "profile.jpg"));
                    assert_eq!(file.md5_checksum, format!("{:x}", md5::compute(b"pic!")));
                },
            ),
        ],
    )
    .await;
    assert_eq!(result, vec![ev.response("Profile photo updated.")]);
}

fn full_user(id: i64, avatar: Option<e::Photo>, protected: bool) -> e::users::UserFull {
    let mut bytes = vec![];
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(id.to_le_bytes());
    let settings: e::PeerSettings = t::PeerSettings::from_bytes(&[0; 4]).unwrap().into();
    bytes.extend(settings.to_bytes());
    let notifications: e::PeerNotifySettings =
        t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into();
    bytes.extend(notifications.to_bytes());
    bytes.extend(3i32.to_le_bytes());
    let mut full = t::UserFull::from_bytes(&bytes).unwrap();
    full.about = Some("A biography".into());
    full.profile_photo = avatar;
    full.noforwards_peer_enabled = protected;
    let mut person = user(id, "Ada");
    person.username = Some("ada_user".into());
    t::users::UserFull {
        full_user: full.into(),
        chats: vec![],
        users: vec![person.into()],
    }
    .into()
}

#[tokio::test]
async fn profile_uses_real_account_entities_and_falls_back_to_text_for_protected_photos() {
    let mut ev = event(-7, None, None);
    let mut from_batch = user(77, "Ada");
    from_batch.access_hash = Some(987);
    ev.raw.as_mut().unwrap()["users"] =
        json!([STANDARD.encode(e::User::from(from_batch).to_bytes())]);
    let e::users::UserFull::Full(mut profile) = full_user(77, Some(photo(28, 10)), true);
    let e::User::User(person) = &mut profile.users[0] else {
        unreachable!()
    };
    let name = "Ada 🦀 **literal**";
    person.first_name = Some(name.into());
    let result = run(
        "profile",
        &ev,
        "77",
        vec![raw::<f::users::GetFullUser>(profile.into(), |r| {
            assert_eq!(
                r.id,
                e::InputUser::from(t::InputUser {
                    user_id: 77,
                    access_hash: 987
                })
            );
        })],
    )
    .await;
    assert_eq!(result[0].op, "edit");
    let styles = styled_parts(&result[0]);
    assert!(styles
        .iter()
        .any(|(kind, value)| *kind == "code" && value == "77"));
    assert!(styles
        .iter()
        .any(|(kind, value)| *kind == "text_link" && value == name));
    assert!(result[0].extra["entities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|span| span["type"] == "text_link" && span["url"] == "tg://user?id=77"));
    for info in [
        "ID: 77",
        "@ada_user",
        "Ada",
        "A biography",
        "Common chats: 3",
    ] {
        assert!(result[0].text.contains(info));
    }
}

#[tokio::test]
async fn profile_photo_caption_replies_in_the_original_forum_topic() {
    let ev = event(FORUM, Some(190), Some(3));
    let result = run(
        "profile",
        &ev,
        "",
        vec![
            resolve_forum(),
            forum_reply(190, msg(190, peer_forum(), 77, Some(3))),
            raw::<f::users::GetFullUser>(full_user(77, Some(photo(28, 10)), false), |r| {
                let e::InputUser::FromMessage(p) = r.id else {
                    panic!("expected replied-to user")
                };
                assert_eq!((p.peer, p.msg_id, p.user_id), (input_forum(), 190, 77));
            }),
            resolve_forum(),
            raw::<f::messages::SendMedia>(e::Updates::TooLong, |r| {
                assert_eq!(r.peer, input_forum());
                let Some(e::InputReplyTo::Message(h)) = r.reply_to else {
                    panic!("missing topic")
                };
                assert_eq!((h.reply_to_msg_id, h.top_msg_id), (190, Some(3)));
                let e::InputMedia::Photo(photo) = r.media else {
                    panic!("expected existing profile photo")
                };
                assert_eq!(
                    photo.id,
                    e::InputPhoto::from(t::InputPhoto {
                        id: 28,
                        access_hash: 29,
                        file_reference: vec![1, 2]
                    })
                );
                assert!(r.message.contains("A biography"));
                let entities = r.entities.expect("formatted photo caption");
                assert!(entities.iter().any(|e| matches!(e, e::MessageEntity::Bold(_))));
                assert!(entities.iter().any(|e| matches!(e, e::MessageEntity::Code(_))));
                assert!(entities.iter().any(|e| matches!(e, e::MessageEntity::TextUrl(link) if link.url == "tg://user?id=77")));
            }),
            forum_delete(vec![213]),
        ],
    )
    .await;
    assert!(result.is_empty());
}

#[tokio::test]
async fn numeric_resolution_uses_authorized_dialogs_when_ambient_id_is_unknown() {
    let ev = event(-7, None, None);
    let mut person = user(77, "Target");
    person.access_hash = Some(222);
    let list = t::messages::Dialogs {
        dialogs: vec![],
        messages: vec![],
        chats: vec![],
        users: vec![person.into()],
    }
    .into();
    let result = run(
        "block",
        &ev,
        "77",
        vec![
            raw::<f::messages::GetPeerDialogs>(peer_dialogs(vec![], vec![]), |r| {
                assert_eq!(
                    r.peers,
                    [e::InputDialogPeer::from(t::InputDialogPeer {
                        peer: t::InputPeerUser {
                            user_id: 77,
                            access_hash: 0
                        }
                        .into()
                    })]
                );
            }),
            raw::<f::messages::GetDialogs>(list, |r| {
                assert_eq!((r.offset_id, r.offset_date, r.limit), (0, 0, 100))
            }),
            raw::<f::contacts::Block>(true, |r| {
                assert_eq!(
                    r.id,
                    e::InputPeer::from(t::InputPeerUser {
                        user_id: 77,
                        access_hash: 222
                    })
                )
            }),
        ],
    )
    .await;
    assert_styled_reply(&result, &ev, "Blocked user 77.", &[("code", "77")]);
}

#[tokio::test]
async fn redelivered_count_prune_cannot_select_another_batch_after_the_first_mutation() {
    let ev = event(-7, None, None);
    // The original selection was already removed. A fresh history call now
    // returns older messages, but the command was marked before that deletion.
    let steps = vec![
        raw::<f::messages::GetHistory>(page(vec![msg(190, peer_chat(), 42, None)], vec![]), |_| {}),
        original(&ev, "Deleting the selected messages…"),
    ];
    assert!(run("selfprune", &ev, "1", steps).await.is_empty());
}

#[tokio::test]
async fn saved_subdialog_and_unattributable_forum_header_fail_closed() {
    let mut ev = event(FORUM, Some(190), Some(3));
    let mut command = msg(213, peer_forum(), 42, Some(3));
    command.message = ev.text.clone();
    command.saved_peer_id = Some(peer_user(7));
    let update: e::Update = t::UpdateNewChannelMessage {
        message: command.into(),
        pts: 1,
        pts_count: 1,
    }
    .into();
    ev.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
    assert!(run("selfprune", &ev, "1", vec![]).await[0]
        .text
        .contains("ordinary conversation"));

    let ev = event(FORUM, Some(190), Some(3));
    let mut other = msg(190, peer_forum(), 77, Some(3));
    let Some(e::MessageReplyHeader::Header(header)) = &mut other.reply_to else {
        unreachable!()
    };
    header.reply_to_peer_id = Some(peer_user(77));
    let result = run(
        "del",
        &ev,
        "",
        vec![resolve_forum(), forum_reply(190, other)],
    )
    .await;
    assert!(result[0].text.contains("unavailable"));
}

#[tokio::test]
async fn configured_bio_errors_and_prune_use_shipped_messages_in_the_triggering_topic() {
    let root = tempfile::tempdir().unwrap();
    let ev = event(FORUM, None, Some(3));
    for (name, bio, occupied, removed) in [
        (
            "en",
            "Bio updated.",
            "Error: Username is taken.",
            "deleted 0 / 0 messages.",
        ),
        (
            "zh-cn",
            "个人简介已更新。",
            "错误：用户名已被占用。",
            "删除了 0 / 0 条消息。",
        ),
        (
            "zh-tw",
            "已更新個人簡介。",
            "錯誤！此使用者名稱已被使用。",
            "刪除了 0 / 0 則訊息。",
        ),
        (
            "ja",
            "自己紹介を更新しました。",
            "エラー：このユーザー名は使用されています。",
            "削除済み： 0 / 0 件",
        ),
    ] {
        let lang = Catalog::load(root.path(), Some(name));
        let text = "Ada {command}\n阿达";
        let actions = localized(
            "bio",
            &ev,
            text,
            vec![raw::<f::account::UpdateProfile>(
                user(42, "Ada").into(),
                move |r| {
                    assert_eq!(r.about.as_deref(), Some(text));
                },
            )],
            lang.clone(),
        )
        .await;
        assert_eq!(actions, vec![ev.response(bio)]);
        let denied = localized(
            "username",
            &ev,
            "taken",
            vec![Box::new(|_| anyhow::bail!("400 USERNAME_OCCUPIED"))],
            lang.clone(),
        )
        .await;
        assert_eq!(denied, vec![ev.response(occupied)]);
        assert!(localized(
            "selfprune",
            &ev,
            "0",
            vec![
                resolve_forum(),
                forum_delete(vec![213]),
                notice(FORUM, Some(3), removed, None)
            ],
            lang
        )
        .await
        .is_empty());
    }
}

#[tokio::test]
async fn profile_caption_localizes_labels_and_flags_without_translating_user_data() {
    let root = tempfile::tempdir().unwrap();
    let ev = event(-7, None, None);
    for (name, heading, first, common, verified) in [
        (
            "en",
            "Profile",
            "First name: Ada",
            "Groups in common: 3",
            "Verified: No",
        ),
        (
            "zh-cn",
            "用户简介",
            "名字: Ada",
            "共同群组: 3",
            "官方认证: 否",
        ),
    ] {
        let replies = localized(
            "profile",
            &ev,
            "me",
            vec![raw::<f::users::GetFullUser>(
                full_user(42, None, false),
                |r| assert_eq!(r.id, e::InputUser::UserSelf),
            )],
            Catalog::load(root.path(), Some(name)),
        )
        .await;
        assert_eq!(replies[0].text.lines().next(), Some(heading));
        for line in [first, common, verified] {
            assert!(replies[0].text.lines().any(|s| s == line));
        }
        assert!(replies[0].text.contains("A biography"));
    }
}

#[tokio::test]
async fn prune_handles_sparse_ids_in_one_chat() {
    let mut ev = event(-7, Some(10), None);
    ev.id = 90_000;
    let first = msg(10, peer_chat(), 42, None);
    let actions = run(
        "prune",
        &ev,
        "",
        vec![
            reply_read(10, first.clone(), vec![]),
            raw::<f::messages::GetHistory>(
                page(vec![msg(89999, peer_chat(), 42, None), first], vec![]),
                |r| assert_eq!((r.min_id, r.max_id), (9, 90_000)),
            ),
            delete(vec![89999, 10]),
            delete(vec![90_000]),
            notice(-7, None, "Deleted 3 / 3 messages.", None),
        ],
    )
    .await;
    assert!(actions.is_empty());
}

#[tokio::test]
async fn failed_ghost_does_not_prevent_deny() {
    let mut ev = event(-7, None, None);
    ev.outgoing = false;
    ev.sender_id = 77;
    let steps: Vec<Step> = vec![
        Box::new(|_| Ok(json!({"ghost": true, "deny": true}))),
        Box::new(|_| anyhow::bail!("read failed")),
        raw::<f::messages::GetChats>(chats(vec![group(true, false)]), |_| {}),
        delete(vec![213]),
    ];
    let host = Offline {
        language: Catalog::default(),
        steps: Mutex::new(steps.into()),
    };
    let reg = json!({"plugin":pagermaid_user_commands::PLUGIN,"handler":"chat_rules"});
    assert!(invoke(&reg, &ev, "", &host).await.is_err());
    assert!(host.steps.lock().unwrap().is_empty());
}
