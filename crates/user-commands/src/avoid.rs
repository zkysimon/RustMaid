use anyhow::{bail, ensure, Context, Result};
use grammers_tl_types::{enums as e, functions as f};
use pagermaid_model::Action;
use pagermaid_services::Services;
use serde_json::{json, Value};

use crate::{profile_error, translated_error, Command};

pub fn is_local_operation(op: &str) -> bool {
    matches!(
        op,
        "account.rules"
            | "account.rule_set"
            | "account.log_target"
            | "account.language"
            | "account.status_grant"
    )
}

fn key(rule: &str, chat: i64) -> Result<String> {
    let prefix = match rule {
        "ghost" => "ghosted",
        "deny" => "denied",
        _ => bail!("unknown conversation rule"),
    };
    Ok(format!("{prefix}.chat_id.{chat}"))
}

fn enabled(services: &Services, rule: &str, chat: i64) -> Result<bool> {
    services
        .legacy_get_raw(&key(rule, chat)?)?
        .map(|bytes| {
            serde_pickle::from_slice::<bool>(&bytes, Default::default())
                .context("invalid saved conversation rule")
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

/// Only the trusted app adapter receives this endpoint. Read and write the
/// same primitive SqliteDict booleans as the inherited Python commands.
pub fn local_operation(services: &Services, action: &Action) -> Result<Value> {
    match action.op.as_str() {
        "account.status_grant" => crate::status::status_grant(services, action),
        "account.language" => Ok(serde_json::to_value(services.language()?)?),
        "account.rules" => Ok(json!({
            "ghost": enabled(services, "ghost", action.chat_id)?,
            "deny": enabled(services, "deny", action.chat_id)?,
        })),
        "account.rule_set" => {
            let key = key(
                action.extra["rule"]
                    .as_str()
                    .context("expected conversation rule")?,
                action.chat_id,
            )?;
            if action.extra["enabled"]
                .as_bool()
                .context("expected rule state")?
            {
                services.legacy_put_raw(&key, &serde_pickle::to_vec(&true, Default::default())?)?;
                Ok(Value::Bool(true))
            } else {
                Ok(Value::Bool(services.legacy_delete(&key)?))
            }
        }
        "account.log_target" => Ok(json!(log_target(services)?)),
        _ => bail!("unknown account service operation"),
    }
}

/// Resolve once per explicit log command. A missing destination means Saved Messages.
fn log_target(services: &Services) -> Result<Option<String>> {
    let config = services.config()?;
    let flag = std::env::var("PGM_LOG").unwrap_or_else(|_| match &config["log"] {
        Value::String(value) => value.clone(),
        value => value.to_string(),
    });
    if !matches!(
        flag.trim().to_ascii_lowercase().as_str(),
        "true" | "t" | "yes" | "y" | "on" | "1"
    ) {
        return Ok(None);
    }
    let dest = std::env::var("PGM_LOG_ID").unwrap_or_else(|_| match &config["log_chatid"] {
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        value => value.to_string(),
    });
    let dest = dest.trim();
    Ok(Some(if dest.is_empty() { "me" } else { dest }.to_owned()))
}

impl Command<'_> {
    pub(super) async fn rule(&self, rule: &str, args: &str) -> Result<Vec<Action>> {
        let on = match args.trim() {
            "status" => {
                let states = self
                    .op("account.rules", self.event.chat_id, Value::Null)
                    .await?;
                let active = states[rule]
                    .as_bool()
                    .context("invalid saved conversation state")?;
                let label = if active { "enabled" } else { "disabled" };
                let state = if active { "exist" } else { "noexist" };
                let fallback = format!("{rule} is {label} for this chat.");
                return Ok(self.response(self.lang.text(&format!("{rule}_e_{state}"), &fallback)));
            }
            "true" => true,
            "false" => false,
            _ => {
                return Err(profile_error(
                    "arg_error",
                    format!("Usage: {rule} <true | false | status>"),
                ))
            }
        };
        let chat = self.dialog(self.event.chat_id).await?;
        if chat.input == e::InputPeer::PeerSelf {
            return Err(translated_error(
                "ghost_e_mark",
                "Saved Messages cannot have this rule.",
            ));
        }
        if rule == "deny" && on && !self.can_delete_others(&chat).await? {
            return Err(self
                .delete_permission("Delete-messages permission is required to enable deny here."));
        }
        let changed = self
            .op(
                "account.rule_set",
                chat.id,
                json!({"rule":rule, "enabled":on}),
            )
            .await?;
        if changed == false {
            let fallback = format!("{rule} was already disabled.");
            return Ok(self.response(self.lang.text(&format!("{rule}_e_noexist"), &fallback)));
        }
        ensure!(changed == true, "invalid conversation rule update response");
        self.delete_ids(&chat, &[self.command_id()?]).await?;
        tracing::info!(rule, enabled = on, "Updated conversation rule");
        Ok(vec![])
    }

    pub(super) async fn incoming_rules(&self) -> Result<Option<Vec<Action>>> {
        if self.event.outgoing
            || Some(self.event.chat_id) == self.self_id()
            || self.raw_field("service") == true
        {
            return Ok(None);
        }
        let states = self
            .op("account.rules", self.event.chat_id, Value::Null)
            .await?;
        let ghost = states["ghost"]
            .as_bool()
            .context("invalid ghost rule state")?;
        let deny = states["deny"]
            .as_bool()
            .context("invalid deny rule state")?;
        if (!ghost && !deny) || self.has_subdialog()? {
            return Ok(None);
        }
        let id = self.command_id()?;
        let dialog = self.dialog(self.event.chat_id).await?;
        if dialog.input == e::InputPeer::PeerSelf {
            return Ok(None);
        }
        let read = async {
            if !ghost {
                return Ok::<(), anyhow::Error>(());
            }
            let mut topic = self.topic()?;
            if topic.is_none() && dialog.channel().is_some() {
                if let e::Chat::Channel(channel) = self.chat(&dialog).await? {
                    if channel.monoforum {
                        return Ok(());
                    }
                    if channel.forum {
                        topic = Some(1);
                    }
                }
            }
            if let Some(top) = topic {
                self.rpc(&f::messages::ReadDiscussion {
                    peer: dialog.input.clone(),
                    msg_id: top,
                    read_max_id: id,
                })
                .await?;
            } else if let Some(channel) = dialog.channel() {
                self.rpc(&f::channels::ReadHistory {
                    channel,
                    max_id: id,
                })
                .await?;
            } else {
                self.rpc(&f::messages::ReadHistory {
                    peer: dialog.input.clone(),
                    max_id: id,
                })
                .await?;
            }
            Ok(())
        };
        let remove = async {
            if deny && self.can_delete_others(&dialog).await? {
                self.delete_ids(&dialog, &[id]).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        // Both operations must get a chance to run even if the other RPC fails.
        let (read, remove) = tokio::join!(biased; read, remove);
        remove?;
        read?;
        Ok(Some(vec![]))
    }
}
