use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use pagermaid_model::Event;
use pagermaid_router::{Registration, RouterConfig};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::{config::aliases, invalid, legacy, Services};

pub(crate) fn import_policy(db: &Connection, csv: &str) -> Result<()> {
    for (line_no, line) in csv.trim_start_matches('\u{feff}').lines().enumerate() {
        // Casbin's file adapter accepts whitespace around comma-separated tokens.
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let parts = line.split(',').map(str::trim).collect::<Vec<_>>();
        ensure!(
            !parts.contains(&""),
            "empty policy field on line {}",
            line_no + 1
        );
        match parts.as_slice() {
            ["g", user, group] => {
                role(db, user, group, true)?;
            }
            ["p", subject, permission, act, effect] => {
                ensure!(
                    matches!(*effect, "allow" | "deny"),
                    "invalid policy effect on line {}",
                    line_no + 1
                );
                db.execute(
                    "INSERT OR IGNORE INTO pm_policy VALUES (?1, ?2, ?3, ?4)",
                    params![subject, permission, act, effect],
                )?;
            }
            _ => anyhow::bail!("invalid Casbin policy row on line {}", line_no + 1),
        }
    }
    Ok(())
}

pub(crate) fn valid_field(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.contains([',', '#'])
        && !name.chars().any(char::is_control)
}

pub(crate) fn role(db: &Connection, subject: &str, group: &str, add: bool) -> Result<()> {
    if !valid_field(subject) || !valid_field(group) {
        return Err(invalid("Invalid Casbin subject or role."));
    }
    let sql = if add {
        "INSERT OR IGNORE INTO pm_roles VALUES (?1, ?2)"
    } else {
        "DELETE FROM pm_roles WHERE subject=?1 AND role=?2"
    };
    db.execute(sql, params![subject, group])?;
    Ok(())
}

pub(crate) fn rule(db: &Connection, subject: &str, permission: &str, add: bool) -> Result<()> {
    let (act, name) = match permission.strip_prefix('-') {
        Some(name) => ("ejection", name),
        None => ("access", permission),
    };
    let root = name.split('.').next().unwrap_or_default();
    if !valid_field(subject)
        || !valid_field(name)
        || !matches!(root, "system" | "modules" | "plugins" | "plugins_root")
        || name.ends_with('.')
        || name.matches('.').count() > 1
        || name.contains('*')
    {
        return Err(invalid("Expected a literal permission name or namespace."));
    }
    let sql = if add {
        "INSERT OR IGNORE INTO pm_policy VALUES (?1, ?2, ?3, 'allow')"
    } else {
        "DELETE FROM pm_policy WHERE subject=?1 AND permission=?2 AND action=?3 AND effect='allow'"
    };
    db.execute(sql, params![subject, name, act])?;
    Ok(())
}

pub(crate) fn sudo_members(db: &Connection) -> Result<Vec<i64>> {
    Ok(legacy::get(db, legacy::SUDO_LIST)?.unwrap_or_default())
}

pub(crate) fn sudo_enabled(db: &Connection) -> Result<bool> {
    Ok(legacy::get(db, legacy::SUDO_ENABLE)?.unwrap_or(false))
}

pub(crate) fn enable_sudo(db: &Connection, enable: bool) -> Result<()> {
    if enable {
        legacy::put(db, legacy::SUDO_ENABLE, &true)
    } else {
        db.execute("DELETE FROM unnamed WHERE key=?1", [legacy::SUDO_ENABLE])?;
        Ok(())
    }
}

pub(crate) fn sudo_member(db: &Connection, peer: i64, add: bool) -> Result<()> {
    if peer == 0 {
        return Err(invalid("Expected a nonzero Telegram peer ID."));
    }
    let mut members = sudo_members(db)?;
    if add && !members.contains(&peer) {
        members.push(peer);
        role(db, &peer.to_string(), "default", true)?;
    } else if !add && members.contains(&peer) {
        members.retain(|id| *id != peer);
    } else {
        return Ok(());
    }
    legacy::put(db, legacy::SUDO_LIST, &members)
}

#[derive(Default)]
struct Policy {
    roles: BTreeMap<String, Vec<String>>,
    rules: BTreeMap<String, Vec<(String, String, String)>>,
}

impl Policy {
    fn load(db: &Connection) -> Result<Self> {
        let mut policy = Self::default();
        let mut stmt = db.prepare("SELECT subject, role FROM pm_roles")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            policy.roles.entry(r.get(0)?).or_default().push(r.get(1)?);
        }
        let mut stmt = db.prepare("SELECT subject, permission, action, effect FROM pm_policy")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            policy
                .rules
                .entry(r.get(0)?)
                .or_default()
                .push((r.get(1)?, r.get(2)?, r.get(3)?));
        }
        Ok(policy)
    }

    fn for_peer(&self, peer: i64) -> Grants {
        let subject = peer.to_string();
        let mut seen = BTreeSet::from([subject.as_str()]);
        let mut layer = vec![subject.as_str()];
        // Casbin's default role manager follows at most ten role links.
        for _ in 0..10 {
            let mut next = Vec::new();
            for name in layer {
                for group in self.roles.get(name).into_iter().flatten() {
                    if seen.insert(group) {
                        next.push(group.as_str());
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            layer = next;
        }
        let mut allow = BTreeSet::new();
        let mut deny = BTreeSet::new();
        for name in seen {
            for (perm, action, effect) in self.rules.get(name).into_iter().flatten() {
                let entries = if effect == "allow" {
                    &mut allow
                } else {
                    &mut deny
                };
                entries.insert((perm.as_str(), action.as_str()));
            }
        }
        let mut grants = Grants::default();
        for &(permission, action) in allow.difference(&deny) {
            match action {
                "access" => {
                    grants.access.insert(permission.to_owned());
                }
                "ejection" => {
                    grants.ejection.insert(permission.to_owned());
                }
                _ => {}
            }
        }
        grants
    }
}

#[derive(Default)]
pub(crate) struct Grants {
    access: BTreeSet<String>,
    ejection: BTreeSet<String>,
}

impl Grants {
    pub(crate) fn permits(&self, permission: &str) -> bool {
        let Some((root, command)) = permission.split_once('.') else {
            return false;
        };
        !command.is_empty()
            && !command.contains('.')
            && !self.ejection.contains(permission)
            && (self.access.contains(root) || self.access.contains(permission))
    }
}

pub(crate) fn owner_only(permission: &str) -> bool {
    matches!(permission, "system.prefix" | "system.lang")
}

pub(crate) fn principal(db: &Connection, event: &Event) -> Result<Option<i64>> {
    if event.outgoing || event.sender_id == 0 || !event.text.starts_with('/') || !sudo_enabled(db)?
    {
        return Ok(None);
    }
    let peers = sudo_members(db)?;
    Ok([event.sender_id, event.chat_id]
        .into_iter()
        .find(|id| *id != 0 && peers.contains(id)))
}

pub(crate) fn grants(db: &Connection, event: &Event) -> Result<Grants> {
    match principal(db, event)? {
        Some(peer) => Ok(Policy::load(db)?.for_peer(peer)),
        None => Ok(Grants::default()),
    }
}

pub fn permission_for(row: &Registration) -> Option<String> {
    row.permission_name()
}

/// Whether the standard built-in command filters admit this transport event.
pub fn eligible_message(event: &Event) -> bool {
    matches!(
        event.kind.as_str(),
        "message" | "new" | "new_message" | "edited" | "edit" | "edited_message"
    ) && !event.raw.as_ref().is_some_and(|raw| {
        raw["forwarded"].as_bool() == Some(true)
            || !raw["via_bot_id"].is_null()
            || raw["reacted"].as_bool() == Some(true)
    })
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SavedId {
    Id(i64),
    Text(String),
}

impl SavedId {
    fn id(&self) -> Option<i64> {
        match self {
            Self::Id(id) => Some(*id),
            Self::Text(text) => text.trim().parse().ok(),
        }
    }
}

fn ignored_rows(db: &Connection) -> Result<Vec<SavedId>> {
    Ok(legacy::get(db, legacy::IGNORE_KEY)?.unwrap_or_default())
}

pub(crate) fn bare_id(chat: i64) -> Option<i64> {
    const CHANNEL: i64 = 1_000_000_000_000;
    let n = chat.checked_neg().filter(|n| *n > 0)?;
    Some(if n > CHANNEL { n - CHANNEL } else { n })
}

pub(crate) fn ignored(db: &Connection, chat: i64) -> Result<bool> {
    let bare = bare_id(chat);
    Ok(ignored_rows(db)?
        .into_iter()
        .filter_map(|r| r.id())
        .any(|id| id == chat || Some(id) == bare))
}

/// Only the trusted transport's eligible slash sender can acquire sudo grants.
#[derive(Clone, Copy)]
pub struct RuleQuery {
    chat: i64,
    sudo_sender: Option<i64>,
    check_files: bool,
}

impl From<&Event> for RuleQuery {
    fn from(event: &Event) -> Self {
        let incoming = !event.outgoing
            && event.sender_id != 0
            && event.text.starts_with('/')
            && eligible_message(event);
        Self {
            chat: event.chat_id,
            sudo_sender: incoming.then_some(event.sender_id),
            check_files: !event.text.is_empty() && (event.outgoing || event.text.starts_with('/')),
        }
    }
}

pub(crate) struct RoutingSnapshot {
    builtins: Option<pagermaid_router::Router>,
    revision: (i64, i64),
    aliases: BTreeMap<String, String>,
    prefixes: Vec<String>,
    ignored: BTreeSet<i64>,
    sudo: Option<(BTreeSet<i64>, Policy)>,
}

impl RoutingSnapshot {
    fn load(db: &Connection, revision: (i64, i64)) -> Result<Self> {
        Ok(Self {
            revision,
            builtins: None,
            aliases: aliases(db)?,
            prefixes: legacy::prefixes(db)?,
            ignored: ignored_rows(db)?
                .into_iter()
                .filter_map(|row| row.id())
                .collect(),
            sudo: None,
        })
    }

    pub(crate) fn ignored(&self, chat: i64) -> bool {
        self.ignored.contains(&chat) || bare_id(chat).is_some_and(|id| self.ignored.contains(&id))
    }

    pub(crate) fn builtins(&mut self) -> Result<&pagermaid_router::Router> {
        if self.builtins.is_none() {
            self.builtins = Some(pagermaid_router::Router::new(
                RouterConfig {
                    aliases: self.aliases.clone(),
                    prefixes: self.prefixes.clone(),
                    ..Default::default()
                },
                crate::builtin_registrations(),
            )?);
        }
        Ok(self.builtins.as_ref().unwrap())
    }

    pub(crate) fn grants(&mut self, db: &Connection, query: RuleQuery) -> Result<Grants> {
        let Some(sender) = query.sudo_sender else {
            return Ok(Grants::default());
        };
        if self.sudo.is_none() {
            self.sudo = Some(if sudo_enabled(db)? {
                (sudo_members(db)?.into_iter().collect(), Policy::load(db)?)
            } else {
                Default::default()
            });
        }
        let (members, policy) = self.sudo.as_ref().expect("sudo policy was loaded");
        let Some(peer) = [sender, query.chat]
            .into_iter()
            .find(|id| *id != 0 && members.contains(id))
        else {
            return Ok(Grants::default());
        };
        Ok(policy.for_peer(peer))
    }

    fn permissions(
        &mut self,
        db: &Connection,
        query: RuleQuery,
        registered: &[Registration],
    ) -> Result<BTreeSet<String>> {
        if query.sudo_sender.is_none() {
            return Ok(BTreeSet::new());
        }
        let grants = self.grants(db, query)?;
        Ok(registered
            .iter()
            .filter(|r| r.sudo)
            .filter_map(permission_for)
            .filter(|p| grants.permits(p))
            .collect())
    }
}

pub struct CommandRules {
    pub prefixes: Vec<String>,
    pub aliases: BTreeMap<String, String>,
    pub sudo: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub ignored: bool,
}

impl Services {
    pub fn sudo_enabled(&self) -> Result<bool> {
        self.read(sudo_enabled)
    }
    pub fn sudo_members(&self) -> Result<Vec<i64>> {
        self.read(sudo_members)
    }
    pub fn set_sudo_enabled(&self, enable: bool) -> Result<()> {
        self.write(|db| enable_sudo(db, enable))
    }
    pub fn set_sudo_member(&self, peer: i64, add: bool) -> Result<()> {
        self.write_mirrored(|db| sudo_member(db, peer, add))
    }
    pub fn set_role(&self, subject: &str, group: &str, add: bool) -> Result<()> {
        self.write_mirrored(|db| role(db, subject, group, add))
    }
    /// A leading '-' is an explicit ejection, evaluated after namespace and command grants.
    pub fn set_permission(&self, subject: &str, name: &str, add: bool) -> Result<()> {
        self.write_mirrored(|db| rule(db, subject, name, add))
    }

    /// Evaluate permission on a command event from the trusted account transport.
    /// A registered sender's denials take precedence over the chat's grants.
    pub fn authorized(&self, event: &Event, permission: &str) -> Result<bool> {
        self.transaction(TransactionBehavior::Deferred, Some(!event.outgoing), |db| {
            if !eligible_message(event) || ignored(db, event.chat_id)? {
                return Ok(false);
            }
            if event.outgoing {
                return Ok(!event.text.starts_with('/')
                    && legacy::prefixes(db)?
                        .iter()
                        .any(|prefix| event.text.starts_with(prefix)));
            }
            Ok(!owner_only(permission) && grants(db, event)?.permits(permission))
        })
    }

    pub fn ignored_groups(&self) -> Result<Vec<i64>> {
        self.read(|db| {
            Ok(ignored_rows(db)?
                .into_iter()
                .filter_map(|r| r.id())
                .collect())
        })
    }
    pub fn clear_ignored_groups(&self) -> Result<()> {
        self.write(|db| {
            db.execute("DELETE FROM unnamed WHERE key=?1", [legacy::IGNORE_KEY])?;
            Ok(())
        })
    }
    pub fn set_group_ignored(&self, id: i64, enabled: bool) -> Result<()> {
        if id == 0 {
            return Err(invalid("Group ID must be nonzero."));
        }
        self.write(|db| {
            let mut rows = ignored_rows(db)?;
            let known: BTreeSet<_> = rows.iter().filter_map(SavedId::id).collect();
            let id = if id > 0 {
                let mut marked = known
                    .iter()
                    .copied()
                    .filter(|peer| bare_id(*peer) == Some(id));
                let selected = marked.next().unwrap_or(id);
                if marked.next().is_some() {
                    return Err(invalid(
                        "More than one group has that ID. Use the marked group or channel ID.",
                    ));
                }
                selected
            } else {
                id
            };
            if enabled {
                if !known.contains(&id) && !bare_id(id).is_some_and(|bare| known.contains(&bare)) {
                    rows.push(SavedId::Id(id));
                }
            } else {
                rows.retain(|r| r.id() != Some(id));
                if let Some(bare) = bare_id(id) {
                    // A legacy unsigned record matches both a basic group and a
                    // channel. Removing one marked peer must preserve its sibling.
                    if rows.iter().any(|r| r.id() == Some(bare)) {
                        rows.retain(|r| r.id() != Some(bare));
                        let sibling = if id == -bare {
                            (-1_000_000_000_000i64)
                                .checked_sub(bare)
                                .context("group ID out of range")?
                        } else {
                            -bare
                        };
                        if !rows.iter().any(|r| r.id() == Some(sibling)) {
                            rows.push(SavedId::Id(sibling));
                        }
                    }
                }
            }
            legacy::put(db, legacy::IGNORE_KEY, &rows)
        })
    }

    pub(crate) fn with_routing<T>(
        &self,
        db: &Connection,
        run: impl FnOnce(&mut RoutingSnapshot) -> Result<T>,
    ) -> Result<T> {
        let revision = db.query_row(
            "SELECT data_version, total_changes() FROM pragma_data_version",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut cache = self
            .0
            .routing
            .lock()
            .map_err(|_| anyhow::anyhow!("routing cache lock poisoned"))?;
        if cache
            .as_ref()
            .is_none_or(|state| state.revision != revision)
        {
            *cache = Some(RoutingSnapshot::load(db, revision)?);
        }
        let state = cache.as_mut().expect("routing settings were loaded");
        run(state)
    }

    /// Immutable permission snapshot for the app's per-event dispatcher.
    pub fn rules_for(&self, event: &Event, registered: &[Registration]) -> Result<CommandRules> {
        self.rules_for_query(RuleQuery::from(event), registered)
    }

    /// Reuse decoded settings and Casbin rows until either this connection or
    /// another writer (including a legacy SqliteDict) changes the database.
    pub fn rules_for_query(
        &self,
        query: RuleQuery,
        registered: &[Registration],
    ) -> Result<CommandRules> {
        self.transaction(
            TransactionBehavior::Deferred,
            Some(query.check_files),
            |db| {
                self.with_routing(db, |state| {
                    let ignored = state.ignored(query.chat);
                    let sudo = if ignored {
                        BTreeSet::new()
                    } else {
                        state.permissions(db, query, registered)?
                    };
                    Ok(CommandRules {
                        prefixes: state.prefixes.clone(),
                        aliases: state.aliases.clone(),
                        sudo,
                        disabled: self.disabled(query.check_files)?,
                        ignored,
                    })
                })
            },
        )
    }

    /// Build reusable router state for a whole registration generation. The
    /// caller refreshes it after settings changes and applies chat ignores and command disables.
    pub fn router_config(
        &self,
        owner_id: Option<i64>,
        registered: &[Registration],
    ) -> Result<RouterConfig> {
        self.transaction(TransactionBehavior::Deferred, Some(true), |db| {
            let sudo_enabled = sudo_enabled(db)?;
            let mut sudo = BTreeMap::new();
            if sudo_enabled {
                let policy = Policy::load(db)?;
                for peer in sudo_members(db)? {
                    let grants = policy.for_peer(peer);
                    let names = registered
                        .iter()
                        .filter(|r| r.sudo)
                        .filter_map(permission_for)
                        .filter(|name| grants.permits(name))
                        .collect();
                    sudo.insert(peer, names);
                }
            }
            Ok(RouterConfig {
                owner_id,
                sudo_enabled,
                sudo,
                prefixes: legacy::prefixes(db)?,
                aliases: aliases(db)?,
            })
        })
    }
}
