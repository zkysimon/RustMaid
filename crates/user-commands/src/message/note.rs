//! Formatting for a user-authored Saved Messages note.

use std::{cmp::Reverse, ops::Range, sync::LazyLock};

use grammers_tl_types::{enums::MessageEntity, types as t};
use regex::{Captures, Regex};

use super::entities::range_mut;

// Code and link labels are opaque. Inline delimiters are paired separately so
// nesting never requires a recursive regular expression or rescanning a body.
static ATOM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?s)```(?:(?P<lang>[a-zA-Z0-9_+.#-]*)\r?\n)?(?P<pre>.+?)```|",
        r"`(?P<code>[^`\r\n]+)`|(?P<image>!)?\[(?P<label>[^\[\]\r\n]+)\]\(",
        r"(?P<url>(?:https?://|tg://|mailto:)(?:[^()\s]|\([^()\s]*\))+)\)",
    ))
    .expect("valid note atom pattern")
});
static INLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*|__|--|~~|\|\|").unwrap());

fn units(text: &str) -> i32 {
    // Telegram message lengths and entity ranges are signed 32-bit UTF-16 counts.
    text.encode_utf16().count() as i32
}

struct Span {
    bytes: Range<usize>,
    entity: MessageEntity,
}

fn note_entities(command: &str, note: &str, entities: Vec<MessageEntity>) -> Vec<Span> {
    // The router hands us the exact suffix after the matched spelling and one separator.
    // Its prefix and alias can contain any number of Unicode scalars.
    let Some(head) = command.strip_suffix(note).filter(|s| s.ends_with(' ')) else {
        return Vec::new();
    };
    if entities.is_empty() {
        return Vec::new();
    }
    let cut = units(head);
    let mut boundaries = Vec::new();
    for (byte, ch) in note.char_indices() {
        boundaries.push(Some(byte));
        if ch.len_utf16() == 2 {
            boundaries.push(None);
        }
    }
    boundaries.push(Some(note.len()));

    let mut result: Vec<_> = entities
        .into_iter()
        .filter_map(|entity| {
            let (offset, length) = (entity.offset(), entity.length());
            if offset < 0 || length <= 0 {
                return None;
            }
            let start = offset.max(cut) - cut;
            let end = offset.checked_add(length)? - cut;
            if end <= start {
                return None;
            }
            let bytes = boundaries.get(start as usize).copied().flatten()?
                ..boundaries.get(end as usize).copied().flatten()?;
            Some(Span { bytes, entity })
        })
        .collect();
    result.sort_by_key(|s| (s.bytes.start, Reverse(s.bytes.end)));
    result
}

// All ranges in the plan are UTF-8 byte ranges in the unchanged source.
// Project them into the rendered text's UTF-16 coordinates exactly once.
#[derive(Default)]
struct Markup {
    hidden: Vec<Range<usize>>,
    spans: Vec<Span>,
}

struct Ranges(Vec<Range<usize>>);

impl Ranges {
    fn new(mut ranges: Vec<Range<usize>>) -> Self {
        ranges.sort_unstable_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for r in ranges.into_iter().filter(|r| !r.is_empty()) {
            if let Some(last) = merged.last_mut().filter(|last| last.end >= r.start) {
                last.end = last.end.max(r.end);
            } else {
                merged.push(r);
            }
        }
        Self(merged)
    }

    fn overlaps(&self, r: &Range<usize>) -> bool {
        let next = self.0.partition_point(|s| s.end <= r.start);
        self.0.get(next).is_some_and(|s| s.start < r.end)
    }
}

fn atom(caps: &Captures<'_>) -> Option<Span> {
    let (body, entity) = if let Some(pre) = caps.name("pre") {
        let mut range = pre.range();
        // Drop the closing fence's line ending, retaining internal blank lines.
        let line = pre.as_str();
        let content = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        range.end = range.start + content.len();
        (
            range,
            t::MessageEntityPre {
                offset: 0,
                length: 0,
                language: caps.name("lang").map_or("", |m| m.as_str()).into(),
            }
            .into(),
        )
    } else if let Some(code) = caps.name("code") {
        (
            code.range(),
            t::MessageEntityCode {
                offset: 0,
                length: 0,
            }
            .into(),
        )
    } else {
        let label = caps.name("label")?;
        let url = caps.name("url")?.as_str();
        let link = if caps.name("image").is_some() {
            let document_id = url
                .strip_prefix("tg://emoji?id=")?
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)?;
            t::MessageEntityCustomEmoji {
                offset: 0,
                length: 0,
                document_id,
            }
            .into()
        } else {
            t::MessageEntityTextUrl {
                offset: 0,
                length: 0,
                url: url.into(),
            }
            .into()
        };
        (label.range(), link)
    };
    Some(Span {
        bytes: body,
        entity,
    })
}

impl Markup {
    fn atoms(&mut self, note: &str, originals: &mut Vec<Span>) -> Vec<Range<usize>> {
        let mut opaque = Vec::new();
        let (mut scan, mut original) = (0, 0);
        while let Some(caps) = ATOM.captures_at(note, scan) {
            let full = caps.get(0).unwrap().range();
            scan = full.end;
            let Some(span) = atom(&caps).filter(|s| !note[s.bytes.clone()].trim().is_empty())
            else {
                continue;
            };
            while originals
                .get(original)
                .is_some_and(|s| s.bytes.end <= full.start)
            {
                original += 1;
            }
            if let Some(src) = originals.get(original).filter(|s| s.bytes.start < full.end) {
                // Telegram can auto-detect the destination inside [label](url).
                let auto_url = matches!(src.entity, MessageEntity::Url(_))
                    && caps.name("url").is_some_and(|url| url.range() == src.bytes)
                    && originals
                        .get(original + 1)
                        .is_none_or(|s| s.bytes.start >= full.end);
                if !auto_url {
                    scan = if src.bytes.start <= full.start {
                        src.bytes.end
                    } else {
                        full.end.max(src.bytes.end)
                    };
                    continue;
                }
                originals[original].bytes = 0..0;
                original += 1;
            }
            self.hidden
                .extend([full.start..span.bytes.start, span.bytes.end..full.end]);
            self.spans.push(span);
            opaque.push(full);
        }
        originals.retain(|s| !s.bytes.is_empty());
        opaque
    }

    fn inline(&mut self, note: &str, region: Range<usize>, skip: &Ranges, native: &Ranges) {
        // At most one unmatched opening per delimiter kind. A crossed or
        // unclosed delimiter remains literal, without undoing complete inner spans.
        let mut open: Vec<(&str, Range<usize>)> = Vec::new();
        for token in INLINE.find_iter(&note[region.clone()]) {
            let range = region.start + token.start()..region.start + token.end();
            if skip.overlaps(&range) {
                continue;
            }
            let tag = token.as_str();
            let Some(i) = open.iter().position(|(kind, _)| *kind == tag) else {
                open.push((tag, range));
                continue;
            };
            let left = open[i].1.clone();
            open.truncate(i);
            let bytes = left.end..range.start;
            if native.overlaps(&bytes) || note[bytes.clone()].trim().is_empty() {
                continue;
            }
            let (offset, length) = (0, 0); // filled by render after all delimiters are removed
            let entity = match tag {
                "**" => t::MessageEntityBold { offset, length }.into(),
                "__" => t::MessageEntityItalic { offset, length }.into(),
                "--" => t::MessageEntityUnderline { offset, length }.into(),
                "~~" => t::MessageEntityStrike { offset, length }.into(),
                "||" => t::MessageEntitySpoiler { offset, length }.into(),
                _ => unreachable!(),
            };
            self.hidden.extend([left, range]);
            self.spans.push(Span { bytes, entity });
        }
    }

    fn render(self, note: &str) -> (String, Vec<MessageEntity>) {
        let hidden = Ranges::new(self.hidden);
        let mut ranges = hidden.0.iter().peekable();
        let mut offsets = vec![0; note.len() + 1];
        let mut text = String::with_capacity(note.len());
        let mut written = 0;
        for (byte, ch) in note.char_indices() {
            while ranges.peek().is_some_and(|s| s.end <= byte) {
                ranges.next();
            }
            offsets[byte] = written;
            if !ranges.peek().is_some_and(|s| s.start <= byte) {
                text.push(ch);
                written += ch.len_utf16() as i32;
            }
        }
        offsets[note.len()] = written;
        let mut entities: Vec<_> = self
            .spans
            .into_iter()
            .filter_map(|mut span| {
                let (offset, length) = range_mut(&mut span.entity);
                *offset = offsets[span.bytes.start];
                *length = offsets[span.bytes.end] - *offset;
                (*length > 0).then_some(span.entity)
            })
            .collect();
        entities.sort_by_key(|e| (e.offset(), Reverse(e.length())));
        (text, entities)
    }
}

struct Quote {
    bytes: Range<usize>,
    markers: Vec<Range<usize>>,
    collapsed: bool,
    has_text: bool,
}

impl Quote {
    fn finish(self, plan: &mut Markup, blocks: &mut Vec<Range<usize>>, originals: &mut &[Span]) {
        // Blocks are visited in order. Don't create a nested blockquote or
        // intersect an existing entity that extends outside this quote.
        while originals
            .first()
            .is_some_and(|s| s.bytes.end <= self.bytes.start)
        {
            *originals = &originals[1..];
        }
        let conflicts = originals
            .iter()
            .take_while(|s| s.bytes.start < self.bytes.end)
            .any(|s| {
                s.bytes.start < self.bytes.start
                    || s.bytes.end > self.bytes.end
                    || matches!(s.entity, MessageEntity::Blockquote(_))
            });
        if self.has_text && !conflicts {
            plan.hidden.extend(self.markers);
            blocks.push(self.bytes.clone());
            plan.spans.push(Span {
                bytes: self.bytes,
                entity: t::MessageEntityBlockquote {
                    collapsed: self.collapsed,
                    offset: 0,
                    length: 0,
                }
                .into(),
            });
        }
    }
}

fn quotes(
    note: &str,
    opaque: &Ranges,
    mut originals: &[Span],
    plan: &mut Markup,
) -> Vec<Range<usize>> {
    let mut blocks = Vec::new();
    let mut group: Option<Quote> = None;
    let mut byte = 0;
    for raw in note.split_inclusive('\n') {
        let start = byte;
        byte += raw.len();
        let line = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        let end = start + line.len();
        let prefix = ["**>", ">"]
            .into_iter()
            .find(|p| line.starts_with(*p))
            .map(|p| {
                (
                    p == "**>",
                    p.len() + usize::from(line[p.len()..].starts_with(' ')),
                )
            })
            .filter(|(_, width)| !opaque.overlaps(&(start..start + *width)));
        let expandable = prefix.is_some_and(|(collapsed, _)| collapsed);
        if expandable || (prefix.is_none() && group.as_ref().is_some_and(|q| !q.collapsed)) {
            if let Some(q) = group.take().filter(|q| !q.collapsed) {
                q.finish(plan, &mut blocks, &mut originals);
            }
        }
        if group.is_none() && prefix.is_none() {
            continue;
        }
        let q = group.get_or_insert_with(|| Quote {
            bytes: start..end,
            markers: Vec::new(),
            collapsed: expandable,
            has_text: false,
        });
        q.bytes.end = end;
        let body = start + prefix.map_or(0, |(_, width)| width);
        if body > start {
            q.markers.push(start..body);
        }
        let closing =
            q.collapsed && note[body..end].ends_with("||") && !opaque.overlaps(&(end - 2..end));
        let visible_end = if closing { end - 2 } else { end };
        q.has_text |= !note[body..visible_end].trim().is_empty();
        if closing {
            q.markers.push(visible_end..end);
            group
                .take()
                .unwrap()
                .finish(plan, &mut blocks, &mut originals);
        }
    }
    if let Some(q) = group.filter(|q| !q.collapsed) {
        q.finish(plan, &mut blocks, &mut originals);
    }
    blocks
}

pub(super) fn format(
    command: &str,
    note: &str,
    entities: Vec<MessageEntity>,
) -> (String, Vec<MessageEntity>) {
    let mut originals = note_entities(command, note, entities);
    let mut plan = Markup::default();
    let atoms = plan.atoms(note, &mut originals);
    let native = Ranges::new(originals.iter().map(|s| s.bytes.clone()).collect());
    let opaque = Ranges::new(atoms.into_iter().chain(native.0.iter().cloned()).collect());
    let blocks = quotes(note, &opaque, &originals, &mut plan);
    let skip = Ranges::new(
        opaque
            .0
            .into_iter()
            .chain(plan.hidden.iter().cloned())
            .collect(),
    );
    let mut start = 0;
    for end in blocks
        .into_iter()
        .flat_map(|r| [r.start, r.end])
        .chain([note.len()])
    {
        plan.inline(note, start..end, &skip, &native);
        start = end;
    }
    plan.spans.extend(originals);
    plan.render(note)
}
