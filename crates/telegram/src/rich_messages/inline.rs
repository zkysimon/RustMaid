use std::{cmp::Reverse, ops::Range};

use grammers_client::tl::{
    enums::{MessageEntity, RichText},
    types,
};

pub(super) struct Span<'a> {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) entity: &'a MessageEntity,
}

pub(super) fn spans<'a>(text: &str, entities: &'a [MessageEntity]) -> Option<Vec<Span<'a>>> {
    if entities.is_empty() {
        return Some(Vec::new());
    }
    // A low surrogate has no UTF-8 boundary. Keep its slot so subsequent
    // UTF-16 offsets (including the end of the string) remain addressable.
    let mut boundaries = Vec::new();
    for (byte, ch) in text.char_indices() {
        boundaries.push(Some(byte));
        if ch.len_utf16() == 2 {
            boundaries.push(None);
        }
    }
    boundaries.push(Some(text.len()));
    let byte_at = |unit: i32| {
        boundaries
            .get(usize::try_from(unit).ok()?)
            .copied()
            .flatten()
    };
    let mut spans = Vec::with_capacity(entities.len());
    for entity in entities {
        // The TL string encoding has a three-byte length field. Displayed
        // text is already bounded; a link target or language comes separately.
        let metadata = match entity {
            MessageEntity::TextUrl(link) => link.url.as_str(),
            MessageEntity::Pre(pre) => pre.language.as_str(),
            _ => "",
        };
        if metadata.len() > 0x00ff_ffff {
            return None;
        }
        let start = byte_at(entity.offset())?;
        let mut end = byte_at(entity.offset().checked_add(entity.length())?)?;
        if start >= end {
            return None;
        }
        // An entity may include its final line terminator. Use that terminator
        // as the inter-block break when another line immediately follows it.
        if matches!(entity, MessageEntity::Pre(_) | MessageEntity::Blockquote(_))
            && end < text.len()
            && text.as_bytes()[end - 1] == b'\n'
            && text.as_bytes()[end] != b'\n'
        {
            end -= 1;
            if start == end {
                return None;
            }
        }
        spans.push(Span { start, end, entity });
    }
    // Coextensive block entities contain the inline styles. Preserve the
    // input ordering of other coextensive styles.
    spans.sort_by_key(|s| {
        let block = matches!(
            s.entity,
            MessageEntity::Pre(_) | MessageEntity::Blockquote(_)
        );
        (s.start, Reverse(s.end), !block)
    });
    Some(spans)
}

fn plain(text: &str) -> RichText {
    if text.is_empty() {
        RichText::TextEmpty
    } else {
        types::TextPlain {
            text: text.to_owned(),
        }
        .into()
    }
}

/// Each recursive call emits one TL node, including concatenations. The
/// caller reserves depth for its enclosing page block(s) and list item.
pub(super) fn render(
    text: &str,
    range: Range<usize>,
    mut spans: &[Span<'_>],
    depth: usize,
) -> Option<RichText> {
    if depth == 0 {
        return None;
    }
    let Some((first, children)) = spans.split_first() else {
        return Some(plain(&text[range]));
    };
    if first.start == range.start && first.end == range.end {
        if is_link(first.entity) && children.iter().any(|s| is_link(s.entity)) {
            return None;
        }
        let literal = &text[range.clone()];
        let child = render(text, range, children, depth - 1)?;
        return styled(first.entity, child, literal);
    }
    let mut texts = Vec::new();
    let mut cursor = range.start;
    while let Some(span) = spans.first() {
        if span.start < cursor || span.end > range.end {
            return None;
        }
        if cursor < span.start {
            texts.push(plain(&text[cursor..span.start]));
        }
        // All descendants have their start before the end of this entity.
        // A crossing range is rejected by the same bounds check in its child.
        let count = spans.partition_point(|s| s.start < span.end);
        let (subtree, rest) = spans.split_at(count);
        texts.push(render(text, span.start..span.end, subtree, depth - 1)?);
        cursor = span.end;
        spans = rest;
    }
    if cursor < range.end {
        texts.push(plain(&text[cursor..range.end]));
    }
    Some(types::TextConcat { texts }.into())
}

fn is_link(entity: &MessageEntity) -> bool {
    matches!(
        entity,
        MessageEntity::TextUrl(_)
            | MessageEntity::Url(_)
            | MessageEntity::Email(_)
            | MessageEntity::Phone(_)
    )
}

fn styled(entity: &MessageEntity, text: RichText, literal: &str) -> Option<RichText> {
    Some(match entity {
        MessageEntity::Bold(_) => types::TextBold { text }.into(),
        MessageEntity::Italic(_) => types::TextItalic { text }.into(),
        MessageEntity::Underline(_) => types::TextUnderline { text }.into(),
        MessageEntity::Strike(_) => types::TextStrike { text }.into(),
        MessageEntity::Spoiler(_) => types::TextSpoiler { text }.into(),
        MessageEntity::Code(_) => types::TextFixed { text }.into(),
        MessageEntity::TextUrl(link) if !link.url.trim().is_empty() => {
            if let Some(email) = link.url.strip_prefix("mailto:") {
                if email.is_empty() {
                    return None;
                }
                types::TextEmail {
                    text,
                    email: email.to_owned(),
                }
                .into()
            } else if let Some(phone) = link.url.strip_prefix("tel:") {
                if phone.is_empty() {
                    return None;
                }
                types::TextPhone {
                    text,
                    phone: phone.to_owned(),
                }
                .into()
            } else {
                types::TextUrl {
                    text,
                    url: link.url.clone(),
                    webpage_id: 0,
                }
                .into()
            }
        }
        // Automatic rich-text constructors are output-only. When the literal
        // is an absolute URL its explicit link target can be preserved exactly.
        MessageEntity::Url(_)
            if literal.starts_with("https://") || literal.starts_with("http://") =>
        {
            types::TextUrl {
                text,
                url: literal.to_owned(),
                webpage_id: 0,
            }
            .into()
        }
        MessageEntity::Email(_) => types::TextEmail {
            text,
            email: literal.to_owned(),
        }
        .into(),
        MessageEntity::Phone(_) => types::TextPhone {
            text,
            phone: literal.to_owned(),
        }
        .into(),
        MessageEntity::FormattedDate(date) => types::TextDate {
            relative: date.relative,
            short_time: date.short_time,
            long_time: date.long_time,
            short_date: date.short_date,
            long_date: date.long_date,
            day_of_week: date.day_of_week,
            text,
            date: date.date,
        }
        .into(),
        // Includes ID mentions and custom emoji whose InputUser/InputDocument
        // references are unavailable, and block entities inside inline text.
        _ => return None,
    })
}
