use anyhow::{ensure, Result};
use pagermaid_model::Event;
use pagermaid_services::i18n::Catalog;

use crate::{
    plugin_document::{prepare_document, PreparedDocument},
    Command, Host,
};

/// A verified Saved Messages command tied to its original account transport.
pub struct LogChat<'a> {
    event: &'a Event,
    host: &'a dyn Host,
}

impl<'a> LogChat<'a> {
    pub fn from_command(event: &'a Event, host: &'a dyn Host) -> Result<Self> {
        let cmd = Command {
            event,
            host,
            lang: Default::default(),
        };
        ensure!(
            pagermaid_services::accepts_builtin_event(event)
                && cmd.owner()
                && cmd.self_id() == Some(event.sender_id)
                && event.chat_id == event.sender_id
                && event.sender_id > 0
                && event.id > 0
                && !cmd.has_subdialog()?,
            "send_log requires the account owner's message in Saved Messages"
        );
        Ok(Self { event, host })
    }

    pub async fn send(self, records: &str, language: &Catalog) -> Result<()> {
        self.prepare(records, language).await?.finish().await
    }

    /// Filter the records and upload parts, but do not send the visible
    /// document or delete/edit the triggering command until finish().
    pub async fn prepare(self, records: &str, language: &Catalog) -> Result<PreparedLog<'a>> {
        let public = public_log(records);
        if public.trim().is_empty() {
            return Ok(PreparedLog {
                chat: self,
                document: None,
                missing: language
                    .text("send_log_not_found", "No log entries found.")
                    .to_owned(),
            });
        }
        let document = prepare_document(
            self.event,
            self.host,
            "pagermaid.log.txt",
            "text/plain",
            public.as_bytes(),
            language.text("send_log_caption", "Log file of RustMaid."),
            "send_log",
        )
        .await?;
        Ok(PreparedLog {
            chat: self,
            document: Some(document),
            missing: String::new(),
        })
    }
}

/// Opaque receipt tied to the original authorized LogChat.
pub struct PreparedLog<'a> {
    chat: LogChat<'a>,
    document: Option<PreparedDocument<'a>>,
    missing: String,
}

impl PreparedLog<'_> {
    pub async fn finish(self) -> Result<()> {
        if let Some(document) = self.document {
            document.finish().await
        } else {
            self.chat
                .host
                .invoke(self.chat.event.response(self.missing))
                .await?;
            Ok(())
        }
    }
}

// Keep tracebacks and plugin diagnostics. Mask common credential assignments
// without assuming that log messages follow one particular timestamp format.
fn public_log(entries: &str) -> String {
    static SECRET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?im)(\b(?:api_hash|string_session|session_string|auth_key|password|passwd|authorization|(?:bot_|access_|web_)?token|api_key|web_secret|secret_key|secret)\b["']?[ \t]*[:=][ \t]*)[^\r\n]+"#).unwrap()
    });
    SECRET.replace_all(entries, "$1[redacted]").into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn errors_and_tracebacks_survive_export() {
        let text = super::public_log(
            "[2] plugin failed: token=synthetic\n  File p.py\nValueError: wrong value\n",
        );
        assert_eq!(
            text,
            "[2] plugin failed: token=[redacted]\n  File p.py\nValueError: wrong value\n"
        );
    }
}
