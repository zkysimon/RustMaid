//! Layer 233 user accounts send `inputRichMessage` with explicit blocks.
//! TDLib marks its HTML and Markdown sources as bot-only. The input block set
//! uses section headings (1–6), and differs from the full Instant View schema.
//! <https://github.com/tdlib/td/blob/03220f6b3043c6fd7785fbf0901d63f19ad19974/td/generate/scheme/td_api.tl#L143-L162>
//! <https://github.com/tdlib/td/blob/03220f6b3043c6fd7785fbf0901d63f19ad19974/td/generate/scheme/td_api.tl#L6623-L6659>
//! Telegram Desktop's serializer shows the MTProto forms for text-only
//! quotes, empty captions, and list items.
//! <https://github.com/telegramdesktop/tdesktop/blob/0b72dc4a4081994fceb2271801152af49b5cdf64/Telegram/SourceFiles/iv/iv_rich_message_serializer.cpp#L1384-L1403>
//! <https://github.com/telegramdesktop/tdesktop/blob/0b72dc4a4081994fceb2271801152af49b5cdf64/Telegram/SourceFiles/iv/iv_rich_message_serializer.cpp#L1570-L1589>
//!
//! For edits TDLib checks the existing message is editable text, rich text
//! or a game before it accepts new text or rich content.
//! <https://github.com/tdlib/td/blob/03220f6b3043c6fd7785fbf0901d63f19ad19974/td/telegram/MessagesManager.cpp#L23714-L23747>

use std::ops::Range;

use grammers_client::tl::{
    enums::{InputRichMessage, MessageEntity, RichText},
    types,
};

mod inline;
use inline::Span;
#[cfg(test)]
mod tests;

// TDLib's defaults for rich_message_{text_length,block_count,depth}_max.
// List items and nested paragraphs count towards the block limit.
// https://github.com/tdlib/td/blob/03220f6b3043c6fd7785fbf0901d63f19ad19974/td/telegram/OptionManager.cpp#L219-L223
const MAX_CHARS: usize = 32_768;
const MAX_BLOCKS: usize = 500;
const MAX_DEPTH: usize = 16;

/// Returns a complete native alternative. Callers retain the original text
/// and UTF-16 entities for an ordinary message if conversion fails.
pub(crate) fn from_formatted(text: &str, entities: &[MessageEntity]) -> Option<InputRichMessage> {
    if text.chars().take(MAX_CHARS + 1).count() > MAX_CHARS || text.trim().is_empty() {
        return None;
    }
    let spans = inline::spans(text, entities)?;
    let rows = rows(text, &spans)?;
    let mut remaining = rows.as_slice();
    let mut budget = MAX_BLOCKS;
    let mut blocks = Vec::new();
    while let Some((row, rest)) = remaining.split_first() {
        if row.layout == Layout::Field {
            let fields = 1 + rest
                .iter()
                .take_while(|r| r.layout == Layout::Field)
                .count();
            if fields >= 2 {
                budget = budget.checked_sub(1 + fields)?;
                let mut items = Vec::with_capacity(fields);
                for field in &remaining[..fields] {
                    items.push(
                        types::PageListItemText {
                            checkbox: false,
                            checked: false,
                            text: field.rich_text(text, 2)?,
                        }
                        .into(),
                    );
                }
                blocks.push(types::PageBlockList { items }.into());
                remaining = &remaining[fields..];
                continue;
            }
        }
        budget = budget.checked_sub(1)?;
        let body = row.rich_text(text, 1)?;
        let block = match row.layout {
            Layout::Heading => types::PageBlockHeading1 { text: body }.into(),
            Layout::Pre(language) => types::PageBlockPreformatted {
                text: body,
                language: language.to_owned(),
            }
            .into(),
            Layout::Quote(collapsed) => types::PageBlockBlockquote {
                collapsed,
                text: body,
                caption: RichText::TextEmpty,
            }
            .into(),
            Layout::Paragraph | Layout::Field => types::PageBlockParagraph { text: body }.into(),
        };
        blocks.push(block);
        remaining = rest;
    }
    Some(
        types::InputRichMessage {
            rtl: false,
            // Keep Telegram's ordinary automatic URL/mention detection.
            noautolink: false,
            blocks,
            photos: None,
            documents: None,
            users: None,
        }
        .into(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout<'a> {
    Paragraph,
    Heading,
    Field,
    Pre(&'a str),
    Quote(bool),
}

struct Row<'a> {
    range: Range<usize>,
    spans: &'a [Span<'a>],
    layout: Layout<'a>,
}

impl Row<'_> {
    fn rich_text(&self, text: &str, outer_depth: usize) -> Option<RichText> {
        inline::render(
            text,
            self.range.clone(),
            self.spans,
            MAX_DEPTH - outer_depth,
        )
    }
}

/// Split only at newlines outside entities. In particular, a multiline link
/// stays one link, and a quoted plugin listing keeps all its line breaks.
fn rows<'a>(text: &str, mut spans: &'a [Span<'a>]) -> Option<Vec<Row<'a>>> {
    let line_end = |start: usize| text[start..].find('\n').map_or(text.len(), |n| start + n);
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        let mut end = line_end(start);
        let mut count = 0;
        for span in spans {
            if span.start > end {
                break;
            }
            if span.end > end {
                end = line_end(span.end);
            }
            count += 1;
        }
        let (line_spans, rest) = spans.split_at(count);
        let row = classify(text, start..end, line_spans)?;
        rows.push(row);
        if rows.len() > MAX_BLOCKS {
            return None;
        }
        if end == text.len() {
            return Some(rows);
        }
        spans = rest;
        start = end + 1;
    }
}

fn classify<'a>(text: &str, range: Range<usize>, mut spans: &'a [Span<'a>]) -> Option<Row<'a>> {
    let line = &text[range.clone()];
    let mut layout = Layout::Paragraph;
    if let Some((first, children)) = spans.split_first() {
        let whole_line = first.start == range.start && first.end == range.end;
        let explicit = match first.entity {
            MessageEntity::Blockquote(q) => Some(Layout::Quote(q.collapsed)),
            MessageEntity::Pre(pre) => Some(Layout::Pre(&pre.language)),
            MessageEntity::Code(_) if whole_line && children.is_empty() && line.contains('\n') => {
                Some(Layout::Pre(""))
            }
            _ => None,
        };
        if let Some(block) = explicit {
            if !whole_line {
                return None;
            }
            spans = children;
            layout = block;
        } else if !line.contains('\n') {
            // Consecutive labelled code values (status, health, IDs, usage)
            // become list items. Keep labels, punctuation and values verbatim.
            let field = spans.iter().any(|s| {
                if !matches!(s.entity, MessageEntity::Code(_)) || s.end != range.end {
                    return false;
                }
                let prefix = text[range.start..s.start].trim_end();
                prefix
                    .strip_suffix([':', '：'])
                    .is_some_and(|label| !label.trim().is_empty())
            });
            if field {
                layout = Layout::Field;
            } else if range.start == 0 && range.end < text.len() && is_heading(line, spans) {
                layout = Layout::Heading;
            }
        }
    }
    Some(Row {
        range,
        spans,
        layout,
    })
}

// A fully bold opening line, or a bold name followed by a code-styled
// version (the built-in status header). Inline emphasis in prose stays inline.
fn is_heading(line: &str, spans: &[Span<'_>]) -> bool {
    let Some(title) = spans
        .iter()
        .find(|s| s.start == 0 && matches!(s.entity, MessageEntity::Bold(_)))
    else {
        return false;
    };
    title.end == line.len()
        || spans.iter().any(|s| {
            matches!(s.entity, MessageEntity::Code(_))
                && s.end == line.len()
                && s.start > title.end
                && line[title.end..s.start].trim().is_empty()
        })
}
