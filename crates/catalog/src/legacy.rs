//! Version-only historical manifests have no origin URL. Look for unambiguous SDK
//! imports and framework API names using a Rust parser, without importing a module.

use std::collections::BTreeSet;

use rustpython_parser::{
    ast::{self, Visitor},
    Parse,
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
    for candidates in [&evidence.sdk, &evidence.api] {
        if candidates.len() == 1 {
            return Ok(candidates.first().copied());
        }
    }
    Ok(None)
}

#[derive(Default)]
struct Evidence {
    sdk: BTreeSet<Dialect>,
    api: BTreeSet<Dialect>,
}

impl Evidence {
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

    fn visit_expr_attribute(&mut self, node: ast::ExprAttribute) {
        if let ast::Expr::Name(receiver) = node.value.as_ref() {
            let choice = match (receiver.id.as_str(), node.attr.as_str()) {
                ("bot", "on") => Some(Dialect::Modify),
                ("bot", "on_message" | "on_edited_message" | "on_raw_update") => {
                    Some(Dialect::Pyro)
                }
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
        self.generic_visit_expr_attribute(node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
