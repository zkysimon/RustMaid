//! Internal application boundary between registration, routing and execution.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use serde_json::Value;

pub const BUILTINS: &str = "@pagermaid";
pub const MANAGEMENT: &str = "@pagermaid-management";
pub const ACCOUNT_COMMANDS: &str = "@pagermaid-account";

pub fn is_builtin(plugin: &str) -> bool {
    matches!(plugin, BUILTINS | MANAGEMENT | ACCOUNT_COMMANDS)
}

#[derive(Default)]
pub struct Rules {
    pub prefixes: Vec<String>,
    /// Legacy alias.json maps a command name to its configured spelling.
    pub aliases: BTreeMap<String, String>,
    /// Grants resolved for this sender and chat.
    pub sudo: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub ignored: bool,
}

impl Rules {
    pub fn grants(&self, row: &pagermaid_router::Registration) -> bool {
        self.sudo.contains("*")
            || row
                .permission_name()
                .is_some_and(|p| self.sudo.contains(&p))
            || row.command.as_deref().is_some_and(|name| {
                // A permission key must never grant an unrelated plugin that picked it as a command name.
                let policy_key = name.split_once('.').is_some_and(|(root, _)| {
                    matches!(root, "modules" | "system" | "plugins" | "plugins_root")
                });
                !policy_key && self.sudo.contains(name)
            })
    }
}

#[derive(Default)]
pub struct CallbackResult {
    pub actions: Vec<Action>,
    pub handled: bool,
    pub stop: bool,
}

impl CallbackResult {
    pub fn handled(actions: Vec<Action>) -> Self {
        Self {
            actions,
            handled: true,
            stop: false,
        }
    }
}

#[async_trait]
pub trait Invoke: Send + Sync {
    /// Registration keys: plugin, handler, dialect, command, kind, sudo.
    /// Arguments exclude the command token and preserve the rest of the input.
    async fn invoke(
        &self,
        registration: &Value,
        event: &Event,
        arguments: &str,
    ) -> Result<CallbackResult>;
}
