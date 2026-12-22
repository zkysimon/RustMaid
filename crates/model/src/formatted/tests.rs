use super::*;
use serde_json::Value;

fn event(outgoing: bool) -> Event {
    serde_json::from_value(json!({
        "id": 42, "chat_id": -1001234567890_i64, "outgoing": outgoing, "topic_id": 8
    }))
    .unwrap()
}

#[test]
fn nested_and_appended_entities_use_utf16_offsets_in_outer_to_inner_order() {
    let mut message = FormattedText::from(String::from("🚀 "));
    message.span(TextStyle::Blockquote, |line| {
        line.styled(TextStyle::Bold, "中😀");
        line.push(" <&> ");
        line.span(TextStyle::Italic, |word| {
            word.styled(
                TextStyle::TextLink("https://example.org".into()),
                "e\u{301}",
            );
        });
    });
    let mut tail = FormattedText::from("\n");
    tail.styled(TextStyle::Pre("rust".into()), "`x`");
    message.append(tail);
    message.styled(TextStyle::Code, "");
    message.span(TextStyle::ExpandableBlockquote, |_| {});
    assert_eq!(message.as_str(), "🚀 中😀 <&> e\u{301}\n`x`");

    let reply = event(false).formatted_response(message).no_link_preview();
    assert_eq!(reply.op, "reply");
    assert_eq!(reply.message_id, Some(42));
    assert_eq!(reply.chat_id, -1001234567890);
    assert_eq!(
        reply.extra,
        json!({
            "topic_id": 8, "no_webpage": true, "native_rich": true,
            "entities": [
                {"type":"blockquote", "offset":3, "length":10},
                {"type":"bold", "offset":3, "length":3},
                {"type":"italic", "offset":11, "length":2},
                {"type":"text_link", "offset":11, "length":2, "url":"https://example.org"},
                {"type":"pre", "offset":14, "length":3, "language":"rust"}
            ]
        })
    );
    assert_eq!(
        serde_json::from_value::<Action>(serde_json::to_value(&reply).unwrap()).unwrap(),
        reply
    );
}

#[test]
fn literal_outputs_and_empty_spans_have_the_original_action_wire_shape() {
    let mut event = event(true);
    event.topic_id = None;
    let literal = "**bold?** <a href='url'>x</a> 😃";
    let expected = json!({"op":"edit", "chat_id":event.chat_id, "message_id":42, "text":literal, "extra":null});
    let mut built = FormattedText::default();
    built.push(literal);
    built.span(TextStyle::Bold, |s| s.styled(TextStyle::Italic, ""));
    for action in [
        event.response(literal),
        event.formatted_response(FormattedText::from(literal)),
        event.formatted_response(built),
    ] {
        assert_eq!(serde_json::to_value(&action).unwrap(), expected);
        assert_eq!(action.no_link_preview().extra, json!({"no_webpage":true}));
    }
    let mut metadata = event.response("link");
    metadata.extra = json!({"other":{"key":1},"no_webpage":false});
    assert_eq!(
        metadata.no_link_preview().extra,
        json!({"other":{"key":1},"no_webpage":true})
    );

    let mut malformed = event.response("link");
    malformed.extra = Value::Bool(false);
    assert_eq!(malformed.no_link_preview().extra, false);
}

#[cfg(feature = "telegram-entities")]
#[test]
fn caption_and_action_encode_the_same_entity_constructors() {
    use grammers_tl_types::enums::MessageEntity;

    let mut caption = FormattedText::new();
    caption.push("🙂");
    caption.styled(TextStyle::Code, "id");
    caption.span(TextStyle::ExpandableBlockquote, |s| {
        s.styled(TextStyle::TextLink("tg://user?id=7".into()), "名字");
    });
    let native = caption.tl_entities().unwrap();
    let action = event(true).formatted_response(caption);
    let wire = Vec::<TextEntity>::deserialize(&action.extra["entities"]).unwrap();
    let decoded = wire
        .iter()
        .map(TextEntity::to_tl)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(native, decoded);
    assert!(
        matches!(&native[..], [MessageEntity::Code(code), MessageEntity::Blockquote(quote), MessageEntity::TextUrl(link)]
        if (code.offset, code.length) == (2, 2) && quote.collapsed && (quote.offset, quote.length) == (4, 2)
        && (link.offset, link.length) == (4, 2) && link.url == "tg://user?id=7")
    );
    let outside_tl = TextEntity {
        offset: i32::MAX as usize,
        length: 1,
        style: TextStyle::Bold,
    };
    assert!(outside_tl.to_tl().is_err());
}

#[test]
fn caption_edit_eligibility_applies_only_to_the_original_message() {
    let mut text = FormattedText::from("🙂");
    text.styled(TextStyle::Bold, "中😀");
    for outgoing in [false, true] {
        let mut source = event(outgoing);
        let mut expected = source.formatted_response(text.clone()).no_link_preview();
        source.raw = Some(json!({"tl":"fixture"}));
        assert_eq!(
            source.formatted_response(text.clone()).no_link_preview(),
            expected
        );
        if outgoing {
            expected
                .extra
                .as_object_mut()
                .unwrap()
                .remove("native_rich");
        }
        source.raw = Some(json!({"rich_editable":false}));
        assert_eq!(
            source.formatted_response(text.clone()).no_link_preview(),
            expected
        );
    }
}
