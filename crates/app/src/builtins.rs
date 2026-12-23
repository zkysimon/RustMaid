//! Adapter between the live/replay dispatcher and the persistent instance services.
//! Trusted administration operations and their parameter shapes are listed in
//! `crates/services/README.md`.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use anyhow::{bail, ensure, Context, Result};
use pagermaid_model::Event;
use pagermaid_services::{
    i18n::Catalog, localized_builtin_registrations, Registration, RuleQuery, Services,
    StatusSnapshot,
};
use serde_json::{json, Value};

use crate::contract::{is_builtin, CallbackResult, Rules, BUILTINS};

#[derive(Clone)]
pub struct Commands(Arc<Vec<Registration>>);

/// Decode each registration once, before publishing its generation.
pub fn commands(wire: &[Value]) -> Result<Commands> {
    let rows = wire
        .iter()
        .map(|value| {
            let mut row: Registration =
                serde_json::from_value(value.clone()).context("invalid command registration")?;
            row.builtin = is_builtin(&row.plugin);
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Commands(Arc::new(rows)))
}

pub struct Builtins {
    services: Services,
}

enum LiveInput {
    Status(StatusSnapshot),
    SudoTarget(i64),
    SudoLabels(BTreeMap<i64, String>),
}

impl Builtins {
    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            services: Services::open(root.join("data"))?,
        })
    }

    #[cfg(test)]
    pub fn registrations(&self) -> Vec<Value> {
        Self::registrations_for(&self.services.language().unwrap_or_default())
    }

    #[cfg(test)]
    pub async fn configured_registrations(&self) -> Result<Vec<Value>> {
        let services = self.services.clone();
        tokio::task::spawn_blocking(move || Ok(Self::registrations_for(&services.language()?)))
            .await?
    }

    pub(crate) fn registrations_for(language: &Catalog) -> Vec<Value> {
        localized_builtin_registrations(language).into_iter().map(|row| json!({
            "plugin": BUILTINS, "handler": row.handler, "dialect": "pm", "command": row.command, "parent": row.parent,
            "kind": row.kind, "sudo": row.sudo, "permission": row.permission,
            "need_admin": row.need_admin, "disallow_alias": row.disallow_alias, "builtin": true,
            "description": row.metadata.get("description"), "parameters": row.metadata.get("parameters"),
        })).collect()
    }

    pub async fn rules(&self, event: &Event, commands: &Commands) -> Result<Rules> {
        let services = self.services.clone();
        let rows = commands.0.clone();
        // A rules lookup needs only the chat and eligible principal. Avoid
        // copying boxed Telegram updates or media entities into the worker.
        let query = RuleQuery::from(event);
        let rules =
            tokio::task::spawn_blocking(move || services.rules_for_query(query, &rows)).await??;
        Ok(Rules {
            prefixes: rules.prefixes,
            aliases: rules.aliases,
            sudo: rules.sudo,
            disabled: rules.disabled,
            ignored: rules.ignored,
        })
    }

    pub async fn invoke(
        &self,
        reg: &Value,
        event: &Event,
        arguments: &str,
        commands: &Commands,
    ) -> Result<CallbackResult> {
        ensure!(
            reg["plugin"] == BUILTINS,
            "unexpected built-in registration owner"
        );
        let handler = reg["handler"]
            .as_str()
            .context("missing built-in handler")?;
        self.run(handler, event, arguments, commands, None).await
    }

    pub async fn status(
        &self,
        event: &Event,
        arguments: &str,
        commands: &Commands,
        snapshot: StatusSnapshot,
    ) -> Result<CallbackResult> {
        self.run(
            "status",
            event,
            arguments,
            commands,
            Some(LiveInput::Status(snapshot)),
        )
        .await
    }

    pub async fn sudo_with_target(
        &self,
        handler: &str,
        event: &Event,
        arguments: &str,
        commands: &Commands,
        peer: i64,
    ) -> Result<CallbackResult> {
        self.run(
            handler,
            event,
            arguments,
            commands,
            Some(LiveInput::SudoTarget(peer)),
        )
        .await
    }

    pub async fn sudo_list_with_labels(
        &self,
        event: &Event,
        arguments: &str,
        commands: &Commands,
        labels: BTreeMap<i64, String>,
    ) -> Result<CallbackResult> {
        self.run(
            "sudo.list",
            event,
            arguments,
            commands,
            Some(LiveInput::SudoLabels(labels)),
        )
        .await
    }

    async fn run(
        &self,
        handler: &str,
        event: &Event,
        arguments: &str,
        commands: &Commands,
        input: Option<LiveInput>,
    ) -> Result<CallbackResult> {
        let handler = handler.to_owned();
        let rows = commands.0.clone();
        let services = self.services.clone();
        let event = event.clone();
        let args = arguments.to_owned();
        let actions = tokio::task::spawn_blocking(move || match input {
            Some(LiveInput::Status(snapshot)) => {
                services.invoke_status(&event, &args, &rows, snapshot)
            }
            Some(LiveInput::SudoTarget(peer)) => {
                services.invoke_sudo_with_target(&event, &handler, &args, &rows, peer)
            }
            Some(LiveInput::SudoLabels(labels)) => {
                services.invoke_sudo_list_with_labels(&event, &args, &rows, &labels)
            }
            None => services.invoke_builtin(&event, &handler, &args, &rows),
        })
        .await??;
        if actions.is_empty() {
            Ok(CallbackResult::default())
        } else {
            Ok(CallbackResult::handled(actions))
        }
    }

    pub async fn admin(&self, operation: &str, params: Value) -> Result<Value> {
        let services = self.services.clone();
        let op = operation.to_owned();
        tokio::task::spawn_blocking(move || admin(&services, &op, params)).await?
    }
}

fn admin(services: &Services, operation: &str, params: Value) -> Result<Value> {
    let string = |k: &str| {
        params[k]
            .as_str()
            .with_context(|| format!("expected string {k}"))
    };
    let flag = |k: &str| {
        params[k]
            .as_bool()
            .with_context(|| format!("expected boolean {k}"))
    };
    let id = |k: &str| {
        params[k]
            .as_i64()
            .with_context(|| format!("expected integer {k}"))
    };
    match operation {
        "aliases" => Ok(json!(services.aliases()?)),
        "aliases.set" => {
            let values: BTreeMap<String, String> =
                serde_json::from_value(params["aliases"].clone())?;
            services.replace_aliases(&values)?;
            Ok(Value::Null)
        }
        "groups" => Ok(Value::Array(
            services
                .ignored_groups()?
                .into_iter()
                .map(|id| json!({"id": id, "title": id.to_string(), "status": true}))
                .collect(),
        )),
        "group.set" => {
            services.set_group_ignored(id("id")?, flag("ignored")?)?;
            Ok(Value::Null)
        }
        "groups.clear" => {
            services.clear_ignored_groups()?;
            Ok(Value::Null)
        }
        "prefixes" => Ok(json!(services.prefixes()?)),
        "prefixes.set" => {
            let action = params
                .get("action")
                .map(|_| string("action"))
                .transpose()?
                .unwrap_or("set");
            let values: Vec<String> = match params.get("values") {
                Some(v) => serde_json::from_value(v.clone())?,
                None if action == "reset" => vec![],
                None => bail!("expected prefix values"),
            };
            Ok(json!(services.update_prefixes(action, &values)?))
        }
        "sudo" => {
            Ok(json!({"enabled":services.sudo_enabled()?, "members":services.sudo_members()?}))
        }
        "sudo.set" => {
            services.set_sudo_enabled(flag("enabled")?)?;
            Ok(Value::Null)
        }
        "sudo.member" => {
            services.set_sudo_member(id("id")?, flag("enabled")?)?;
            Ok(Value::Null)
        }
        "policy.role" => {
            services.set_role(string("subject")?, string("role")?, flag("enabled")?)?;
            Ok(Value::Null)
        }
        "policy.permission" => {
            services.set_permission(string("subject")?, string("permission")?, flag("enabled")?)?;
            Ok(Value::Null)
        }
        "config.get" => Ok(services
            .config()?
            .get(string("key")?)
            .cloned()
            .unwrap_or(Value::Null)),
        "config.set" => {
            services.set_config(
                string("key")?,
                params.get("value").context("missing value")?,
            )?;
            Ok(Value::Null)
        }
        "config.delete" => Ok(json!(services.delete_config(string("key")?)?)),
        "plugin.dialects" => Ok(json!(services.plugin_dialects()?)),
        "plugin.dialect" => {
            let value = params.get("dialect").context("expected dialect or null")?;
            let dialect = if value.is_null() {
                None
            } else {
                Some(string("dialect")?)
            };
            services.set_plugin_dialect(string("plugin")?, dialect)?;
            Ok(Value::Null)
        }
        "kv.get" => Ok(json!(services.kv_get(string("plugin")?, string("key")?)?)),
        "kv.put" => {
            services.kv_put(string("plugin")?, string("key")?, string("value")?)?;
            Ok(Value::Null)
        }
        "kv.delete" => Ok(json!(services.kv_delete(string("plugin")?, string("key")?)?)),
        "setting.get" => Ok(json!(
            services.plugin_setting(string("plugin")?, string("key")?)?
        )),
        "setting.set" => {
            let value = params.get("value").context("expected value or null")?;
            let setting = if value.is_null() {
                None
            } else {
                Some(string("value")?)
            };
            services.set_plugin_setting(string("plugin")?, string("key")?, setting)?;
            Ok(Value::Null)
        }
        "timer.set" => {
            services.timer_set(
                string("plugin")?,
                string("key")?,
                params["delay_ms"].as_u64().context("expected delay_ms")?,
            )?;
            Ok(Value::Null)
        }
        "timers.take_due" => {
            let end = match params.get("through_ms") {
                Some(_) => id("through_ms")?,
                None => pagermaid_services::now_ms()?,
            };
            let limit = params["limit"]
                .as_u64()
                .context("expected a nonnegative timer limit")?;
            Ok(json!(services.take_due(end, usize::try_from(limit)?)?))
        }
        "timer.cancel" => Ok(json!(
            services.timer_cancel(string("plugin")?, string("key")?)?
        )),
        _ => bail!("unknown service operation {operation:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn packet(text: &str, outgoing: bool) -> Result<Event> {
        Ok(serde_json::from_value(
            json!({"id":7,"chat_id":123,"sender_id":123,
            "topic_id":5,"outgoing":outgoing, "text":text}),
        )?)
    }

    #[tokio::test]
    async fn older_generation_keeps_its_help_and_the_newer_one_uses_its_own_permissions(
    ) -> Result<()> {
        let dir = tempdir()?;
        let b = Builtins::open(dir.path())?;
        let wire = b.registrations();
        let ping = wire.iter().find(|r| r["handler"] == "ping").unwrap();
        let help = wire.iter().find(|r| r["handler"] == "help").unwrap();
        let at = |name: &str, admin: bool| -> Result<Commands> {
            let mut entries = wire.clone();
            entries.push(json!({"plugin":"example","handler":"run","dialect":"pyro",
                "kind":"message","command":name,"sudo":true,"need_admin":admin}));
            commands(&entries)
        };
        let old = at("old_clock", false)?;
        let new = at("new_clock", true)?;
        b.admin("sudo.member", json!({"id":123,"enabled":true}))
            .await?;
        b.admin("sudo.set", json!({"enabled":true})).await?;

        let incoming = packet("/old_clock", false)?;
        let (a, c) = tokio::join!(b.rules(&incoming, &old), b.rules(&incoming, &new));
        assert!(a?.sudo.contains("plugins.old_clock"));
        assert!(!c?.sudo.contains("plugins_root.new_clock"));
        let owner = packet(",help", true)?;
        let (a, c) = tokio::join!(
            b.invoke(help, &owner, "", &old),
            b.invoke(help, &owner, "", &new)
        );
        let a = a?.actions;
        let c = c?.actions;
        assert!(a[0].text.contains("old_clock") && !a[0].text.contains("new_clock"));
        assert!(c[0].text.contains("new_clock") && !c[0].text.contains("old_clock"));
        let reply = b.invoke(ping, &packet("/ping", false)?, "", &old).await?;
        assert_eq!(reply.actions[0].op, "reply");
        assert_eq!(reply.actions[0].extra["topic_id"], 5);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_framework_command_names_dispatch_to_native_actions() -> Result<()> {
        let root = tempdir()?;
        let builtins = Builtins::open(root.path())?;
        let wire = builtins.registrations();
        let generation = commands(&wire)?;
        // The legacy bridge supplies exactly these command names and tails
        // for clock.time, help.lang_change and status.sysinfo.
        for (name, arguments) in [("time", "JP"), ("lang", "en"), ("sysinfo", "")] {
            let row = wire
                .iter()
                .find(|row| row["plugin"] == BUILTINS && row["handler"] == name)
                .unwrap();
            let text = format!("-{name} {arguments}");
            let event = packet(text.trim_end(), true)?;
            let result = builtins.invoke(row, &event, arguments, &generation).await?;
            assert!(result.handled);
            assert_eq!(result.actions.len(), 1);
            let action = &result.actions[0];
            assert_eq!((action.op.as_str(), action.message_id), ("edit", Some(7)));
            assert_eq!(action.extra["topic_id"], 5);
            assert!(!action.text.is_empty());
        }
        assert_eq!(builtins.services().config()?["application_language"], "en");
        Ok(())
    }

    #[tokio::test]
    async fn web_operations_publish_the_same_state_as_commands() -> Result<()> {
        let dir = tempdir()?;
        let b = Builtins::open(dir.path())?;
        let registration = b.configured_registrations().await?;
        let rows = commands(&registration)?;
        b.admin("aliases.set", json!({"aliases":{"status":"st"}}))
            .await?;
        let s = packet(",st", true)?;
        assert_eq!(b.rules(&s, &rows).await?.aliases["status"], "st");
        let status = registration
            .iter()
            .find(|r| r["handler"] == "status")
            .unwrap();
        assert!(b.invoke(status, &s, "", &rows).await?.handled);
        let snapshot = StatusSnapshot {
            connected: true,
            uptime_seconds: 98,
            telegram_tl_layer: pagermaid_telegram::TL_LAYER,
        };
        let rendered = b.status(&s, "", &rows, snapshot).await?;
        assert!(rendered.handled);
        assert!(rendered.actions[0].text.contains(
            b.services()
                .language()?
                .text("status_uptime_under_day", "less than a day")
        ));
        assert_eq!(rendered.actions[0].extra["topic_id"], 5);
        b.admin("group.set", json!({"id":123,"ignored":true}))
            .await?;
        assert!(b.rules(&s, &rows).await?.ignored);
        assert!(!b.invoke(status, &s, "", &rows).await?.handled);
        assert!(!b.status(&s, "", &rows, snapshot).await?.handled);
        b.admin("groups.clear", json!({})).await?;
        assert!(!b.rules(&s, &rows).await?.ignored);
        assert_eq!(b.admin("aliases", json!({})).await?, json!({"status":"st"}));
        Ok(())
    }
}
