use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use pagermaid_model::{Action, Event};
use pagermaid_router::{Dialect, Registration, Router, RouterConfig};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;

use crate::{
    config,
    i18n::Catalog,
    invalid, legacy,
    permissions::{self, Grants},
    InvalidInput, Services,
};

const PLUGIN: &str = "@pagermaid";

struct Command {
    name: &'static str,
    permission: &'static str,
    usage: &'static str,
    description: &'static str,
}

const COMMANDS: &[Command] = &[
    Command {
        name: "help",
        permission: "modules.help",
        usage: "[COMMAND]",
        description: "Show available commands or the usage of one command.",
    },
    Command {
        name: "help_raw",
        permission: "modules.help_raw",
        usage: "[COMMAND]",
        description: "Show all available commands, including built-ins.",
    },
    Command {
        name: "status",
        permission: "modules.status",
        usage: "[health]",
        description: "Show service status and uptime.",
    },
    Command {
        name: "id",
        permission: "modules.id",
        usage: "",
        description: "Show the chat, sender, message and topic IDs.",
    },
    Command {
        name: "ping",
        permission: "modules.ping",
        usage: "",
        description: "Check that the RustMaid dispatcher is responding.",
    },
    Command {
        name: "time",
        permission: "modules.time",
        usage: "[COUNTRY | TIMEZONE | UTC_HOURS]",
        description: "Show the date and time in a country or IANA zone, or at a UTC offset.",
    },
    Command {
        name: "lang",
        permission: "system.lang",
        usage: "[LANGUAGE]",
        description: "List the available languages or change the account language.",
    },
    Command {
        name: "sysinfo",
        permission: "modules.sysinfo",
        usage: "",
        description: "Show the operating system, CPU, uptime, memory and disk usage.",
    },
    Command {
        name: "prefix",
        permission: "system.prefix",
        usage: "[set|add|remove PREFIX ...|reset]",
        description: "View or change this account's command prefixes.",
    },
    Command {
        name: "alias",
        permission: "system.alias",
        usage: "list | set COMMAND ALIAS | del COMMAND",
        description: "Manage command spellings.",
    },
    Command {
        name: "sudo",
        permission: "system.sudo",
        usage: "on|off|add|remove|list|glist|gaddu|gdelu|gaddp|gdelp|uaddp|udelp|grename",
        description: "Manage sudo users, chats, roles and permissions.",
    },
];

pub fn builtin_registrations() -> Vec<Registration> {
    let mut rows: Vec<_> = COMMANDS
        .iter()
        .map(|cmd| {
            let mut r = Registration::command(Dialect::Pm, PLUGIN, cmd.name, cmd.name);
            r.builtin = true;
            r.need_admin = cmd.permission.starts_with("system.");
            r.permission = Some(cmd.permission.to_owned());
            r.sudo = !permissions::owner_only(cmd.permission);
            r.disallow_alias = cmd.name == "alias";
            r.metadata
                .insert("description".into(), cmd.description.into());
            r.metadata.insert("parameters".into(), cmd.usage.into());
            r
        })
        .collect();
    for &sub in SUDO_CHILDREN {
        let mut row = Registration::command(Dialect::Pm, PLUGIN, format!("sudo.{sub}"), sub);
        row.builtin = true;
        row.parent = Some("sudo".to_owned());
        row.permission = Some(format!("system.{sub}"));
        row.need_admin = true;
        rows.push(row);
    }
    rows
}

fn help_fields(row: &Registration, language: &Catalog) -> (String, String) {
    let metadata = |key: &str| row.metadata.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let spec = COMMANDS
        .iter()
        .find(|c| row.builtin && row.plugin == PLUGIN && c.name == row.handler);
    let usage = spec.map_or_else(|| metadata("parameters"), |c| c.usage);
    let description = spec.map_or_else(|| metadata("description"), |c| c.description);
    let Some(name) = row
        .command
        .as_deref()
        .filter(|_| row.builtin && row.parent.is_none())
    else {
        return (usage.to_owned(), description.to_owned());
    };
    let original = if name == "help_raw" { "help" } else { name };
    let usage = language
        .text(&format!("{original}_parameters"), usage)
        .to_owned();
    // The archived sysinfo_des names external programs. Describe the native
    // report with the actual, localized field names instead.
    let description = if row.plugin == PLUGIN && original == "sysinfo" && language.is_configured() {
        let fields = [
            language.text("status_platform", "Host platform"),
            language.text("status_release", "Kernel version"),
            language.text("status_uptime", "Uptime"),
            "CPU",
            language.text("status_ram", "RAM Usage"),
            language.text("sysinfo_disk", "Disk"),
        ]
        .join(", ");
        language.text("sysinfo_native_des", &fields).to_owned()
    } else {
        language
            .text(&format!("{original}_des"), description)
            .to_owned()
    };
    (usage, description)
}

/// Metadata for a newly published application generation and its help endpoint.
pub fn localized_builtin_registrations(language: &Catalog) -> Vec<Registration> {
    let mut rows = builtin_registrations();
    if language.is_configured() {
        for row in rows.iter_mut().filter(|r| r.parent.is_none()) {
            let (usage, description) = help_fields(row, language);
            row.metadata.insert("parameters".into(), usage.into());
            row.metadata
                .insert("description".into(), description.into());
        }
    }
    rows
}

const SUDO_CHILDREN: &[&str] = &[
    "on", "off", "add", "remove", "list", "glist", "gaddu", "gdelu", "gaddp", "gdelp", "uaddp",
    "udelp", "grename",
];

struct Context<'a> {
    db: &'a Connection,
    event: &'a Event,
    registered: &'a [Registration],
    aliases: BTreeMap<String, String>,
    prefixes: Vec<String>,
    disabled: BTreeSet<String>,
    grants: Grants,
    language: Catalog,
    prefix: String,
}

impl Context<'_> {
    fn name<'a>(&'a self, command: &'a str, literal: bool) -> &'a str {
        if literal {
            command
        } else {
            self.aliases
                .get(command)
                .map(String::as_str)
                .unwrap_or(command)
        }
    }

    fn example(&self, command: &str, prefixes: &[String]) -> String {
        let name = self.name(command, command == "alias");
        let prefix = if self.prefix == "/" {
            "/"
        } else if prefixes.contains(&self.prefix) {
            &self.prefix
        } else {
            prefixes
                .iter()
                .find(|p| p.as_str() == ",")
                .or_else(|| prefixes.iter().find(|p| p.as_str() == "\u{ff0c}"))
                .unwrap_or(&prefixes[0])
        };
        let mut example = format!("{prefix}{name}");
        if prefix != "/"
            && prefixes
                .iter()
                .any(|p| p.len() > prefix.len() && example.starts_with(p))
        {
            let longest = prefixes
                .iter()
                .max_by_key(|s| s.len())
                .expect("validated prefixes are nonempty");
            example = format!("{longest}{name}");
        }
        example
    }

    fn help(&self, all: bool, requested: &str) -> String {
        let mut visible = BTreeMap::<String, Vec<&Registration>>::new();
        for row in self.registered {
            let Some(command) = &row.command else {
                continue;
            };
            if row.parent.is_some() || self.disabled.contains(command) {
                continue;
            }
            if !self.event.outgoing
                && (!row.sudo
                    || !permissions::permission_for(row).is_some_and(|p| self.grants.permits(&p)))
            {
                continue;
            }
            visible
                .entry(self.name(command, row.disallow_alias).to_owned())
                .or_default()
                .push(row);
        }
        let mut names = BTreeMap::new();
        for (name, entries) in visible {
            let duplicate = entries.len() > 1;
            for entry in entries {
                if duplicate {
                    let dialect = match entry.dialect {
                        Dialect::Pyro => "pyro",
                        Dialect::Modify => "modify",
                        Dialect::Pm => "pm",
                    };
                    names.insert(format!("{dialect}:{name}"), entry);
                }
                names.entry(name.clone()).or_insert(entry);
            }
        }
        let requested = requested.trim();
        if !requested.is_empty() {
            let Some((name, row)) = names
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(requested))
            else {
                let denied = !self.event.outgoing
                    && self.registered.iter().any(|r| {
                        r.parent.is_none()
                            && r.command.as_deref().is_some_and(|n| {
                                !self.disabled.contains(n)
                                    && self
                                        .name(n, r.disallow_alias)
                                        .eq_ignore_ascii_case(requested)
                            })
                    });
                let key = if denied {
                    "help_no_permission"
                } else {
                    "arg_error"
                };
                return self
                    .language
                    .text(key, "Unknown or unavailable command.")
                    .to_owned();
            };
            let (usage, description) = help_fields(row, &self.language);
            let example = format!("{}{name} {usage}", self.prefix);
            let heading = self.language.text("use_method", "");
            let mut lines = vec![if heading.is_empty() {
                example.trim_end().to_owned()
            } else {
                format!("{heading}: {}", example.trim_end())
            }];
            if !description.is_empty() {
                lines.push(description);
            }
            lines.push(format!(
                "{}: {}",
                self.language.text("need_permission", "Permission"),
                permissions::permission_for(row).unwrap_or_default()
            ));
            return lines.join("\n");
        }
        let only_plugins = !all && names.values().any(|row| !row.builtin);
        let list: Vec<_> = names
            .iter()
            .filter(|(_, row)| !only_plugins || !row.builtin)
            .map(|(name, _)| name.as_str())
            .collect();
        let help = self.example("help", &self.prefixes);
        let example = if self.language.is_configured() {
            format!("\"{help} <{}>\"", self.language.text("command", "command"))
        } else {
            format!("{help} COMMAND")
        };
        format!(
            "{}: {}\n{} {example} {}",
            self.language.text("help_list", "Commands"),
            list.join(", "),
            self.language.text("help_send", "Use"),
            self.language.text("help_see", "for details.")
        )
    }

    fn prefix(&self, args: &str) -> Result<String> {
        let words: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
        let mut active = self.prefixes.clone();
        let mut rejected = None;
        if let Some((action, values)) = words.split_first() {
            let changed = if values.is_empty()
                && !matches!(action.as_str(), "set" | "add" | "remove" | "reset")
            {
                legacy::change_prefixes(self.db, "set", &words)
            } else {
                legacy::change_prefixes(self.db, action, values)
            };
            match changed {
                Ok(values) => active = values,
                Err(e) if e.is::<InvalidInput>() => rejected = Some(e.to_string()),
                Err(e) => return Err(e),
            }
        }
        let hint = if rejected.is_some() || words.is_empty() {
            "prefix_usage"
        } else {
            "prefix_next"
        };
        let mut lines = Vec::new();
        if let Some(error) = &rejected {
            lines.push(self.language.text("prefix_invalid", error).to_owned());
        }
        if self.language.is_configured() {
            lines.push(
                self.language
                    .text("prefix_active", "Active command prefixes for all chats")
                    .to_owned(),
            );
            lines.push(active.join("  "));
        } else {
            lines.push(format!("Active prefixes: {}", active.join("  ")));
        }
        let template = self.language.text(
            hint,
            "{command} set PREFIX ... | add PREFIX ... | remove PREFIX ... | reset",
        );
        lines.push(template.replace("{command}", &self.example("prefix", &active)));
        Ok(lines.join("\n"))
    }

    fn health(&self, snapshot: &Value) -> String {
        let Some(fields) = snapshot
            .as_object()
            .filter(|_| self.language.is_configured())
        else {
            return snapshot.to_string();
        };
        let mut lines = vec![self
            .language
            .text("status_hint", "RustMaid running status")
            .to_owned()];
        for (field, value) in fields {
            let (key, display) = match (field.as_str(), value) {
                ("connected", Value::Bool(connected)) => {
                    let status = if *connected {
                        self.language.text("status_online", "online")
                    } else {
                        self.language.text("status_offline", "offline")
                    };
                    ("health_connection".to_owned(), status.to_owned())
                }
                ("uptime_seconds", Value::Number(seconds)) => {
                    ("status_uptime".into(), format!("{seconds} s"))
                }
                ("active_updates", value) => ("health_active".into(), value.to_string()),
                // Additional host counters keep their wire names when no catalog
                // label exists. Preserve every value from the supplied snapshot.
                (name, value) => (format!("health_{name}"), value.to_string()),
            };
            lines.push(format!("{}: {display}", self.language.text(&key, field)));
        }
        lines.join("\n")
    }

    fn status(&self, uptime: u64) -> String {
        let version = env!("CARGO_PKG_VERSION");
        if !self.language.is_configured() {
            return format!(
                "RustMaid {version}\nUptime: {uptime} s\nRegistered handlers: {}",
                self.registered.len()
            );
        }
        let commands = self
            .registered
            .iter()
            .filter(|r| r.command.is_some())
            .count();
        format!(
            "{}\n{}: {version}\n{}: {}\n{}: {uptime} s\n{}: {commands}",
            self.language.text("status_hint", "RustMaid running status"),
            self.language.text("status_pgm", "RustMaid version"),
            self.language.text("status_platform", "Host platform"),
            std::env::consts::OS,
            self.language.text("status_uptime", "Uptime"),
            self.language.text("command", "Commands")
        )
    }

    fn alias(&self, args: &str) -> Result<String> {
        let words: Vec<_> = args.split_whitespace().collect();
        match words.as_slice() {
            ["list"] => Ok(if self.aliases.is_empty() {
                "No aliases.".into()
            } else {
                self.aliases
                    .iter()
                    .map(|(from, to)| format!("{from} > {to}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
            ["set", name, spelling] => {
                if *name == "alias" {
                    return Err(invalid(
                        "The alias management command has a fixed spelling.",
                    ));
                }
                let conflict = self
                    .registered
                    .iter()
                    .filter(|r| r.parent.is_none())
                    .filter_map(|r| r.command.as_deref().map(|n| (r, n)))
                    .any(|(r, n)| {
                        n != *name
                            && self
                                .name(n, r.disallow_alias)
                                .eq_ignore_ascii_case(spelling)
                    });
                if conflict
                    || self
                        .aliases
                        .iter()
                        .any(|(n, a)| n != name && a.eq_ignore_ascii_case(spelling))
                {
                    return Err(invalid("That command spelling is already in use."));
                }
                config::set_alias(self.db, name, spelling)?;
                Ok(format!("{name} > {spelling}"))
            }
            ["del" | "remove", name] => {
                if self
                    .db
                    .execute("DELETE FROM pm_aliases WHERE command=?1", [name])?
                    == 0
                {
                    return Err(invalid("No such alias."));
                }
                Ok(format!("Removed alias for {name}."))
            }
            _ => Err(invalid(
                "Usage: alias list | set COMMAND ALIAS | del COMMAND",
            )),
        }
    }

    fn target(&self, explicit: Option<&str>) -> Result<i64> {
        let parse = |s: &str| {
            s.parse::<i64>()
                .ok()
                .filter(|id| *id != 0)
                .ok_or_else(|| invalid("Expected a nonzero numeric peer ID."))
        };
        if let Some(s) = explicit {
            return parse(s);
        }
        if let Some(raw) = self.event.raw.as_ref() {
            if let Some(id) = raw["reply_sender_id"]
                .as_i64()
                .or_else(|| {
                    raw.pointer("/reply_to_message/from_user/id")
                        .and_then(|v| v.as_i64())
                })
                .or_else(|| {
                    raw.pointer("/reply_to_message/sender_chat/id")
                        .and_then(|v| v.as_i64())
                })
            {
                return if id != 0 {
                    Ok(id)
                } else {
                    Err(invalid("Reply sender ID is unavailable."))
                };
            }
            if raw.get("reply_to_message_id").is_some_and(|v| !v.is_null())
                || raw.get("reply_to_message").is_some_and(|v| !v.is_null())
            {
                return Err(invalid(
                    "Reply sender ID is unavailable. Supply the intended peer ID.",
                ));
            }
        }
        if self.event.chat_id == 0 {
            return Err(invalid("Chat ID is unavailable."));
        }
        Ok(self.event.chat_id)
    }

    fn member_target(&self, explicit: Option<&str>) -> Result<i64> {
        let id = self.target(explicit)?;
        if !permissions::sudo_members(self.db)?.contains(&id) {
            return Err(invalid("The peer is not in the sudo list."));
        }
        Ok(id)
    }

    fn change_rule(&self, subject: &str, permission: &str, add: bool) -> Result<()> {
        if permission.contains('*') {
            let (sign, name) = permission
                .strip_prefix('-')
                .map_or(("", permission), |n| ("-", n));
            let (root, pattern) = name
                .split_once('.')
                .ok_or_else(|| invalid("Invalid wildcard permission."))?;
            if pattern.matches('*').count() != 1
                || !matches!(root, "system" | "modules" | "plugins" | "plugins_root")
            {
                return Err(invalid("Expected one wildcard inside a permission name."));
            }
            let regex = regex::Regex::new(&pattern.replace('*', "(?s:.*)"))
                .map_err(|_| invalid("Invalid permission pattern."))?;
            let matches: BTreeSet<_> = self
                .registered
                .iter()
                .filter_map(permissions::permission_for)
                .filter(|p| {
                    p.split_once('.')
                        .is_some_and(|(r, n)| r == root && regex.is_match(n))
                })
                .collect();
            if matches.is_empty() {
                return Err(invalid("No registered permissions match."));
            }
            for name in matches {
                permissions::rule(self.db, subject, &format!("{sign}{name}"), add)?;
            }
        } else {
            permissions::rule(self.db, subject, permission, add)?;
        }
        Ok(())
    }

    fn list_permissions(&self, subject: &str) -> Result<String> {
        let mut stmt = self.db.prepare(
            "SELECT permission, action, effect FROM pm_policy
            WHERE subject=?1 ORDER BY permission, action, effect",
        )?;
        let entries: Vec<_> = stmt
            .query_map([subject], |r| {
                let name: String = r.get(0)?;
                let action: String = r.get(1)?;
                let effect: String = r.get(2)?;
                let marker = if action == "ejection" { "-" } else { "" };
                Ok(if effect == "allow" {
                    format!("{marker}{name}")
                } else {
                    format!("{effect} {action} {name}")
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(entries.join(", "))
    }

    fn sudo(&self, args: &str) -> Result<String> {
        let words: Vec<_> = args.split_whitespace().collect();
        let Some((sub, rest)) = words.split_first() else {
            return Err(invalid("Use sudo list, on, off, add or remove."));
        };
        let sub = sub.to_ascii_lowercase();
        match (sub.as_str(), rest) {
            ("on" | "off", []) => {
                let on = sub == "on";
                permissions::enable_sudo(self.db, on)?;
                Ok(format!(
                    "Sudo is {}.",
                    if on { "enabled" } else { "disabled" }
                ))
            }
            ("add" | "remove", [] | [_]) => {
                let id = self.target(rest.first().copied())?;
                permissions::sudo_member(self.db, id, sub == "add")?;
                Ok(format!("Updated sudo membership for {id}."))
            }
            ("list", []) => {
                let mut lines = vec![format!(
                    "Sudo is {}.",
                    if permissions::sudo_enabled(self.db)? {
                        "enabled"
                    } else {
                        "disabled"
                    }
                )];
                let mut stmt = self
                    .db
                    .prepare("SELECT role FROM pm_roles WHERE subject=?1 ORDER BY role")?;
                for id in permissions::sudo_members(self.db)? {
                    let subject = id.to_string();
                    let roles: Vec<String> = stmt
                        .query_map([&subject], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    let rules = self.list_permissions(&subject)?;
                    lines.push(
                        format!("{id} {} {rules}", roles.join(" "))
                            .trim_end()
                            .to_owned(),
                    );
                }
                Ok(lines.join("\n"))
            }
            ("glist", [group]) => Ok(format!("{group}: {}", self.list_permissions(group)?)),
            ("gaddu" | "gdelu" | "uaddp" | "udelp", [value] | [value, _]) => {
                let subject = self.member_target(rest.get(1).copied())?.to_string();
                if sub.starts_with('g') {
                    permissions::role(self.db, &subject, value, sub == "gaddu")?;
                } else {
                    self.change_rule(&subject, value, sub == "uaddp")?;
                }
                Ok(format!("Updated policy for {subject}."))
            }
            ("gaddp" | "gdelp", [group, name] | [group, name, _]) => {
                self.member_target(rest.get(2).copied())?;
                self.change_rule(group, name, sub == "gaddp")?;
                Ok(format!("Updated policy for group {group}."))
            }
            ("grename", [old, new] | [old, new, _]) => {
                self.member_target(rest.get(2).copied())?;
                if !permissions::valid_field(old) || !permissions::valid_field(new) {
                    return Err(invalid("Invalid group name."));
                }
                if old != new {
                    self.db.execute("INSERT OR IGNORE INTO pm_roles SELECT subject, ?2 FROM pm_roles WHERE role=?1", params![old, new])?;
                    self.db
                        .execute("DELETE FROM pm_roles WHERE role=?1", [old])?;
                    self.db.execute("INSERT OR IGNORE INTO pm_policy SELECT ?2, permission, action, effect FROM pm_policy WHERE subject=?1", params![old, new])?;
                    self.db
                        .execute("DELETE FROM pm_policy WHERE subject=?1", [old])?;
                }
                Ok(format!("Group {old} renamed to {new}."))
            }
            _ => Err(invalid(
                "Invalid sudo arguments. Use help sudo to list the subcommands.",
            )),
        }
    }
}

impl Services {
    /// Standalone built-in dispatch, including authorization and topic-preserving responses.
    pub fn handle(&self, event: &Event) -> Result<Vec<Action>> {
        self.handle_command(event, None, &builtin_registrations(), None)
    }

    /// Invoke a built-in selected by the host. Validate its identity, arguments,
    /// authorization and current prefix inside the same transaction as a mutation.
    pub fn invoke_builtin(
        &self,
        event: &Event,
        handler: &str,
        arguments: &str,
        registered: &[Registration],
    ) -> Result<Vec<Action>> {
        self.handle_command(event, Some((handler, arguments)), registered, None)
    }

    /// Render the host's live health snapshot only after authorizing status.
    pub fn invoke_status_health(
        &self,
        event: &Event,
        arguments: &str,
        registered: &[Registration],
        snapshot: &Value,
    ) -> Result<Vec<Action>> {
        if arguments.trim() != "health" {
            return Ok(vec![]);
        }
        self.handle_command(
            event,
            Some(("status", arguments)),
            registered,
            Some(snapshot),
        )
    }

    fn handle_command(
        &self,
        event: &Event,
        expected: Option<(&str, &str)>,
        catalog: &[Registration],
        health: Option<&Value>,
    ) -> Result<Vec<Action>> {
        if !permissions::eligible_message(event)
            || event.text.is_empty()
            || (!event.outgoing && !event.text.starts_with('/'))
        {
            return Ok(vec![]);
        }
        enum Reply {
            Unmatched,
            Text(String),
            SystemInfo(Catalog),
        }
        let mut admitted = false;
        let run = |db: &Connection| -> Result<Reply> {
            if permissions::ignored(db, event.chat_id)? {
                return Ok(Reply::Unmatched);
            }
            let prefixes = legacy::prefixes(db)?;
            let aliases = config::aliases(db)?;
            let disabled = self.disabled(true)?;
            let entries = builtin_registrations();
            let grants = permissions::grants(db, event)?;
            let mut sudo = BTreeMap::new();
            if !event.outgoing && event.sender_id != 0 {
                let names = entries
                    .iter()
                    .filter(|r| r.sudo)
                    .filter_map(|r| {
                        let p = permissions::permission_for(r)?;
                        grants.permits(&p).then_some(p)
                    })
                    .collect();
                sudo.insert(event.sender_id, names);
            }
            let cfg = RouterConfig {
                prefixes: prefixes.clone(),
                aliases: aliases.clone(),
                owner_id: None,
                sudo_enabled: !sudo.is_empty(),
                sudo,
            };
            let router = Router::new(cfg, entries)?;
            let Some(call) = router.route(event).find(|call| {
                let row = &call.registration;
                let name = row.command.as_deref().unwrap_or_default();
                if row.handler == "sudo"
                    && call.arguments.split_whitespace().next().is_some_and(|s| {
                        SUDO_CHILDREN
                            .iter()
                            .any(|child| child.eq_ignore_ascii_case(s))
                    })
                {
                    // Child listeners carry their own system.on / system.add / ...
                    // permissions. The parent cannot stand in for a denied child.
                    return false;
                }
                !disabled.contains(name)
                    && !row.parent.as_ref().is_some_and(|p| disabled.contains(p))
                    && expected.is_none_or(|(handler, args)| {
                        row.handler == handler && call.arguments == args
                    })
            }) else {
                return Ok(Reply::Unmatched);
            };
            admitted = true;
            let language = if matches!(
                call.registration.handler.as_str(),
                "prefix" | "help" | "help_raw" | "status" | "time" | "lang" | "sysinfo"
            ) {
                self.language()?
            } else {
                Catalog::default()
            };
            let context = Context {
                db,
                event,
                registered: catalog,
                prefixes,
                aliases,
                disabled,
                grants,
                language,
                prefix: call.prefix,
            };
            let args = call.arguments.as_str();
            let text = match call.registration.handler.as_str() {
                "help" | "help_raw" => context.help(call.registration.handler == "help_raw", args),
                "status" => match health {
                    Some(snapshot) => context.health(snapshot),
                    None => context.status(self.0.started.elapsed().as_secs()),
                },
                "time" => crate::clock::render(
                    &self.clock_settings()?,
                    args,
                    &context.language,
                    jiff::Timestamp::now(),
                ),
                "lang" => self.language_command(args, &context.language)?,
                "sysinfo" => return Ok(Reply::SystemInfo(context.language)),
                "ping" => "Pong!".into(),
                "id" => {
                    let mut text = format!(
                        "Chat: {}\nSender: {}\nMessage: {}",
                        event.chat_id, event.sender_id, event.id
                    );
                    if let Some(topic) = event.topic_id {
                        text.push_str(&format!("\nTopic: {topic}"));
                    }
                    text
                }
                "prefix" => context.prefix(args)?,
                "alias" => context.alias(args)?,
                "sudo" => context.sudo(args)?,
                name if name.starts_with("sudo.") => {
                    let child = call
                        .registration
                        .command
                        .as_deref()
                        .expect("sudo child command");
                    context.sudo(&format!("{child} {args}"))?
                }
                _ => return Ok(Reply::Unmatched),
            };
            Ok(Reply::Text(text))
        };
        // A write transaction owns authorization, read/modify/write and commit.
        // Host-selected read-only commands do not contend for a SQLite writer.
        let mutating = expected.is_none_or(|(name, _)| {
            matches!(name, "prefix" | "alias" | "sudo" | "lang") || name.starts_with("sudo.")
        });
        let behavior = if mutating {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let result = self.transaction(behavior, Some(true), run);
        let text = match result {
            Ok(Reply::Unmatched) => return Ok(vec![]),
            Ok(Reply::Text(text)) => text,
            // OS and filesystem sampling must not hold the service database lock.
            Ok(Reply::SystemInfo(language)) => crate::sysinfo::render(&self.0.dir, &language),
            Err(error) if admitted && error.is::<InvalidInput>() => error.to_string(),
            Err(error) => return Err(error),
        };
        Ok(vec![event.response(text)])
    }
}
