//! Detect complete, visible Telegram formatting, not just angle brackets.
//! Listener metadata is display copy: never generate links, mentions or embeds.
use std::sync::LazyLock;

use crate::{FormattedText, TextStyle};
use regex::Regex;
use url::Url;

struct Frame<'a> {
    name: &'a str,
    style: TextStyle,
    text: FormattedText,
}

fn style(name: &str) -> Option<TextStyle> {
    Some(match name {
        "b" | "strong" => TextStyle::Bold,
        "i" | "em" => TextStyle::Italic,
        "u" | "ins" => TextStyle::Underline,
        "s" | "strike" | "del" => TextStyle::Strikethrough,
        "tg-spoiler" | "spoiler" => TextStyle::Spoiler,
        "code" => TextStyle::Code,
        "pre" => TextStyle::Pre(String::new()),
        "blockquote" => TextStyle::Blockquote,
        _ => return None,
    })
}

// Only unambiguous, attribute-free display tags are accepted (plus the
// standard expandable quote and spoiler class). Unknown tags remain text.
/// Native help may style a link's visible label but cannot create a hidden link.
pub fn help_html(source: &str) -> Option<FormattedText> {
    parse(source, false).map(|(formatted, _)| formatted)
}

/// Sanitized markup for the pinned Pyro and Modify HTML parsers.
pub fn auto_html(source: &str) -> Option<String> {
    parse(source, true).map(|(_, sdk)| sdk)
}

fn decode(source: &str) -> String {
    static ENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"&(?:lt|gt|amp|quot|apos|#(?:[0-9]{1,7}|[xX][a-fA-F0-9]{1,6}));").unwrap()
    });
    ENT.replace_all(source, |c: &regex::Captures| {
        let s = &c[0][1..c[0].len() - 1];
        match s {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let s = &s[1..];
                let n = if let Some(hex) = s.strip_prefix('x').or_else(|| s.strip_prefix('X')) {
                    u32::from_str_radix(hex, 16)
                } else {
                    s.parse()
                };
                if let Some(ch) = n.ok().and_then(char::from_u32).filter(|c| !c.is_control()) {
                    ch
                } else {
                    return c[0].to_owned();
                }
            }
        }
        .to_string()
    })
    .into_owned()
}
fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn link(tag: &str) -> Option<TextStyle> {
    static A: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)^a\s+href\s*=\s*(?:"([^"]+)"|'([^']+)')$"#).unwrap());
    let m = A.captures(tag)?;
    let raw = decode(m.get(1).or(m.get(2))?.as_str());
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let url = Url::parse(&raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(TextStyle::TextLink(raw))
}

fn parse(source: &str, links: bool) -> Option<(FormattedText, String)> {
    if !source.contains('<') || source.len() > 65536 {
        return None;
    }
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<!--.*?(?:-->|$)|`+|<(/?[a-z][a-z0-9-]*)(?:\s+(?:[^<>"']|"[^"]*"|'[^']*')*)?\s*/?>"#).unwrap()
    });
    static URLS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)(?:https?://|tg://)[^\s`"']+"#).unwrap());
    let mut urls = URLS.find_iter(source).peekable();
    let mut spans = Vec::new();
    let mut code = None;
    for m in TOKEN.find_iter(source) {
        if m.as_str().starts_with('`')
            && source[..m.start()]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                % 2
                == 0
        {
            match code {
                Some((start, n)) if m.len() == n => {
                    spans.push(start..m.end());
                    code = None;
                }
                None => code = Some((m.start(), m.len())),
                _ => {}
            }
        }
    }
    let mut protected = spans.into_iter().peekable();
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut root = FormattedText::new();
    let mut sdk = String::new();
    let (mut cursor, mut formatted) = (0, false);
    for m in TOKEN.find_iter(source) {
        while protected.peek().is_some_and(|r| r.end <= m.start()) {
            protected.next();
        }
        let token = m.as_str();
        if !token.starts_with('<')
            || token.starts_with("<!--")
            || protected.peek().is_some_and(|r| r.contains(&m.start()))
            || source[..m.start()]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                % 2
                != 0
        {
            continue;
        }
        let tag = token[1..token.len() - 1].trim_end();
        let closing = tag.starts_with('/');
        let bare = tag.trim_start_matches('/');
        let lower = bare.to_ascii_lowercase();
        while urls.peek().is_some_and(|r| r.end() <= m.start()) {
            urls.next();
        }
        if urls.peek().is_some_and(|r| r.start() < m.start()) {
            if closing
                && stack
                    .last()
                    .is_some_and(|p| p.name.eq_ignore_ascii_case(bare))
            {
                // A rendered tag can end immediately after a literal URL.
                urls.next();
            } else {
                continue;
            }
        }
        let (tag_name, kind) = match lower.as_str() {
            "blockquote expandable" if !closing => {
                ("blockquote", Some(TextStyle::ExpandableBlockquote))
            }
            "span class=\"tg-spoiler\"" | "span class='tg-spoiler'" if !closing => {
                ("span", Some(TextStyle::Spoiler))
            }
            "span" if closing => ("span", Some(TextStyle::Spoiler)),
            "a" if closing => ("a", Some(TextStyle::TextLink(String::new()))),
            other if other.starts_with("a ") || other.starts_with("a\t") => ("a", link(bare)),
            other => (other, style(other)),
        };
        let newline = matches!(lower.as_str(), "br" | "br/" | "br /") && !closing;
        if kind.is_none() && !newline {
            continue;
        }
        if let Some(p) = stack.last() {
            if matches!(p.style, TextStyle::Code | TextStyle::Pre(_))
                && !(closing && p.name.eq_ignore_ascii_case(tag_name))
            {
                continue;
            }
            // Telegram does not allow nested code/pre entities.
            if matches!(kind, Some(TextStyle::Code | TextStyle::Pre(_))) && !closing {
                return None;
            }
        }
        let out = stack.last_mut().map_or(&mut root, |p| &mut p.text);
        let gap = decode(&source[cursor..m.start()]);
        out.push(&gap);
        sdk.push_str(&escaped(&gap));
        cursor = m.end();
        if newline {
            out.push("\n");
            sdk.push('\n');
            formatted = true;
        } else if closing {
            let p = stack.pop()?;
            if !p.name.eq_ignore_ascii_case(tag_name) {
                return None;
            }
            formatted |= !p.text.as_str().is_empty();
            sdk.push_str(if p.name.eq_ignore_ascii_case("span") {
                "</tg-spoiler>"
            } else {
                token
            });
            let out = stack.last_mut().map_or(&mut root, |p| &mut p.text);
            if !links && matches!(p.style, TextStyle::TextLink(_)) {
                out.append(p.text)
            } else {
                out.span(p.style, |out| out.append(p.text))
            };
        } else {
            if stack.len() >= 12 {
                return None;
            }
            match &kind {
                Some(TextStyle::TextLink(url)) => {
                    sdk.push_str("<a href=\"");
                    sdk.push_str(&escaped(url));
                    sdk.push_str("\">");
                }
                Some(TextStyle::Spoiler) if tag_name == "span" => sdk.push_str("<tg-spoiler>"),
                _ => sdk.push_str(token),
            }
            stack.push(Frame {
                name: bare.split_ascii_whitespace().next()?,
                style: kind?,
                text: FormattedText::new(),
            });
        }
    }
    if !formatted || !stack.is_empty() {
        return None;
    }
    let tail = decode(&source[cursor..]);
    root.push(&tail);
    sdk.push_str(&escaped(&tail));
    Some((root, sdk))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;
    use serde_json::json;
    #[test]
    fn requires_real_complete_markup() {
        for s in [
            "**md** <key>",
            "<密钥>",
            "<b>",
            "<b>oops</i>",
            "`<b>x</b>`",
            "&lt;b&gt;hi&lt;/b&gt;",
            "<!-- <b>x</b> -->",
            "https://example.org/<b>foo</b>",
            r"\<b>hello\</b>",
            r#"<x title="<b>x</b>">"#,
            "<a href='tg://user?id=42'>x</a>",
            "<a href='https://u:p@example.org/'>x</a>",
            "<b></b>",
        ] {
            assert!(auto_html(s).is_none(), "{s}");
        }
    }
    #[test]
    fn pure_html_only_and_literal_gaps() {
        let s = "🚀 <STRONG>a<i>😀</i></STRONG> **md** <key> &amp; `<b>x</b>` <br/> <span class='tg-spoiler'>y</span>";
        let parsed = help_html(s).unwrap();
        assert_eq!(parsed.as_str(), "🚀 a😀 **md** <key> & `<b>x</b>` \n y");
        let e: Event = serde_json::from_value(json!({"id":1,"chat_id":1,"text":""})).unwrap();
        let entities = &e.formatted_response(parsed).extra["entities"];
        assert_eq!(entities[0], json!({"type":"bold","offset":3,"length":3}));
        assert_eq!(entities[1], json!({"type":"italic","offset":4,"length":2}));
        assert_eq!(entities[2]["type"], "spoiler");
        let wire = auto_html(s).unwrap();
        assert!(wire.contains("**md** &lt;key&gt; &amp; `&lt;b&gt;x&lt;/b&gt;` \n <tg-spoiler>"));
        assert_eq!(
            auto_html("<b>https://example.org</b><u>x</u>").unwrap(),
            "<b>https://example.org</b><u>x</u>"
        );
        assert_eq!(
            auto_html("<a href='https://example.org/x?a=1&amp;b=2'>link</a><b>y</b>").unwrap(),
            "<a href=\"https://example.org/x?a=1&amp;b=2\">link</a><b>y</b>"
        );
        let help = help_html("<a href='https://example.org/x'>link</a>").unwrap();
        assert!(e.formatted_response(help).extra.get("entities").is_none());
    }
}
