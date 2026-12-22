use pagermaid_model::{Action, TextEntity, TextStyle};

/// Read offsets from the outgoing action in Telegram's UTF-16 coordinate system.
pub fn assert_spans(action: &Action, expected: &[(TextStyle, &str)]) {
    let utf16: Vec<_> = action.text.encode_utf16().collect();
    let entities: Vec<TextEntity> =
        serde_json::from_value(action.extra["entities"].clone()).expect("formatting entities");
    assert_eq!(entities.len(), expected.len(), "{}", action.text);
    for (entity, (style, fragment)) in entities.iter().zip(expected) {
        assert_eq!(&entity.style, style);
        let range = entity.offset..entity.offset + entity.length;
        assert_eq!(String::from_utf16(&utf16[range]).unwrap(), *fragment);
    }
}
