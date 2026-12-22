use std::{cell::Cell, future::ready, io};

use grammers_client::{
    session::types::{PeerAuth, PeerId},
    tl::{self, Serializable},
};
use pagermaid_model::{Event, FormattedText};

use super::*;

fn peer() -> PeerRef {
    PeerRef {
        id: PeerId::channel(777).unwrap(),
        auth: PeerAuth::from_hash(888),
    }
}

fn event(op: &str) -> Event {
    serde_json::from_value(json!({
        "id":37, "chat_id":-1_000_000_000_777_i64, "outgoing":op == "edit", "topic_id":8
    }))
    .unwrap()
}

fn response_text() -> FormattedText {
    let mut text = FormattedText::from("🙂");
    text.styled(TextStyle::Bold, "A😀");
    text
}

fn formatted(op: &str) -> Action {
    let mut action = event(op).formatted_response(response_text());
    action.op = op.into();
    // Exercise an explicit override of the previous default in both directions.
    action.extra["no_webpage"] = (op != "edit").into();
    action
}

fn expected_entities() -> Vec<enums::MessageEntity> {
    vec![tl::types::MessageEntityBold {
        offset: 2,
        length: 3,
    }
    .into()]
}

fn acknowledge(request: &TextRequest) -> enums::Updates {
    match request {
        TextRequest::Edit(_) => enums::Updates::TooLong,
        TextRequest::Send(request) => tl::types::UpdateShort {
            update: tl::types::UpdateMessageId {
                random_id: request.random_id,
                id: 81,
            }
            .into(),
            date: 0,
        }
        .into(),
    }
}

fn rpc(code: i32, name: &str) -> InvocationError {
    InvocationError::Rpc(RpcError {
        code,
        name: name.into(),
        value: None,
        caused_by: None,
    })
}

async fn successful_request(action: &Action, premium: bool) -> TextRequest {
    let mut requests = Vec::new();
    let value = dispatch(
        action,
        peer(),
        premium,
        || panic!("unexpected Premium rejection"),
        |request| {
            let updates = acknowledge(&request);
            requests.push(request);
            ready(Ok(updates))
        },
    )
    .await
    .unwrap();
    assert_eq!(
        value,
        json!({"chat_id":action.chat_id, "message_id":if action.op == "edit" { 37 } else { 81 }})
    );
    assert_eq!(requests.len(), 1);
    requests.pop().unwrap()
}

fn read_tl<T: tl::Deserializable>(cursor: &mut tl::Cursor<'_>) -> T {
    T::deserialize(cursor).unwrap()
}

// Read the layer-233 layout independently from the request builders, including
// the presence flags, each boxed payload, and the end of the packet.
fn check_formatted_packet(action: &Action, request: &TextRequest, rich: bool) -> Option<i64> {
    let edit = action.op == "edit";
    let bytes = match request {
        TextRequest::Edit(request) => request.to_bytes(),
        TextRequest::Send(request) => request.to_bytes(),
    };
    let mut cursor = tl::Cursor::from_slice(&bytes);
    assert_eq!(
        read_tl::<u32>(&mut cursor),
        if edit { 0xb106e66c } else { 0xfef48f62 }
    );
    let mut flags = if rich { 1 << 23 } else { 1 << 3 };
    if action.extra["no_webpage"].as_bool().unwrap_or(edit) {
        flags |= 2;
    }
    if !edit {
        flags |= 1; // Forum reply header.
    } else if !rich {
        flags |= 1 << 11; // Optional edit message text.
    }
    assert_eq!(read_tl::<u32>(&mut cursor), flags);
    let expected_peer: enums::InputPeer = peer().into();
    assert_eq!(read_tl::<enums::InputPeer>(&mut cursor), expected_peer);
    let random_id = if edit {
        assert_eq!(read_tl::<i32>(&mut cursor), 37);
        if !rich {
            assert_eq!(read_tl::<String>(&mut cursor), "🙂A😀");
        }
        None
    } else {
        let enums::InputReplyTo::Message(header) = read_tl(&mut cursor) else {
            panic!("expected a forum reply")
        };
        let expected = if action.op == "reply" {
            (37, Some(8))
        } else {
            (8, None)
        };
        assert_eq!((header.reply_to_msg_id, header.top_msg_id), expected);
        assert_eq!(
            read_tl::<String>(&mut cursor),
            if rich { "" } else { "🙂A😀" }
        );
        Some(read_tl::<i64>(&mut cursor))
    };
    if rich {
        let decoded = read_tl::<enums::InputRichMessage>(&mut cursor);
        assert!(
            matches!(&decoded, enums::InputRichMessage::Message(message) if !message.blocks.is_empty())
        );
        assert_eq!(
            Some(decoded),
            rich_messages::from_formatted("🙂A😀", &expected_entities())
        );
    } else {
        assert_eq!(
            read_tl::<Vec<enums::MessageEntity>>(&mut cursor),
            expected_entities()
        );
    }
    assert_eq!(cursor.pos(), bytes.len());
    random_id
}

#[test]
fn bot_api_entity_payloads_survive_layer_233_serialization() {
    use enums::MessageEntity as E;
    let entities = parse_entities(
        "🙂abcdefg",
        &json!([
            {"type":"bold", "offset":0, "length":2},
            {"type":"italic", "offset":2, "length":1},
            {"type":"code", "offset":3, "length":1},
            {"type":"pre", "offset":4, "length":1, "language":"rust"},
            {"type":"pre", "offset":5, "length":1},
            {"type":"text_link", "offset":6, "length":1, "url":"https://example.org/?a=1&b=2"},
            {"type":"blockquote", "offset":7, "length":1},
            {"type":"expandable_blockquote", "offset":8, "length":1}
        ]),
    )
    .unwrap();
    let bytes = entities.to_bytes();
    let mut cursor = tl::Cursor::from_slice(&bytes);
    let decoded: Vec<E> = read_tl(&mut cursor);
    assert_eq!(cursor.pos(), bytes.len());
    assert_eq!(
        decoded
            .iter()
            .map(|e| (e.offset(), e.length()))
            .collect::<Vec<_>>(),
        [
            (0, 2),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 1),
            (7, 1),
            (8, 1)
        ]
    );
    assert!(matches!(&decoded[..], [
        E::Bold(_), E::Italic(_), E::Code(_), E::Pre(named), E::Pre(plain),
        E::TextUrl(link), E::Blockquote(quote), E::Blockquote(expandable)
    ] if named.language == "rust" && plain.language.is_empty() && link.url == "https://example.org/?a=1&b=2"
        && !quote.collapsed && expandable.collapsed));
}

#[tokio::test]
async fn edit_send_and_reply_serialize_the_representation_for_the_signed_in_account() {
    assert_eq!(tl::LAYER, 233);
    for op in ["edit", "send", "reply"] {
        let action = formatted(op);
        for premium in [false, true] {
            let request = successful_request(&action, premium).await;
            check_formatted_packet(&action, &request, premium);
        }
    }
}

#[tokio::test]
async fn a_photo_caption_edit_preserves_the_media_and_a_new_reply_can_be_rich() {
    for command in [",help", ",status"] {
        for outgoing in [false, true] {
            let event = crate::events::tests::forum_photo_command(command, outgoing);
            assert_eq!(event.raw.as_ref().unwrap()["rich_editable"], false);
            assert_eq!(event.text, command);
            let mut action = event.formatted_response(response_text());
            if command == ",help" {
                action = action.no_link_preview();
            }
            assert_eq!(action.op, if outgoing { "edit" } else { "reply" });
            assert_eq!(
                (action.chat_id, action.message_id),
                (-1_000_000_000_777, Some(37))
            );
            assert_eq!(action.extra["topic_id"], 8);
            assert_eq!(
                action.extra["no_webpage"].as_bool(),
                (command == ",help").then_some(true)
            );
            for premium in [false, true] {
                let request = successful_request(&action, premium).await;
                // Exact packet flags exclude replacement media on an edit.
                // For a reply the packet reader also checks the message and topic IDs.
                check_formatted_packet(&action, &request, premium && !outgoing);
            }
        }
    }
}

#[tokio::test]
async fn ordinary_and_external_actions_keep_their_text_entities_and_preview_defaults() {
    for op in ["edit", "send", "reply"] {
        let mut action = event(op).response("**<x>**");
        action.op = op.into();
        let (text, entities, rich, no_webpage) = match successful_request(&action, true).await {
            TextRequest::Edit(request) => (
                request.message.unwrap(),
                request.entities,
                request.rich_message,
                request.no_webpage,
            ),
            TextRequest::Send(request) => (
                request.message,
                request.entities,
                request.rich_message,
                request.no_webpage,
            ),
        };
        assert_eq!(text, action.text);
        assert!(entities.is_none() && rich.is_none());
        assert_eq!(no_webpage, op == "edit");
    }
    let mut external = formatted("reply");
    external
        .extra
        .as_object_mut()
        .unwrap()
        .remove("native_rich");
    check_formatted_packet(&external, &successful_request(&external, true).await, false);

    let mut empty = event("edit").response("");
    empty.extra = json!({"entities":[], "native_rich":true});
    let TextRequest::Edit(request) = successful_request(&empty, true).await else {
        panic!("expected edit")
    };
    assert!(request.message.is_none() && request.rich_message.is_none());
    assert_eq!(request.entities, Some(vec![]));

    let mut general = event("send").response("General");
    general.op = "send".into();
    general.extra = json!({"topic_id":1});
    let TextRequest::Send(request) = successful_request(&general, false).await else {
        panic!("expected send")
    };
    assert!(request.reply_to.is_none());
}

#[tokio::test]
async fn a_format_without_a_rich_representation_sends_ordinary_entities_once() {
    // A preformatted fragment inside a text line cannot become a preformatted page block.
    let mut text = FormattedText::from("prefix ");
    text.styled(TextStyle::Pre("rust".into()), "代码");
    let action = event("reply").formatted_response(text);
    let TextRequest::Send(request) = successful_request(&action, true).await else {
        panic!("expected send")
    };
    assert_eq!(request.message, "prefix 代码");
    assert!(request.rich_message.is_none());
    assert!(
        matches!(request.entities.as_deref(), Some([enums::MessageEntity::Pre(pre)])
        if pre.offset == 7 && pre.length == 2 && pre.language == "rust")
    );
}

#[tokio::test]
async fn a_definite_rejection_resends_the_same_edit_or_random_id_with_normal_entities_once() {
    for op in ["send", "reply", "edit"] {
        let action = formatted(op);
        for (code, name) in [
            (403, "PREMIUM_ACCOUNT_REQUIRED"),
            (400, "RICH_MESSAGE_UNSUPPORTED"),
            (400, "RICH_MESSAGE_TOO_LARGE"),
        ] {
            let expired = Cell::new(false);
            let mut attempts = Vec::new();
            let value = dispatch(
                &action,
                peer(),
                true,
                || expired.set(true),
                |request| {
                    let result = if attempts.is_empty() {
                        Err(rpc(code, name))
                    } else {
                        Ok(acknowledge(&request))
                    };
                    attempts.push(request);
                    ready(result)
                },
            )
            .await
            .unwrap();
            assert_eq!(attempts.len(), 2);
            let first = check_formatted_packet(&action, &attempts[0], true);
            let second = check_formatted_packet(&action, &attempts[1], false);
            assert_eq!(first, second);
            assert_eq!(expired.get(), name == "PREMIUM_ACCOUNT_REQUIRED");
            assert_eq!(
                value,
                json!({"chat_id":action.chat_id,"message_id": if op == "edit" { 37 } else { 81 }})
            );
        }
    }
}

#[tokio::test]
async fn ambiguous_outcomes_and_unrelated_rpc_errors_never_repeat_a_write() {
    for error in [
        InvocationError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "lost acknowledgement",
        )),
        rpc(420, "FLOOD_WAIT"),
        rpc(403, "CHAT_WRITE_FORBIDDEN"),
        rpc(406, "PRIVACY_PREMIUM_REQUIRED"),
        rpc(500, "RANDOM_ID_DUPLICATE"),
        rpc(500, "RICH_MESSAGE_INVALID"),
        rpc(400, "MESSAGE_NOT_MODIFIED"),
        rpc(400, "RICH_MESSAGE_PHOTO_NO_MEDIA_FOUND"),
    ] {
        let expected = match &error {
            InvocationError::Rpc(rpc) => Some(rpc.clone()),
            _ => None,
        };
        let mut failure = Some(error);
        let error = dispatch(
            &formatted("reply"),
            peer(),
            true,
            || panic!("unexpected Premium change"),
            |_| ready(Err(failure.take().expect("duplicate write"))),
        )
        .await
        .unwrap_err();
        assert!(failure.is_none());
        assert_eq!(error.rpc_error(), expected.as_ref());
        if expected.is_none() {
            assert!(matches!(
                error,
                TransportError::Telegram(InvocationError::Io(_))
            ));
        }
    }
}

#[tokio::test]
async fn a_plain_write_is_terminal_even_if_it_returns_a_rich_rejection() {
    for premium in [false, true] {
        let mut calls = 0;
        let error = dispatch(
            &formatted("send"),
            peer(),
            premium,
            || panic!("unexpected Premium change"),
            |_| {
                calls += 1;
                ready(Err(rpc(400, "RICH_MESSAGE_UNSUPPORTED")))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.rpc_error().unwrap().name, "RICH_MESSAGE_UNSUPPORTED");
        assert_eq!(calls, if premium { 2 } else { 1 });
    }
}

#[tokio::test]
async fn malformed_parameters_fail_before_invocation() {
    for (extra, expected) in [
        (json!([]), "extra must be an object or null"),
        (json!({"no_webpage":"true"}), "no_webpage"),
        (json!({"native_rich":42}), "native_rich"),
        (json!({"entities":null}), "entities must be an array"),
        (json!({"entities":{}}), "entities must be an array"),
        (json!({"entities":[false]}), "entities[0]"),
        (
            json!({"entities":[{"type":"unknown","offset":0,"length":1}]}),
            "unknown variant",
        ),
        (
            json!({"entities":[{"type":"code","offset":-1,"length":1}]}),
            "entities[0]",
        ),
        (
            json!({"entities":[{"type":"code","offset":0,"length":0}]}),
            "positive",
        ),
        (
            json!({"entities":[{"type":"bold","offset":1.5,"length":1}]}),
            "entities[0]",
        ),
        (
            json!({"entities":[{"type":"bold","offset":1,"length":4}]}),
            "exceeds",
        ),
        (
            json!({"entities":[{"type":"bold","offset":2,"length":1}]}),
            "surrogate pair",
        ),
        (
            json!({"entities":[{"type":"bold","offset":1,"length":1}]}),
            "surrogate pair",
        ),
        (
            json!({"entities":[{"type":"bold","offset":u64::MAX,"length":1}]}),
            "entities[0]",
        ),
        (
            json!({"entities":[{"type":"pre","language":true,"offset":0,"length":1}]}),
            "entities[0]",
        ),
        (
            json!({"entities":[{"type":"text_link","offset":0,"length":1}]}),
            "url",
        ),
        (
            json!({"entities":[{"type":"text_link","url":" ","offset":0,"length":1}]}),
            "url",
        ),
    ] {
        for op in ["send", "reply", "edit"] {
            let mut action = event(op).response("a😀z");
            action.op = op.into();
            action.extra = extra.clone();
            let error = dispatch(
                &action,
                peer(),
                true,
                || panic!("unexpected Premium change"),
                |_| async { panic!("invalid action reached Telegram") },
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{op}: {extra}: {error}"
            );
        }
    }
}
