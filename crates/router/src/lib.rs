//! Routing for one RustMaid account. Build a new table before publishing a reload.
//! Each dispatch owns its selected registrations so callbacks can change the next
//! update's configuration without changing an update already in flight.

mod dispatch;
mod index;
mod prefixes;

pub use dispatch::{Dispatch, Invocation, Propagation};
pub use prefixes::{default_prefixes, update_prefixes, validate_prefixes};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use pagermaid_model::Event;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use index::Index;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    #[serde(alias = "pyrogram")]
    Pyro,
    #[serde(alias = "telethon")]
    Modify,
    /// Internal wire dialect of trusted Rust builtins, never an external plugin.
    Pm,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Registration {
    #[serde(alias = "plugin_id")]
    pub plugin: String,
    #[serde(alias = "handler_id")]
    pub handler: String,
    pub dialect: Dialect,
    /// None subscribes to ordinary events, including command-looking text.
    #[serde(default)]
    pub command: Option<String>,
    /// For a declared child, keep the child's original command and permission.
    #[serde(default, alias = "__parent_command")]
    pub parent: Option<String>,
    #[serde(default)]
    pub allow_parent: bool,
    /// "message", "edited", a specific update kind, or "raw"/"*" for all.
    /// "messages" subscribes to both new and edited messages.
    #[serde(default = "message_kind")]
    pub kind: String,
    /// Declaration priority for commands; effective SDK group for passive subscriptions.
    #[serde(default = "default_priority")]
    pub priority: i32,
    /// A Pyro dispatcher registration inserted at the front of its SDK group.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
    /// Allow a slash invocation from an authorized incoming sudo principal.
    #[serde(default = "allow_sudo")]
    pub sudo: bool,
    /// Optional explicit permission checked before invoking a sudo command.
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub need_admin: bool,
    /// Trusted builtins use the pm dialect and their own permission namespace.
    #[serde(default)]
    pub builtin: bool,
    /// Additional spellings declared by this handler. Legacy spellings can be regexes.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Ignore the instance's legacy command renaming map.
    #[serde(default)]
    pub disallow_alias: bool,
    /// Wire metadata supplied by a plugin, including help text and parameters.
    #[serde(flatten)]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Stop the current update after the callback passes its own SDK filter.
    #[serde(default, alias = "block_process")]
    pub stop: bool,
}

fn default_priority() -> i32 {
    50
}

fn message_kind() -> String {
    "message".into()
}

fn allow_sudo() -> bool {
    true
}

impl Registration {
    /// Lower values win ownership of a shared command spelling, for every prefix.
    pub fn command_precedence(&self) -> u8 {
        match self.dialect {
            Dialect::Pm => 0, // validated as a trusted builtin at index construction
            Dialect::Pyro => 1,
            Dialect::Modify => 2,
        }
    }

    /// The permission belonging to the declared command, independent of its alias.
    pub fn permission_name(&self) -> Option<String> {
        let command = self.command.as_deref()?;
        if let Some(explicit) = &self.permission {
            return Some(explicit.clone());
        }
        let root = match (self.builtin, self.need_admin) {
            (true, true) => "system",
            (true, false) => "modules",
            (false, true) => "plugins_root",
            (false, false) => "plugins",
        };
        Some(format!("{root}.{command}"))
    }

    pub fn listener(
        dialect: Dialect,
        plugin: impl Into<String>,
        handler: impl Into<String>,
        kind: impl Into<String>,
    ) -> Self {
        Self {
            plugin: plugin.into(),
            handler: handler.into(),
            dialect,
            command: None,
            parent: None,
            allow_parent: false,
            kind: kind.into(),
            priority: default_priority(),
            first: false,
            sudo: true,
            permission: None,
            need_admin: false,
            builtin: false,
            aliases: Vec::new(),
            metadata: BTreeMap::new(),
            disallow_alias: false,
            stop: false,
        }
    }

    /// Standard command listeners receive both new messages and edits.
    pub fn command(
        dialect: Dialect,
        plugin: impl Into<String>,
        handler: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        Self {
            command: Some(command.into()),
            ..Self::listener(dialect, plugin, handler, "messages")
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouterConfig {
    pub prefixes: Vec<String>,
    /// Original command to replacement spelling, as in data/alias.json.
    pub aliases: BTreeMap<String, String>,
    /// Outgoing updates are self updates. A known, nonzero sender matching
    /// the account id also identifies self (including Saved Messages).
    pub owner_id: Option<i64>,
    pub sudo_enabled: bool,
    /// Listed sender or chat id to effective permission grants. The sender
    /// takes precedence. Grants are exact permissions or namespaces. A leading
    /// minus excludes an exact permission, including from a namespace grant.
    pub sudo: BTreeMap<i64, BTreeSet<String>>,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            prefixes: default_prefixes(),
            aliases: BTreeMap::new(),
            owner_id: None,
            sudo_enabled: false,
            sudo: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum RouterError {
    #[error("invalid command prefix: {0}")]
    Prefix(String),
    #[error("invalid registration: {0}")]
    Registration(String),
}

pub struct Router {
    config: RouterConfig,
    index: Index,
}

impl Router {
    pub fn new(
        mut config: RouterConfig,
        registrations: Vec<Registration>,
    ) -> Result<Self, RouterError> {
        config.prefixes = validate_prefixes(&config.prefixes)?;
        let index = Index::new(&config, registrations.into_iter().map(Arc::new))?;
        Ok(Self { config, index })
    }

    pub fn config(&self) -> &RouterConfig {
        &self.config
    }

    pub fn registrations(&self) -> impl Iterator<Item = &Registration> {
        self.index.registrations.iter().map(AsRef::as_ref)
    }

    /// An invalid replacement leaves the entire previous table available.
    pub fn replace_registrations(
        &mut self,
        registrations: Vec<Registration>,
    ) -> Result<(), RouterError> {
        self.index = Index::new(&self.config, registrations.into_iter().map(Arc::new))?;
        Ok(())
    }

    /// Publish validated settings after the caller has committed them to storage.
    pub fn set_prefixes(&mut self, prefixes: Vec<String>) -> Result<(), RouterError> {
        let config = RouterConfig {
            prefixes: validate_prefixes(&prefixes)?,
            ..self.config.clone()
        };
        let index = Index::new(&config, self.index.registrations.iter().cloned())?;
        *self = Self { config, index };
        Ok(())
    }

    pub fn route(&self, event: &Event) -> Dispatch {
        let grants = [event.sender_id, event.chat_id]
            .into_iter()
            .filter(|id| *id != 0)
            .find_map(|id| self.config.sudo.get(&id));
        self.route_resolved(
            event,
            |_| true,
            |row| self.config.sudo_enabled && grants.is_some_and(|g| index::permitted(row, g)),
        )
    }

    /// Route with a host's packet-specific enablement and resolved sudo grants.
    /// For every prefix, the order is builtins, Pyro,
    /// then Modify. Registrations from the selected source must pass their own
    /// event and permission checks.
    pub fn route_resolved(
        &self,
        event: &Event,
        enabled: impl Fn(&Registration) -> bool,
        allow_sudo: impl Fn(&Registration) -> bool,
    ) -> Dispatch {
        self.index.route(&self.config, event, &enabled, &allow_sudo)
    }
}
