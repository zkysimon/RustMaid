//! Account and conversation commands on the application's single managed transport.

mod account;
mod avoid;
mod backup;
mod identity;
mod media;
mod message;
mod peer;
mod plugin_document;
mod progress;
mod prune;
mod rpc;
mod status;
mod system_log;

use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use pagermaid_services::i18n::Catalog;
use serde_json::{json, Value};

pub use avoid::{is_local_operation, local_operation};
pub use backup::{
    backup_file_reply, confirm_backup_command, confirm_update_command, original_saved_execution,
    original_saved_text,
};
pub use message::{complete_restart_receipt, complete_saved_restart, RestartBody, RestartDialog};
pub use message::{complete_update_receipt, verify_update_notice, UpdateDisposition};
pub use peer::{sudo_peer_label, sudo_reply_target};
pub use plugin_document::{
    is_package_component, original_package_reply, package_document_stem, read_backup_document,
    read_package_document, read_plugin_document, send_backup_document, send_package_document,
    send_plugin_document, send_titled_package_document,
};
pub use system_log::LogChat;

pub async fn send_command_output(event: &Event, host: &dyn Host, text: &str) -> Result<()> {
    plugin_document::send_document(
        event,
        host,
        "output.log",
        "text/plain",
        text.as_bytes(),
        "",
        "system.output",
    )
    .await
}

pub const PLUGIN: &str = "@pagermaid-account";

const COMMANDS: &[(&str, &str, &str, bool)] = &[
    (
        "stats",
        "Show dialog counts by conversation type.",
        "",
        false,
    ),
    (
        "connection",
        "Show the connected and nearest Telegram data centers.",
        "",
        false,
    ),
    (
        "pingdc",
        "Measure Telegram RPC latency to each advertised data center.",
        "",
        false,
    ),
    (
        "username",
        "Set or clear your public username.",
        "[username]",
        false,
    ),
    (
        "name",
        "Update your first and last name.",
        "<first name> [last name]",
        false,
    ),
    ("bio", "Set or clear your biography.", "[text]", false),
    (
        "pfp",
        "Use a replied-to image as your profile photo.",
        "",
        false,
    ),
    (
        "rmpfp",
        "Remove selected account profile photos.",
        "[count | all]",
        false,
    ),
    (
        "profile",
        "Show a profile by username, ID or reply. With no target, show your own profile.",
        "[username | ID]",
        false,
    ),
    (
        "block",
        "Block a user by username, ID or reply. In a private chat the other user is the default.",
        "[username | ID]",
        true,
    ),
    (
        "unblock",
        "Unblock a user by username, ID or reply. In a private chat the other user is the default.",
        "[username | ID]",
        true,
    ),
    (
        "log",
        "Send text or forward a reply to the configured log chat and remove the command.",
        "[text]",
        false,
    ),
    (
        "uslog",
        "Send text or forward a reply to the configured log chat.",
        "[text]",
        false,
    ),
    (
        "re",
        "Forward a replied-to message in its topic.",
        "[count]",
        false,
    ),
    (
        "del",
        "Delete the command and optionally its replied-to message.",
        "",
        true,
    ),
    (
        "prune",
        "Delete messages in the replied-to range within this topic.",
        "",
        true,
    ),
    (
        "selfprune",
        "Delete your recent messages. Give a count or reply to the first message in the range.",
        "[count]",
        true,
    ),
    (
        "yourprune",
        "Delete recent messages by the replied-to sender.",
        "<count>",
        true,
    ),
    (
        "ghost",
        "Manage automatic read acknowledgements for this chat.",
        "<true | false | status>",
        false,
    ),
    (
        "deny",
        "Manage automatic removal of incoming messages from this chat.",
        "<true | false | status>",
        true,
    ),
];

pub fn registrations() -> Vec<Value> {
    registrations_for(&Catalog::default())
}

pub fn registrations_for(language: &Catalog) -> Vec<Value> {
    let mut rows: Vec<_> = COMMANDS
        .iter()
        .map(|&(name, description, parameters, admin)| {
            let stem = match name {
                "selfprune" => "sp",
                "yourprune" => "yp",
                name => name,
            };
            let description = language.text(&format!("{stem}_des"), description);
            let parameters = match name {
                "profile" | "block" | "unblock" => {
                    language.text("user_target_parameters", parameters).to_owned()
                }
                "log" | "uslog" => language.text("log_parameters", parameters).to_owned(),
                "selfprune" | "yourprune" | "re" | "username" | "name" | "bio" => language
                    .text(&format!("{name}_parameters"), parameters)
                    .to_owned(),
                "rmpfp" if language.is_configured() => {
                    format!("[{} | all]", language.text("int", "count"))
                }
                _ => parameters.to_owned(),
            };
            let status = status::is_status(name);
            json!({
                "plugin": PLUGIN, "handler": name, "dialect": "pm", "command": name,
                "kind": if status { "messages" } else { "message" }, "sudo": status, "builtin": true, "need_admin": admin,
                "permission": format!("{}.{}", if admin { "system" } else { "modules" }, name),
                "description": description, "parameters": parameters,
            })
        })
        .collect();
    rows.push(
        json!({"plugin": PLUGIN, "handler": "chat_rules", "dialect": "pm",
        "kind": "message", "sudo": false, "builtin": true}),
    );
    rows
}

#[async_trait]
pub trait Host: Sync + Send {
    async fn language(&self) -> Result<Catalog> {
        Ok(Catalog::default())
    }
    async fn invoke(&self, action: Action) -> Result<Value>;
}

#[derive(Debug, thiserror::Error)]
#[error("{fallback}")]
struct CommandError {
    key: Option<&'static str>,
    fallback: String,
    prefix: bool,
}

fn invalid(s: impl Into<String>) -> anyhow::Error {
    CommandError {
        key: None,
        fallback: s.into(),
        prefix: false,
    }
    .into()
}

fn translated_error(key: &'static str, fallback: impl Into<String>) -> anyhow::Error {
    CommandError {
        key: Some(key),
        fallback: fallback.into(),
        prefix: false,
    }
    .into()
}

fn profile_error(key: &'static str, fallback: impl Into<String>) -> anyhow::Error {
    CommandError {
        key: Some(key),
        fallback: fallback.into(),
        prefix: true,
    }
    .into()
}

struct Command<'a> {
    event: &'a Event,
    host: &'a dyn Host,
    lang: Catalog,
}

impl Command<'_> {
    fn response(&self, text: impl Into<String>) -> Vec<Action> {
        vec![self.event.response(text)]
    }

    fn notice(&self, text: impl Into<String>) -> Action {
        let mut action = self.event.response(text);
        action.op = "send".to_owned();
        action.message_id = None;
        action
    }

    fn delete_permission(&self, fallback: &str) -> anyhow::Error {
        if self.lang.is_configured() {
            invalid(format!(
                "{}: delete_messages",
                self.lang.text("need_permission", "Required permission")
            ))
        } else {
            invalid(fallback)
        }
    }

    fn self_id(&self) -> Option<i64> {
        self.event
            .raw
            .as_ref()?
            .get("self_id")?
            .as_i64()
            .filter(|id| *id > 0)
    }

    fn command_id(&self) -> Result<i32> {
        rpc::message_id(self.event.id)
    }

    fn topic(&self) -> Result<Option<i32>> {
        self.event.topic_id.map(rpc::message_id).transpose()
    }

    fn raw_field(&self, field: &str) -> &Value {
        self.event
            .raw
            .as_ref()
            .and_then(|r| r.get(field))
            .unwrap_or(&Value::Null)
    }

    fn owner(&self) -> bool {
        self.event.outgoing
            && !matches!(self.raw_field("forwarded"), Value::Bool(true))
            && self.raw_field("via_bot_id").is_null()
            && self.raw_field("post") != true
            && self.event.sender_id >= 0
            && self
                .self_id()
                .is_none_or(|owner| self.event.sender_id == 0 || self.event.sender_id == owner)
    }
}

/// None means a direction or kind filter skipped this update. An empty action
/// list can also mean a successful operation, for example deleting a command.
pub async fn invoke(
    reg: &Value,
    event: &Event,
    args: &str,
    host: &dyn Host,
) -> Result<Option<Vec<Action>>> {
    ensure!(
        reg["plugin"] == PLUGIN,
        "unexpected account command registration"
    );
    let handler = reg["handler"]
        .as_str()
        .context("missing account command handler")?;
    let mut cmd = Command {
        event,
        host,
        lang: Catalog::default(),
    };
    if event.id <= 0 || event.chat_id == 0 {
        return Ok(None);
    }
    if status::is_status(handler) {
        if !cmd.status_allowed(handler, reg).await? {
            return Ok(None);
        }
        cmd.lang = host.language().await?;
        cmd.command_id()?;
        cmd.topic()?;
        return Ok(Some(
            cmd.with_progress(progress::Stage::Read, async {
                Ok(cmd.status(handler, args).await)
            })
            .await?,
        ));
    }
    if event.kind != "message" {
        return Ok(None);
    }
    if handler == "chat_rules" {
        return cmd.incoming_rules().await;
    }
    if !cmd.owner()
        || (matches!(handler, "log" | "uslog") && cmd.self_id() != Some(event.sender_id))
    {
        return Ok(None);
    }
    cmd.lang = host.language().await?;
    cmd.command_id()?;
    cmd.topic()?;
    if !matches!(handler, "name" | "username" | "bio" | "rmpfp") && cmd.has_subdialog()? {
        return Ok(Some(cmd.response(cmd.lang.text(
            "account_ordinary_chat",
            "This command needs an ordinary conversation or forum topic.",
        ))));
    }
    let outcome = match handler {
        "name" | "username" | "bio" => cmd.update_profile(handler, args).await,
        "pfp" => cmd.set_photo(args).await,
        "rmpfp" => cmd.remove_photos(args).await,
        "profile" => {
            cmd.with_progress(progress::Stage::Read, cmd.profile(args))
                .await
        }
        "id" => {
            cmd.with_progress(progress::Stage::Read, cmd.identity(args))
                .await
        }
        "block" | "unblock" => cmd.block(handler == "block", args).await,
        "re" => {
            cmd.with_progress(progress::Stage::Repeat, cmd.repeat(args))
                .await
        }
        "log" | "uslog" => {
            cmd.with_progress(
                progress::Stage::Log,
                cmd.log_command(handler == "log", args),
            )
            .await
        }
        "del" => cmd.delete_reply(args).await,
        "prune" | "selfprune" | "yourprune" => cmd.prune(handler, args).await,
        "ghost" | "deny" => cmd.rule(handler, args).await,
        _ => return Err(anyhow!("unknown account command {handler}")),
    };
    match outcome {
        Ok(actions) => Ok(Some(actions)),
        Err(error) => match rpc::user_error(&error, &cmd.lang) {
            Some(message) => Ok(Some(cmd.response(message))),
            None => Err(error),
        },
    }
}
