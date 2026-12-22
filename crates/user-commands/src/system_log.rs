use anyhow::{ensure, Result};
use pagermaid_model::Event;
use pagermaid_services::i18n::Catalog;

use crate::{plugin_document::send_document, Command, Host};

/// A verified log destination is tied to its original owner message and account transport.
pub struct LogChat<'a> {
    event: &'a Event,
    host: &'a dyn Host,
}

impl<'a> LogChat<'a> {
    pub async fn from_command(
        event: &'a Event,
        host: &'a dyn Host,
        setting: Option<&str>,
    ) -> Result<Self> {
        let cmd = Command {
            event,
            host,
            modify: false,
            lang: Default::default(),
        };
        ensure!(
            cmd.owner()
                && cmd.self_id() == Some(event.sender_id)
                && event.sender_id > 0
                && event.id > 0
                && !cmd.has_subdialog()?,
            "send_log requires the original account owner message"
        );
        if cmd.self_id() != Some(event.chat_id) {
            let setting = setting.map(str::trim).unwrap_or_default();
            let matches = match setting {
                "" | "me" | "self" => false,
                target => match target.parse::<i64>() {
                    Ok(id) => id != 0 && id == event.chat_id,
                    Err(_) => cmd.target(target).await?.id == event.chat_id,
                },
            };
            ensure!(
                matches,
                "send_log requires Saved Messages or the enabled log chat"
            );
        }
        Ok(Self { event, host })
    }

    pub async fn send(self, records: &str, language: &Catalog) -> Result<()> {
        let public = public_log(records);
        if public.is_empty() {
            self.host
                .invoke(
                    self.event.response(
                        language.text("send_log_not_found", "The log file does not exist."),
                    ),
                )
                .await?;
            return Ok(());
        }
        send_document(
            self.event,
            self.host,
            "pagermaid.log.txt",
            "text/plain",
            public.as_bytes(),
            language.text("send_log_caption", "Log file of RustMaid."),
            "send_log",
        )
        .await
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
