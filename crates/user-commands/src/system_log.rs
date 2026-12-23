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
        if public.is_empty() {
            return Ok(PreparedLog {
                chat: self,
                document: None,
                missing: language
                    .text("send_log_not_found", "The log file does not exist.")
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

// Arbitrary plugin, SDK and exception text may contain credentials even without a
// recognizable prefix. Only complete, fixed lifecycle records are fit for export.
fn public_log(entries: &str) -> String {
    let mut text = String::new();
    for line in entries.lines() {
        let Some((time, message)) = line.strip_prefix('[').and_then(|s| s.split_once("] ")) else {
            continue;
        };
        if time.is_empty() || time.len() > 10 || !time.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if matches!(
            message,
            "Account authorized; plugin dispatcher ready"
                | "Restarting account, plugins and Web interface"
                | "Legacy worker restarted; previous requests were not replayed"
                | "Restart confirmation is pending"
        ) {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}
