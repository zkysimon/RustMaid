mod legacy_help;
mod status;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use pagermaid_model::{Action, Event, FormattedText, TextStyle};
use pagermaid_router::{Dialect, Registration, Router, RouterConfig};
use rusqlite::{params, Connection, TransactionBehavior};

use crate::{
    config,
    i18n::Catalog,
    invalid, legacy,
    permissions::{self, Grants},
    InvalidInput, Services,
};

const PLUGIN: &str = "@pagermaid";

/// The live host's inputs for the in-chat status overview.
#[derive(Clone, Copy)]
pub struct StatusSnapshot {
    pub uptime_seconds: u64,
    pub connected: bool,
    pub telegram_tl_layer: i32,
}

/// An authorized command needs the sender of a Telegram reply. Resolve it
/// outside SQLite and repeat authorization before applying the change.
#[derive(Debug, thiserror::Error)]
#[error("Reply sender ID is unavailable. Supply the intended peer ID.")]
pub struct SudoReplyRequired;

impl SudoReplyRequired {
    pub fn message(self, language: &Catalog) -> String {
        language
            .text("sudo_reply_required", &self.to_string())
            .to_owned()
    }
}

fn status_field(text: &mut FormattedText, label: &str, value: &str) {
    text.push("\n");
    text.push(label);
    text.push(": ");
    text.styled(TextStyle::Code, value);
}

/// The plain service command and Telegram's detailed lookup share these fields.
pub fn message_ids(event: &Event, language: &Catalog) -> FormattedText {
    let mut text = FormattedText::new();
    for (index, (label, id)) in [
        (language.text("id_chat", "Chat"), event.chat_id),
        (language.text("id_sender", "Sender"), event.sender_id),
        (language.text("id_message", "Message"), event.id),
    ]
    .into_iter()
    .chain(
        event
            .topic_id
            .map(|id| (language.text("id_topic", "Topic"), id)),
    )
    .enumerate()
    {
        if index > 0 {
            text.push("\n");
        }
        text.styled(TextStyle::Bold, label);
        text.push(": ");
        text.styled(TextStyle::Code, &id.to_string());
    }
    text
}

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
        usage: "",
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
        description: "Measure Telegram RPC and message acknowledgement latency.",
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
    localized_builtin_registrations(&Catalog::default())
}

/// Metadata for a newly published application generation and its help endpoint.
pub fn localized_builtin_registrations(language: &Catalog) -> Vec<Registration> {
    let mut rows: Vec<_> = COMMANDS
        .iter()
        .map(|cmd| {
            let mut r = Registration::command(Dialect::Pm, PLUGIN, cmd.name, cmd.name);
            r.builtin = true;
            r.need_admin = cmd.permission.starts_with("system.");
            r.permission = Some(cmd.permission.to_owned());
            r.sudo = !permissions::owner_only(cmd.permission);
            r.disallow_alias = cmd.name == "alias";
            let (usage, description) = help_fields(&r, language);
            r.metadata.insert("parameters".into(), usage.into());
            r.metadata.insert("description".into(), description.into());
            r
        })
        .collect();
    for &sub in SUDO_CHILDREN {
        let mut row = Registration::command(Dialect::Pm, PLUGIN, format!("sudo.{sub}"), sub);
        row.builtin = true;
        row.parent = Some("sudo".to_owned());
        row.permission = Some(format!("system.{sub}"));
        row.need_admin = true;
        let fallback = match sub {
            "on" => "Enable sudo commands for authorized users and chats.",
            "off" => "Disable sudo commands without removing members.",
            "add" => {
                "Add a user or chat to the sudo list by ID, by reply or from the current chat."
            }
            "remove" => {
                "Remove a user or chat from the sudo list by ID, by reply or from the current chat."
            }
            "list" => {
                "Show sudo status, members, group memberships and individual permission rules."
            }
            "glist" => "List the permission rules for a sudo group.",
            "gaddu" => "Add a sudo member to a permission group.",
            "gdelu" => "Remove a sudo member from a permission group.",
            "gaddp" => "Add a permission rule to a sudo group.",
            "gdelp" => "Remove a permission rule from a sudo group.",
            "uaddp" => "Add a permission rule directly to a sudo member.",
            "udelp" => "Remove an individual permission rule from a sudo member.",
            "grename" => "Rename a sudo group and transfer its memberships and permission rules.",
            _ => unreachable!("unregistered sudo subcommand"),
        };
        let description = language.text(&format!("sudo_{sub}_des"), fallback);
        row.metadata
            .insert("description".into(), description.into());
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
    let usage = if usage.is_empty() || original == "apt" {
        // No-argument commands and apt's literal subcommand names come from the registration.
        usage.to_owned()
    } else {
        let translated = language.text(&format!("{original}_parameters"), usage);
        // Old instance catalogs wrote these optional counts and places as <required>.
        let old_label = translated
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .filter(|s| !s.is_empty() && !s.contains(['<', '>']));
        match (original, old_label) {
            ("time" | "re" | "selfprune", Some(label)) => format!("[{label}]"),
            _ => translated.to_owned(),
        }
    };
    // Older sysinfo_des entries name external programs. Use the native fields.
    let description = if row.plugin == PLUGIN && original == "sysinfo" && language.is_configured() {
        let fields = [
            language.text("status_platform", "Host platform"),
            language.text("status_release", "Kernel version"),
            language.text("status_uptime", "Uptime"),
            language.text("sysinfo_cpu", "CPU"),
            language.text("status_ram", "RAM Usage"),
            language.text("sysinfo_disk", "Disk"),
        ]
        .join(", ");
        language
            .text("sysinfo_native_des", "{fields}")
            .replace("{fields}", &fields)
    } else {
        language
            .text(&format!("{name}_des"), description)
            .to_owned()
    };
    (usage, description)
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
    verified_sudo_target: Option<i64>,
    sudo_labels: Option<&'a BTreeMap<i64, String>>,
}

/// Select a usable prefix for a command example or a reconstructed framework call.
pub fn command_example_prefix<'a>(
    preferred: &str,
    spelling: &str,
    prefixes: &'a [String],
) -> &'a str {
    if preferred == "/" {
        return "/";
    }
    let prefix = prefixes
        .iter()
        .find(|p| p.as_str() == preferred)
        .or_else(|| prefixes.iter().find(|p| p.as_str() == ","))
        .or_else(|| prefixes.iter().find(|p| p.as_str() == "\u{ff0c}"))
        .or_else(|| prefixes.first())
        .map_or(",", String::as_str);
    if prefixes.iter().any(|p| {
        p.strip_prefix(prefix)
            .is_some_and(|suffix| !suffix.is_empty() && spelling.starts_with(suffix))
    }) {
        // The longest configured prefix cannot be shadowed by another prefix.
        return prefixes.iter().max_by_key(|p| p.len()).unwrap().as_str();
    }
    prefix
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
        let prefix = command_example_prefix(&self.prefix, name, prefixes);
        format!("{prefix}{name}")
    }

    fn help(&self, all: bool, requested: &str) -> FormattedText {
        let mut groups = BTreeMap::new();
        for row in self.registered {
            let Some(command) = &row.command else {
                continue;
            };
            if row.parent.is_some() || self.disabled.contains(command) {
                continue;
            }
            let spelling = self.name(command, row.disallow_alias);
            let (_, entries) = groups
                .entry(spelling.to_ascii_lowercase())
                .or_insert_with(|| (spelling, Vec::new()));
            entries.push(row);
        }
        let mut names = BTreeMap::new();
        for (name, entries) in groups.values() {
            // A sudo denial cannot transfer ownership of this spelling to another plugin.
            let precedence = entries
                .iter()
                .map(|row| row.command_precedence())
                .min()
                .expect("each command group contains at least one registration");
            if let Some(&row) = entries.iter().find(|row| {
                row.command_precedence() == precedence
                    && (self.event.outgoing
                        || (row.sudo
                            && permissions::permission_for(row)
                                .is_some_and(|p| self.grants.permits(&p))))
            }) {
                names.insert(*name, row);
            }
        }
        let requested = requested.trim();
        if !requested.is_empty() {
            let Some((name, row)) = names
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(requested))
            else {
                let denied =
                    !self.event.outgoing && groups.contains_key(&requested.to_ascii_lowercase());
                let key = if denied {
                    "help_no_permission"
                } else {
                    "arg_error"
                };
                return self
                    .language
                    .text(key, "Unknown or unavailable command.")
                    .into();
            };
            let (usage, description) = help_fields(row, &self.language);
            let prefix = command_example_prefix(&self.prefix, name, &self.prefixes);
            let mut example = format!("{prefix}{name}");
            if !usage.is_empty() {
                example.push(' ');
                if row.builtin {
                    example.push_str(&usage);
                } else {
                    example.push_str(&legacy_help::placeholder_text(&usage));
                }
            }
            let mut text = FormattedText::new();
            text.styled(
                TextStyle::Bold,
                &format!("{}:", self.language.text("use_method", "Usage")),
            );
            text.push(" ");
            text.styled(TextStyle::Code, &example);
            text.push("\n");
            text.styled(
                TextStyle::Bold,
                &format!("{}:", self.language.text("need_permission", "Permission")),
            );
            text.push(" ");
            text.styled(
                TextStyle::Code,
                &permissions::permission_for(row).unwrap_or_default(),
            );
            if !description.is_empty() {
                text.push("\n");
                if row.builtin {
                    text.push(&description);
                } else {
                    legacy_help::append_description(&mut text, &description);
                }
            }
            return text;
        }
        let only_plugins = !all && names.values().any(|row| !row.builtin);
        let mut text = FormattedText::new();
        text.styled(
            TextStyle::Bold,
            &format!("{}:", self.language.text("help_list", "Commands")),
        );
        text.push("\n");
        for (index, (name, _)) in names
            .into_iter()
            .filter(|(_, row)| !only_plugins || !row.builtin)
            .enumerate()
        {
            if index > 0 {
                text.push(", ");
            }
            text.styled(TextStyle::Code, name);
        }
        let help = self.example("help", &self.prefixes);
        let example = if self.language.is_configured() {
            format!("\"{help} <{}>\"", self.language.text("command", "command"))
        } else {
            format!("{help} COMMAND")
        };
        text.push("\n");
        text.styled(
            TextStyle::Bold,
            &format!(
                "{} {example} {}",
                self.language.text("help_send", "Use"),
                self.language.text("help_see", "for details.")
            ),
        );
        text.push(if all { " " } else { "\n" });
        text.styled(
            TextStyle::TextLink("https://github.com/zkysimon/RustMaid".into()),
            self.language.text("help_source", "🖥 Source"),
        );
        if !all {
            text.push(" ");
            text.styled(
                TextStyle::TextLink("https://index.xtaolabs.com/".into()),
                self.language.text("help_plugin", "🔅 Plugins"),
            );
            text.push(" ");
            text.styled(
                TextStyle::TextLink(
                    "https://github.com/zkysimon/RustMaid/blob/main/crates/services/README.md"
                        .into(),
                ),
                self.language.text("help_module", "💠 Modules"),
            );
        }
        text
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

    fn alias(&self, args: &str) -> Result<FormattedText> {
        let words: Vec<_> = args.split_whitespace().collect();
        match words.as_slice() {
            ["list"] => {
                if self.aliases.is_empty() {
                    return Ok(self.language.text("alias_no", "No aliases.").into());
                }
                let mut text =
                    FormattedText::from(self.language.text("alias_list", "Command aliases:"));
                text.push("\n");
                for (from, to) in &self.aliases {
                    text.push("\n");
                    text.styled(TextStyle::Code, from);
                    text.push(" > ");
                    text.styled(TextStyle::Code, to);
                }
                Ok(text)
            }
            ["set", name, spelling] => {
                if *name == "alias" {
                    return Err(invalid(self.language.text(
                        "alias_fixed",
                        "The alias management command has a fixed spelling.",
                    )));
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
                    return Err(invalid(
                        self.language
                            .text("alias_exist", "That command spelling is already in use."),
                    ));
                }
                config::set_alias(self.db, name, spelling)
                    .map_err(|error| self.validation_error(error, "alias_invalid"))?;
                Ok(format!("{name} > {spelling}").into())
            }
            ["del" | "remove", name] => {
                if self
                    .db
                    .execute("DELETE FROM pm_aliases WHERE command=?1", [name])?
                    == 0
                {
                    return Err(invalid(
                        self.language.text("alias_no_exist", "No such alias."),
                    ));
                }
                Ok(self
                    .language
                    .text("alias_removed", "Removed alias for {command}.")
                    .replace("{command}", name)
                    .into())
            }
            _ => Err(invalid(format!(
                "{}: alias {}",
                self.language.text("use_method", "Usage"),
                self.language
                    .text("alias_parameters", "list | set COMMAND ALIAS | del COMMAND")
            ))),
        }
    }

    fn validation_error(&self, error: anyhow::Error, key: &str) -> anyhow::Error {
        if error.is::<InvalidInput>() {
            invalid(self.language.text(key, &error.to_string()))
        } else {
            error
        }
    }

    fn target(&self, explicit: Option<&str>) -> Result<i64> {
        let parse = |s: &str| {
            s.parse::<i64>().ok().filter(|id| *id != 0).ok_or_else(|| {
                invalid(
                    self.language
                        .text("sudo_invalid_id", "Expected a nonzero numeric peer ID."),
                )
            })
        };
        if let Some(s) = explicit {
            return parse(s);
        }
        if let Some(peer) = self.verified_sudo_target {
            return Ok(peer);
        }
        if let Some(raw) = self.event.raw.as_ref() {
            if raw.get("tl").is_some() {
                return Err(SudoReplyRequired.into());
            }
            if [
                "reply_to_message_id",
                "reply_to_message",
                "reply_sender_id",
                "reply_to_peer_id",
            ]
            .iter()
            .any(|key| raw.get(*key).is_some_and(|value| !value.is_null()))
            {
                return Err(invalid(SudoReplyRequired.message(&self.language)));
            }
        }
        if self.event.chat_id == 0 {
            return Err(invalid(
                self.language
                    .text("sudo_no_chat", "Chat ID is unavailable."),
            ));
        }
        Ok(self.event.chat_id)
    }

    fn missing_member(&self, id: i64) -> FormattedText {
        let mut text = FormattedText::new();
        text.styled(
            TextStyle::Italic,
            self.language
                .text("sudo_no", "The peer is not in the sudo list."),
        );
        text.push(" ");
        text.styled(TextStyle::Code, &id.to_string());
        text
    }

    fn update_member_policy(
        &self,
        explicit: Option<&str>,
        update: impl FnOnce(i64) -> Result<String>,
    ) -> Result<FormattedText> {
        let id = self.target(explicit)?;
        if !permissions::sudo_members(self.db)?.contains(&id) {
            return Ok(self.missing_member(id));
        }
        Ok(update(id)?.into())
    }

    fn change_rule(&self, subject: &str, permission: &str, add: bool) -> Result<()> {
        if permission.contains('*') {
            let (sign, name) = permission
                .strip_prefix('-')
                .map_or(("", permission), |n| ("-", n));
            let (root, pattern) = name.split_once('.').ok_or_else(|| {
                invalid(
                    self.language
                        .text("sudo_invalid_pattern", "Invalid wildcard permission."),
                )
            })?;
            if pattern.matches('*').count() != 1
                || !matches!(root, "system" | "modules" | "plugins" | "plugins_root")
            {
                return Err(invalid(self.language.text(
                    "sudo_invalid_pattern",
                    "Expected one wildcard inside a permission name.",
                )));
            }
            let regex = regex::Regex::new(&pattern.replace('*', "(?s:.*)")).map_err(|_| {
                invalid(
                    self.language
                        .text("sudo_invalid_pattern", "Invalid permission pattern."),
                )
            })?;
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
                return Err(invalid(
                    self.language
                        .text("sudo_no_match", "No registered permissions match."),
                ));
            }
            for name in matches {
                permissions::rule(self.db, subject, &format!("{sign}{name}"), add)
                    .map_err(|error| self.validation_error(error, "sudo_invalid_permission"))?;
            }
        } else {
            permissions::rule(self.db, subject, permission, add)
                .map_err(|error| self.validation_error(error, "sudo_invalid_permission"))?;
        }
        Ok(())
    }

    fn list_permissions(&self, subject: &str) -> Result<Vec<String>> {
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
        Ok(entries)
    }

    fn sudo_state(&self, enabled: bool) -> &str {
        if enabled {
            self.language.text("sudo_has_enabled", "Sudo is enabled.")
        } else {
            self.language.text("sudo_has_disabled", "Sudo is disabled.")
        }
    }

    fn sudo_usage(&self) -> FormattedText {
        let mut text = FormattedText::new();
        let label = self.language.text("use_method", "Usage");
        text.styled(TextStyle::Bold, &format!("{label}:"));
        text.push(" ");
        let command = self.example("sudo", &self.prefixes);
        text.styled(
            TextStyle::Code,
            &format!("{command} {}", SUDO_CHILDREN.join("|")),
        );
        text
    }

    fn sudo(&self, args: &str) -> Result<FormattedText> {
        let words: Vec<_> = args.split_whitespace().collect();
        let Some((sub, rest)) = words.split_first() else {
            return Ok(self.sudo_usage());
        };
        let sub = sub.to_ascii_lowercase();
        match (sub.as_str(), rest) {
            ("on" | "off", []) => {
                let on = sub == "on";
                let was_enabled = permissions::sudo_enabled(self.db)?;
                permissions::enable_sudo(self.db, on)?;
                if was_enabled == on {
                    return Ok(self.sudo_state(on).into());
                }
                let mut text = FormattedText::new();
                let state = if on {
                    self.language.text("sudo_enable", "Sudo is enabled.")
                } else {
                    self.language.text("sudo_disable", "Sudo is disabled.")
                };
                text.styled(TextStyle::Italic, state);
                if permissions::sudo_members(self.db)?.is_empty() {
                    text.push("\n");
                    text.styled(
                        TextStyle::Bold,
                        self.language
                            .text("sudo_no_sudo", "No sudo administrators have been added."),
                    );
                }
                Ok(text)
            }
            ("add" | "remove", [] | [_]) => {
                let id = self.target(rest.first().copied())?;
                if sub == "remove" && !permissions::sudo_members(self.db)?.contains(&id) {
                    return Ok(self.missing_member(id));
                }
                permissions::sudo_member(self.db, id, sub == "add")?;
                let mut text = FormattedText::new();
                let key = match (sub.as_str(), id > 0) {
                    ("add", true) => "sudo_add",
                    ("add", false) => "sudo_add_chat",
                    (_, true) => "sudo_remove",
                    (_, false) => "sudo_remove_chat",
                };
                text.styled(
                    TextStyle::Italic,
                    self.language.text(key, "Updated sudo membership for"),
                );
                text.push(" ");
                text.styled(TextStyle::Code, &id.to_string());
                Ok(text)
            }
            ("list", []) => {
                let mut text = FormattedText::new();
                text.styled(
                    TextStyle::Bold,
                    self.language.text("sudo_list", "Sudo administrators:"),
                );
                text.push("\n");
                text.push(self.sudo_state(permissions::sudo_enabled(self.db)?));
                let members = permissions::sudo_members(self.db)?;
                if members.is_empty() {
                    text.push("\n");
                    text.styled(
                        TextStyle::Italic,
                        self.language
                            .text("sudo_no_one", "No sudo administrators have been added."),
                    );
                    return Ok(text);
                }
                let mut stmt = self
                    .db
                    .prepare("SELECT role FROM pm_roles WHERE subject=?1 ORDER BY role")?;
                for id in members {
                    let subject = id.to_string();
                    let roles: Vec<String> = stmt
                        .query_map([&subject], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    text.push("\n• ");
                    if let Some(label) = self.sudo_labels.and_then(|labels| labels.get(&id)) {
                        text.push(label);
                        text.push(" ");
                    }
                    text.styled(TextStyle::Code, &subject);
                    if !roles.is_empty() {
                        text.push(" - ");
                        text.push(&roles.join(" "));
                    }
                    for rule in self.list_permissions(&subject)? {
                        text.push("\n    • ");
                        text.push(&rule);
                    }
                }
                Ok(text)
            }
            ("glist", [group]) => {
                let rules = self.list_permissions(group)?;
                let mut text = FormattedText::new();
                if rules.is_empty() {
                    let empty = self
                        .language
                        .text("sudo_group_list_no", "No group permissions.");
                    text.styled(TextStyle::Italic, &format!("{group}: {empty}"));
                } else {
                    let heading = self.language.text("sudo_group_list", "permissions:");
                    text.styled(TextStyle::Bold, &format!("{group} {heading}"));
                    for rule in rules {
                        text.push("\n  • ");
                        text.styled(TextStyle::Code, &rule);
                    }
                }
                Ok(text)
            }
            ("gaddu" | "gdelu" | "uaddp" | "udelp", [value] | [value, _]) => self
                .update_member_policy(rest.get(1).copied(), |id| {
                    let subject = id.to_string();
                    if sub.starts_with('g') {
                        permissions::role(self.db, &subject, value, sub == "gaddu")
                            .map_err(|error| self.validation_error(error, "sudo_invalid_group"))?;
                    } else {
                        self.change_rule(&subject, value, sub == "uaddp")?;
                    }
                    Ok(self
                        .language
                        .text("sudo_policy_updated", "Updated policy for {subject}.")
                        .replace("{subject}", &subject))
                }),
            ("gaddp" | "gdelp", [group, name] | [group, name, _]) => {
                self.update_member_policy(rest.get(2).copied(), |_| {
                    self.change_rule(group, name, sub == "gaddp")?;
                    Ok(self
                        .language
                        .text("sudo_group_updated", "Updated policy for group {group}.")
                        .replace("{group}", group))
                })
            }
            ("grename", [old, new] | [old, new, _]) => {
                self.update_member_policy(rest.get(2).copied(), |_| {
                    if !permissions::valid_field(old) || !permissions::valid_field(new) {
                        return Err(invalid(
                            self.language
                                .text("sudo_invalid_group", "Invalid group name."),
                        ));
                    }
                    if old != new {
                        self.db.execute(
                            "INSERT OR IGNORE INTO pm_roles
                             SELECT subject, ?2 FROM pm_roles WHERE role=?1",
                            params![old, new],
                        )?;
                        self.db
                            .execute("DELETE FROM pm_roles WHERE role=?1", [old])?;
                        self.db.execute(
                            "INSERT OR IGNORE INTO pm_policy
                             SELECT ?2, permission, action, effect FROM pm_policy WHERE subject=?1",
                            params![old, new],
                        )?;
                        self.db
                            .execute("DELETE FROM pm_policy WHERE subject=?1", [old])?;
                    }
                    if self.language.is_configured() {
                        Ok(format!(
                            "{} {old} → {new}",
                            self.language
                                .text("sudo_group_rename_per", "Renamed group:")
                        ))
                    } else {
                        Ok(format!("Group {old} renamed to {new}."))
                    }
                })
            }
            _ => Ok(self.sudo_usage()),
        }
    }
}

impl Services {
    /// Standalone built-in dispatch, including authorization and topic-preserving responses.
    pub fn handle(&self, event: &Event) -> Result<Vec<Action>> {
        self.handle_command(event, None, &builtin_registrations(), None, None, None)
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
        self.handle_command(
            event,
            Some((handler, arguments)),
            registered,
            None,
            None,
            None,
        )
    }

    /// Complete a previously admitted sudo command with the target verified by
    /// the account transport. The original packet is routed again in the write transaction.
    pub fn invoke_sudo_with_target(
        &self,
        event: &Event,
        handler: &str,
        arguments: &str,
        registered: &[Registration],
        peer: i64,
    ) -> Result<Vec<Action>> {
        anyhow::ensure!(
            handler.starts_with("sudo.") && peer != 0,
            "invalid sudo target"
        );
        self.handle_command(
            event,
            Some((handler, arguments)),
            registered,
            None,
            Some(peer),
            None,
        )
    }

    /// Supply the live host context only to an authorized status invocation.
    pub fn invoke_status(
        &self,
        event: &Event,
        arguments: &str,
        registered: &[Registration],
        snapshot: StatusSnapshot,
    ) -> Result<Vec<Action>> {
        self.handle_command(
            event,
            Some(("status", arguments)),
            registered,
            Some(snapshot),
            None,
            None,
        )
    }

    /// Render a freshly authorized list with labels from the active account.
    /// Labels only decorate existing numeric membership; they never select peers.
    pub fn invoke_sudo_list_with_labels(
        &self,
        event: &Event,
        arguments: &str,
        registered: &[Registration],
        labels: &BTreeMap<i64, String>,
    ) -> Result<Vec<Action>> {
        self.handle_command(
            event,
            Some(("sudo.list", arguments)),
            registered,
            None,
            None,
            Some(labels),
        )
    }

    fn handle_command(
        &self,
        event: &Event,
        expected: Option<(&str, &str)>,
        catalog: &[Registration],
        snapshot: Option<StatusSnapshot>,
        verified_sudo_target: Option<i64>,
        sudo_labels: Option<&BTreeMap<i64, String>>,
    ) -> Result<Vec<Action>> {
        if !permissions::eligible_message(event)
            || event.text.is_empty()
            || (!event.outgoing && !event.text.starts_with('/'))
        {
            return Ok(vec![]);
        }
        enum Reply {
            Unmatched,
            Text(FormattedText),
            Help(FormattedText),
            Status(Catalog),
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
            let handler = call.registration.handler.as_str();
            let language = match handler {
                "ping" => Catalog::default(),
                _ => self.language()?,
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
                verified_sudo_target,
                sudo_labels,
            };
            let args = call.arguments.as_str();
            let text = match handler {
                "help" | "help_raw" => {
                    return Ok(Reply::Help(context.help(handler == "help_raw", args)));
                }
                "status" => return Ok(Reply::Status(context.language)),
                "time" => crate::clock::render(
                    &self.clock_settings()?,
                    args,
                    &context.language,
                    jiff::Timestamp::now(),
                ),
                "lang" => self.language_command(args, &context.language)?,
                "sysinfo" => return Ok(Reply::SystemInfo(context.language)),
                "ping" => "Pong!".into(),
                "id" => message_ids(event, &context.language),
                "prefix" => context.prefix(args)?.into(),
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
            matches!(name, "prefix" | "alias" | "sudo" | "lang")
                || (name.starts_with("sudo.") && name != "sudo.list")
        });
        let behavior = if mutating {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let result = self.transaction(behavior, Some(true), run);
        let action = match result {
            Ok(Reply::Unmatched) => return Ok(vec![]),
            Ok(Reply::Text(text)) => event.formatted_response(text),
            Ok(Reply::Help(help)) => event.formatted_response(help).no_link_preview(),
            // OS and filesystem sampling must not hold the service database lock.
            Ok(Reply::Status(language)) => {
                event.formatted_response(status::render(&language, catalog, snapshot))
            }
            Ok(Reply::SystemInfo(language)) => {
                event.formatted_response(crate::sysinfo::render(&self.0.dir, &language))
            }
            Err(error) if admitted && expected.is_none() && error.is::<SudoReplyRequired>() => {
                event.response(SudoReplyRequired.message(&self.language()?))
            }
            Err(error) if admitted && error.is::<InvalidInput>() => {
                event.response(error.to_string())
            }
            Err(error) => return Err(error),
        };
        Ok(vec![action])
    }
}
