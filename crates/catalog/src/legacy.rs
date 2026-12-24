//! Version-only historical manifests have no origin URL. Look for unambiguous SDK
//! imports and framework API names using a Rust parser, without importing a module.

use std::collections::BTreeSet;

use rustpython_parser::{
    ast::{self, Visitor},
    lexer, Mode, Parse, StringKind, Tok,
};

use crate::Dialect;

pub(crate) fn source_dialect(bytes: &[u8]) -> Option<Dialect> {
    parsed_dialect(bytes).ok().flatten()
}

/// Validate local package syntax without running the module or its imports.
pub(crate) fn parsed_dialect(bytes: &[u8]) -> anyhow::Result<Option<Dialect>> {
    let text = std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))?;
    let statements = ast::Suite::parse(text, "<local plugin>")
        .map_err(|err| anyhow::anyhow!("invalid Python plugin: {err}"))?;
    let mut evidence = Evidence::default();
    for statement in statements {
        evidence.visit_stmt(statement);
    }
    Ok(evidence.unique())
}

/// Infer the loader for already verified catalog bytes without compiling them
/// or building a recursive AST. Unknown, conflicting, or over-budget source is
/// valid input: the caller keeps the previously known loader or source default.
pub(crate) fn verified_source_dialect(bytes: &[u8]) -> Option<Dialect> {
    if bytes.len() > 512 * 1024 {
        return None;
    }
    let source =
        std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)).ok()?;
    let mut evidence = Evidence::default();
    let mut statement = Vec::new();
    let mut nesting = 0usize;
    for (count, token) in lexer::lex(source, Mode::Module).enumerate() {
        if count == 65_536 {
            return None;
        }
        let (token, _) = token.ok()?;
        match token {
            Tok::Lpar | Tok::Lsqb | Tok::Lbrace => nesting += 1,
            Tok::Rpar | Tok::Rsqb | Tok::Rbrace => nesting = nesting.checked_sub(1)?,
            _ => (),
        }
        if nesting == 0
            && matches!(
                token,
                Tok::Semi | Tok::Colon | Tok::Newline | Tok::Indent | Tok::Dedent
            )
        {
            inspect_statement(&statement, &mut evidence);
            statement.clear();
        } else {
            statement.push(token);
        }
    }
    if nesting != 0 {
        return None;
    }
    inspect_statement(&statement, &mut evidence);
    evidence.unique()
}

fn import_path(mut tokens: &[Tok]) -> (String, &[Tok]) {
    let mut path = String::new();
    while let [Tok::Name { name }, tail @ ..] = tokens {
        path.push_str(name);
        tokens = tail;
        match tokens {
            [Tok::Dot, tail @ ..] => {
                path.push('.');
                tokens = tail;
            }
            _ => break,
        }
    }
    (path, tokens)
}

fn inspect_statement(statement: &[Tok], evidence: &mut Evidence) {
    fn imports(mut fields: &[Tok], base: Option<&str>, evidence: &mut Evidence) {
        if let [Tok::Lpar, rest @ ..] = fields {
            fields = rest;
        }
        loop {
            let (name, rest) = import_path(fields);
            if name.is_empty() {
                break;
            }
            match base {
                Some(base) => evidence.reference(&format!("{base}.{name}")),
                None => evidence.reference(&name),
            }
            fields = match rest {
                [Tok::As, Tok::Name { .. }, tail @ ..] => tail,
                _ => rest,
            };
            match fields {
                [Tok::Comma, tail @ ..] => fields = tail,
                _ => break,
            }
        }
    }
    match statement {
        [Tok::Import, fields @ ..] => imports(fields, None, evidence),
        [Tok::From, fields @ ..] => {
            let (base, rest) = import_path(fields);
            if let [Tok::Import, fields @ ..] = rest {
                if !base.is_empty() {
                    evidence.reference(&base);
                    imports(fields, Some(&base), evidence);
                }
            }
        }
        _ => {
            // Only direct keywords of Telegram message methods count, never nested
            // helper calls, strings, comments or enum constants.
            let mut frames = Vec::new();
            for (i, token) in statement.iter().enumerate() {
                match token {
                    Tok::Lpar => {
                        let direct = i >= 3
                            && !(i >= 4 && matches!(statement[i - 4], Tok::Dot))
                            && matches!(&statement[i-3..i],
                                [Tok::Name { name: receiver }, Tok::Dot, Tok::Name { name: method }]
                                if message_format_call(receiver, method));
                        frames.push(direct);
                    }
                    Tok::Lsqb | Tok::Lbrace => frames.push(false),
                    Tok::Rpar | Tok::Rsqb | Tok::Rbrace => {
                        frames.pop();
                    }
                    Tok::Name { name }
                        if name == "parse_mode"
                            && frames.last() == Some(&true)
                            && i > 0
                            && matches!(statement[i - 1], Tok::Comma | Tok::Lpar) =>
                    {
                        if let [Tok::Equal, Tok::String {
                            value,
                            kind: StringKind::String | StringKind::RawString | StringKind::Unicode,
                            ..
                        }, Tok::Comma | Tok::Rpar, ..] = &statement[i + 1..]
                        {
                            evidence.text_mode |= modify_mode(value);
                        }
                    }
                    _ => {}
                }
            }
            for window in statement.windows(3) {
                if let [Tok::Name { name: from }, Tok::Dot, Tok::Name { name: prop }] = window {
                    evidence.attribute(from, prop);
                }
            }
        }
    }
}

fn message_format_call(receiver: &str, method: &str) -> bool {
    matches!(receiver, "message" | "msg" | "event" | "context")
        && matches!(method, "edit" | "reply" | "respond")
}

fn modify_mode(value: &str) -> bool {
    ["html", "md", "markdown"]
        .iter()
        .any(|s| value.eq_ignore_ascii_case(s))
}

#[derive(Default)]
struct Evidence {
    sdk: BTreeSet<Dialect>,
    api: BTreeSet<Dialect>,
    text_mode: bool,
}

impl Evidence {
    fn unique(&self) -> Option<Dialect> {
        [&self.sdk, &self.api]
            .into_iter()
            .find(|candidates| candidates.len() == 1)
            .and_then(|candidates| candidates.first().copied())
            .or_else(|| {
                (self.text_mode && self.sdk.is_empty() && self.api.is_empty())
                    .then_some(Dialect::Modify)
            })
    }

    fn reference(&mut self, name: &str) {
        match name.split('.').next() {
            Some("pyrogram") => {
                self.sdk.insert(Dialect::Pyro);
            }
            Some("telethon") => {
                self.sdk.insert(Dialect::Modify);
            }
            _ => (),
        }
        match name {
            "pagermaid.listener.raw_listener" => {
                self.api.insert(Dialect::Pyro);
            }
            "pagermaid.listener.config"
            | "pagermaid.utils.obtain_message"
            | "pagermaid.utils.attach_log"
            | "pagermaid.modules.prune.selfprune" => {
                self.api.insert(Dialect::Modify);
            }
            _ => (),
        }
    }
    fn attribute(&mut self, receiver: &str, attr: &str) {
        let choice = match (receiver, attr) {
            ("bot", "on") => Some(Dialect::Modify),
            ("bot", "on_message" | "on_edited_message" | "on_raw_update") => Some(Dialect::Pyro),
            (
                "context" | "event" | "msg" | "message",
                "get_reply_message" | "chat_id" | "raw_text" | "pattern_match" | "respond",
            ) => Some(Dialect::Modify),
            (
                "msg" | "message" | "event" | "context",
                "reply_to_message" | "from_user" | "reply_text" | "sender_chat",
            ) => Some(Dialect::Pyro),
            _ => None,
        };
        self.api.extend(choice);
    }
}

impl Visitor for Evidence {
    fn visit_stmt_import(&mut self, node: ast::StmtImport) {
        for alias in node.names {
            self.reference(alias.name.as_str());
        }
    }

    fn visit_stmt_import_from(&mut self, node: ast::StmtImportFrom) {
        if node.level.is_some_and(|level| level.to_u32() != 0) {
            return;
        }
        if let Some(module) = node.module {
            for alias in node.names {
                self.reference(&format!("{module}.{}", alias.name));
            }
        }
    }

    fn visit_expr_call(&mut self, node: ast::ExprCall) {
        if let ast::Expr::Attribute(method) = node.func.as_ref() {
            if let ast::Expr::Name(receiver) = method.value.as_ref() {
                if message_format_call(receiver.id.as_str(), method.attr.as_str()) {
                    self.text_mode |= node.keywords.iter().any(|kw| {
                        kw.arg.as_ref().is_some_and(|k| k.as_str() == "parse_mode")
                            && matches!(&kw.value, ast::Expr::Constant(c)
                                if matches!(&c.value, ast::Constant::Str(s) if modify_mode(s)))
                    });
                }
            }
        }
        self.generic_visit_expr_call(node);
    }

    fn visit_expr_attribute(&mut self, node: ast::ExprAttribute) {
        if let ast::Expr::Name(receiver) = node.value.as_ref() {
            self.attribute(receiver.id.as_str(), node.attr.as_str());
        }
        self.generic_visit_expr_attribute(node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_inspection_is_bounded_and_never_guesses_from_comments_or_strings() {
        let cases: &[(&[u8], Option<Dialect>)] = &[
            (
                b"from telethon import events as ev\n# import pyrogram\nraise Exception()",
                Some(Dialect::Modify),
            ),
            (
                b"import os, pyrogram as p\ntext = 'from telethon import events'\n",
                Some(Dialect::Pyro),
            ),
            (
                b"if enabled:\n from pagermaid.utils import (obtain_message, attach_log)\n",
                Some(Dialect::Modify),
            ),
            (b"await message.reply_text('x')\n", Some(Dialect::Pyro)),
            (b"import telethon; import pyrogram\n", None),
            (b"from .telethon import events\n", None),
            (b"import telethon\n(", None),
            (b"\xff", None),
        ];
        for (source, dialect) in cases {
            assert_eq!(verified_source_dialect(source), *dialect);
        }
        let mut large = b"import telethon\n".to_vec();
        large.resize(512 * 1024 + 1, b' ');
        assert_eq!(verified_source_dialect(&large), None);
        let mut dense = b"import telethon\n".to_vec();
        dense.extend(b"pass;".repeat(33_000));
        assert_eq!(verified_source_dialect(&dense), None);
    }

    #[test]
    fn string_parse_mode_is_only_weak_direct_message_call_evidence() {
        for (source, want) in [
            (
                "message.edit(encode(x), parse_mode='HTML')",
                Some(Dialect::Modify),
            ),
            (
                "import pyrogram; msg.edit(x, parse_mode='html')",
                Some(Dialect::Pyro),
            ),
            ("message.edit(encode(x, parse_mode='html'))", None),
            ("other.message.edit(x, parse_mode='html')", None),
            ("message.edit(x, parse_mode=ParseMode.HTML)", None),
            ("message.edit(x, parse_mode='html' + suffix)", None),
        ] {
            for detector in [verified_source_dialect, source_dialect] {
                assert_eq!(detector(source.as_bytes()), want, "{source}");
            }
        }
    }

    #[test]
    fn native_imports_take_precedence_over_weak_signals_and_text() {
        assert_eq!(source_dialect(b"'import pyrogram'\n# from pyrogram import Client\nif True:\n import telethon.events as ev\n"), Some(Dialect::Modify));
        assert_eq!(
            source_dialect(b"from .telethon import events\n# import pyrogram"),
            None
        );
        assert_eq!(
            source_dialect(b"from pyrogram import filters\nx = event.chat_id\n"),
            Some(Dialect::Pyro)
        );
    }
}
