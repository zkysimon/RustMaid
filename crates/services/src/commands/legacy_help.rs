//! A deliberately small renderer for formatting used in legacy listener descriptions.
//! Only plugin metadata in command detail pages passes through here; arguments stay literal.
//! Whole-description selection: complete Telegram HTML tags first, otherwise Markdown.
use std::{borrow::Cow, sync::LazyLock};

use pagermaid_model::{FormattedText, TextStyle};
use regex::Regex;

/// Some legacy plugins HTML-escaped angle placeholders even inside Markdown code.
/// Decode exactly one layer, only in parameter/code text, never as markup.
pub(super) fn placeholder_text(s: &str) -> Cow<'_, str> {
    if s.contains("&lt;") || s.contains("&gt;") || s.contains("&amp;") {
        Cow::Owned(
            s.replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&"),
        )
    } else {
        Cow::Borrowed(s)
    }
}

pub(super) fn append_description(out: &mut FormattedText, source: &str) {
    if let Some(html) = pagermaid_model::plugin_format::help_html(source) {
        out.append(html);
        return;
    }
    // Pair exact-length delimiter runs, not substrings of malformed runs.
    // Precompute the next mate in one backwards pass: unmatched delimiters
    // cannot make long plugin descriptions repeatedly rescan the suffix.
    static RUNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`+|\*+|_+").unwrap());
    let tokens: Vec<_> = RUNS
        .find_iter(source)
        .filter_map(|m| {
            let kind = match m.as_str() {
                "`" => 0,
                "```" => 1,
                "**" => 2,
                "__" => 3,
                _ => return None,
            };
            if source[..m.start()]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                % 2
                == 1
            {
                return None;
            }
            // Do not reinterpret identifiers such as "service__request__id".
            if kind == 3
                && source[..m.start()].ends_with(char::is_alphanumeric)
                && source[m.end()..].starts_with(char::is_alphanumeric)
            {
                return None;
            }
            Some((m, kind))
        })
        .collect();
    let mut last = [None; 4];
    let mut next = vec![None; tokens.len()];
    for (i, (_, kind)) in tokens.iter().enumerate().rev() {
        next[i] = last[*kind].replace(i);
    }
    let (mut cursor, mut i) = (0, 0);
    while i < tokens.len() {
        let (start, kind) = tokens[i];
        let Some(j) = next[i] else {
            i += 1;
            continue;
        };
        let end = tokens[j].0;
        let body = &source[start.end()..end.start()];
        if body.is_empty() || (kind != 1 && body.contains('\n')) {
            i += 1;
            continue;
        }
        out.push(&source[cursor..start.start()]);
        match kind {
            0 => out.styled(TextStyle::Code, &placeholder_text(body)),
            1 => out.styled(TextStyle::Pre(String::new()), &placeholder_text(body)),
            2 => out.styled(TextStyle::Bold, body),
            _ => out.styled(TextStyle::Italic, body),
        }
        cursor = end.end();
        i = j + 1;
    }
    out.push(&source[cursor..]);
}
