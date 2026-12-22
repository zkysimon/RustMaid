use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use fancy_regex::Regex;
use pagermaid_model::Event;

use crate::{Dialect, Dispatch, Invocation, Registration, RouterConfig, RouterError};

fn kind(name: &str) -> &str {
    match name {
        "new" | "new_message" => "message",
        "edit" | "edited_message" => "edited",
        other => other,
    }
}

fn matches_kind(subscription: &str, event: &str) -> bool {
    match kind(subscription) {
        "*" | "raw" => true,
        "messages" => matches!(event, "message" | "edited"),
        specific => specific == event,
    }
}

// One trie edge per input scalar, even for case equivalences such as ﬅ/ﬆ.
// Thus ß and ẞ can compare equal but neither can consume the two letters SS.
// Python's regex equivalence classes compare simple lowers with common
// uppercase mappings (including dotted/dotless I and final sigma).
fn fold(ch: char) -> [char; 3] {
    let mut key = ['\0'; 3];
    if ch.is_ascii() {
        key[0] = ch.to_ascii_lowercase();
    } else {
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        // Unicode full uppercase mappings have at most three code points.
        for (slot, upper) in key.iter_mut().zip(lower.to_uppercase()) {
            *slot = upper.to_lowercase().next().unwrap_or(upper);
        }
    }
    key
}

fn qualifier(body: &str) -> (Option<Dialect>, &str) {
    for (token, dialect) in [
        ("pyro:", Dialect::Pyro),
        ("modify:", Dialect::Modify),
        ("pm:", Dialect::Pm),
    ] {
        let mut chars = body.chars();
        if token
            .chars()
            .all(|expected| chars.next().map(fold) == Some(fold(expected)))
        {
            return (Some(dialect), chars.as_str());
        }
    }
    (None, body)
}

struct CommandText<'a> {
    original: &'a str,
    body: &'a str,
    prefix: &'a str,
    dialect: Option<Dialect>,
    sudo: bool,
}

impl<'a> CommandText<'a> {
    fn parse(config: &'a RouterConfig, event: &'a Event) -> Option<Self> {
        let me =
            event.outgoing || (event.sender_id != 0 && config.owner_id == Some(event.sender_id));
        let (prefix, body, sudo) = if let Some(body) = event.text.strip_prefix('/') {
            if me {
                return None;
            }
            ("/", body, true)
        } else {
            if !me {
                return None;
            }
            let prefix = config
                .prefixes
                .iter()
                .filter(|prefix| event.text.starts_with(prefix.as_str()))
                .max_by_key(|prefix| prefix.len())?;
            (prefix.as_str(), &event.text[prefix.len()..], false)
        };
        let (dialect, body) = qualifier(body);
        Some(Self {
            original: &event.text,
            body,
            prefix,
            dialect,
            sudo,
        })
    }
}

pub(crate) fn permitted(row: &Registration, grants: &BTreeSet<String>) -> bool {
    let Some(permission) = row.permission_name() else {
        return false;
    };
    let Some((root, name)) = permission.split_once('.') else {
        return false;
    };
    !name.is_empty()
        && !name.contains('.')
        && !grants.contains(&format!("-{permission}"))
        && (grants.contains(&permission)
            || grants.contains(root)
            || grants.contains(&format!("{root}.*")))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Owner {
    Builtin,
    Plugin(Dialect),
}

impl Owner {
    fn of(row: &Registration) -> Self {
        if row.builtin {
            Self::Builtin
        } else {
            Self::Plugin(row.dialect)
        }
    }

    // Arbitrate *before* filtering by permission, direction and update kind.
    // An inaccessible owner cannot donate its unqualified name to another SDK.
    fn choose(
        rows: &[usize],
        registrations: &[Arc<Registration>],
        text: &CommandText<'_>,
    ) -> Option<Self> {
        let has = |owner| rows.iter().any(|&id| Self::of(&registrations[id]) == owner);
        let pyro = Self::Plugin(Dialect::Pyro);
        let modify = Self::Plugin(Dialect::Modify);
        let pm = Self::Plugin(Dialect::Pm);
        match text.dialect {
            Some(Dialect::Pm) if !has(pm) && has(Self::Builtin) => Some(Self::Builtin),
            Some(dialect) => Some(Self::Plugin(dialect)),
            None if has(Self::Builtin) => Some(Self::Builtin),
            None => match (has(pyro), has(modify)) {
                (true, true) => match text.prefix {
                    "-" => Some(modify),
                    "," | "，" => Some(pyro),
                    _ => None,
                },
                (true, false) => Some(pyro),
                (false, true) => Some(modify),
                (false, false) => Some(pm),
            },
        }
    }
}

#[derive(Default)]
struct Node {
    edges: HashMap<[char; 3], usize>,
    rows: Vec<usize>,
}

const QUALIFIERS: &str = "(?:pyro:|mod[iİı]fy:|pm:)";

struct PatternRoute {
    owner: Regex,
    sudo: Regex,
    row: usize,
}

#[derive(Default)]
struct CommandIndex {
    nodes: Vec<Node>,
    patterns: Vec<PatternRoute>,
}

impl CommandIndex {
    fn insert(
        &mut self,
        name: &str,
        row: usize,
        legacy: bool,
        prefixes: &str,
    ) -> Result<(), RouterError> {
        if name.is_empty() {
            return Err(RouterError::Registration("empty command spelling".into()));
        }
        // Legacy registrations treat non-literal aliases as regular expressions.
        // SDK event filters and direct raw listeners run on the untouched event.
        if legacy && name.contains(['.', '^', '$', '*', '+', '?', '(', ')', '[', '{', '|', '\\']) {
            // Match against the entire, unmodified text. A lookbehind can see
            // the prefix, and \1 refers to the same prefix capture as in the SDK.
            let compile = |leading: &str| {
                Regex::new(&format!(r"(?i)\A{leading}(?:{name})(?= |\n?\z)")).map_err(|e| {
                    RouterError::Registration(format!("invalid command expression {name:?}: {e}"))
                })
            };
            self.patterns.push(PatternRoute {
                owner: compile(&format!("((?>(?-i:{prefixes})))(?>{QUALIFIERS}?)"))?,
                sudo: compile(&format!("(/(?>{QUALIFIERS}?))"))?,
                row,
            });
            return Ok(());
        }
        if self.nodes.is_empty() {
            self.nodes.push(Node::default());
        }
        let mut node = 0;
        for ch in name.chars().map(fold) {
            let next = self.nodes.len();
            let child = *self.nodes[node].edges.entry(ch).or_insert(next);
            if child == next {
                self.nodes.push(Node::default());
            }
            node = child;
        }
        self.nodes[node].rows.push(row);
        Ok(())
    }

    fn matches(&self, text: &CommandText<'_>) -> BTreeMap<usize, Vec<usize>> {
        let body = text.body;
        let mut matches = BTreeMap::<usize, Vec<usize>>::new();
        let mut node = 0;
        for (offset, ch) in body.char_indices() {
            let Some(child) = self.nodes.get(node).and_then(|n| n.edges.get(&fold(ch))) else {
                break;
            };
            node = *child;
            let end = offset + ch.len_utf8();
            let tail = &body[end..];
            let rows = &self.nodes[node].rows;
            if !rows.is_empty() && (tail.is_empty() || tail.starts_with(' ') || tail == "\n") {
                matches.entry(end).or_default().extend(rows);
            }
        }
        let start = text.original.len() - body.len();
        for route in &self.patterns {
            let pattern = if text.sudo { &route.sudo } else { &route.owner };
            if let Ok(Some(found)) = pattern.find(text.original) {
                matches
                    .entry(found.end() - start)
                    .or_default()
                    .push(route.row);
            }
        }
        matches
    }
}

pub(crate) struct Index {
    pub(crate) registrations: Vec<Arc<Registration>>,
    listeners: HashMap<String, Vec<usize>>,
    commands: CommandIndex,
    modify_parents: HashSet<(String, String)>,
}

impl Index {
    pub(crate) fn new(
        config: &RouterConfig,
        rows: impl Iterator<Item = Arc<Registration>>,
    ) -> Result<Self, RouterError> {
        let mut index = Self {
            registrations: Vec::new(),
            listeners: HashMap::new(),
            commands: CommandIndex::default(),
            modify_parents: HashSet::new(),
        };
        let mut prefixes: Vec<_> = config.prefixes.iter().collect();
        prefixes.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let expression = prefixes
            .into_iter()
            .map(|s| fancy_regex::escape(s))
            .collect::<Vec<_>>()
            .join("|");
        for row in rows {
            if row.plugin.is_empty() || row.handler.is_empty() || row.kind.is_empty() {
                return Err(RouterError::Registration(
                    "plugin, handler and kind must be nonempty".into(),
                ));
            }
            if row.builtin && row.dialect != Dialect::Pm {
                return Err(RouterError::Registration(
                    "builtins use the pm dialect".into(),
                ));
            }
            let id = index.registrations.len();
            if let Some(command) = row.command.as_deref() {
                if command.is_empty() {
                    return Err(RouterError::Registration(
                        "command must be nonempty or null".into(),
                    ));
                }
                let rename = |name: &str| -> String {
                    if !row.disallow_alias {
                        if let Some(alias) = config.aliases.get(name) {
                            return alias.clone();
                        }
                    }
                    name.to_owned()
                };
                let name = match row.parent.as_deref() {
                    Some("") => {
                        return Err(RouterError::Registration("empty parent command".into()))
                    }
                    Some(parent) => {
                        if row.dialect == Dialect::Modify {
                            index
                                .modify_parents
                                .insert((row.plugin.clone(), parent.to_owned()));
                        }
                        format!("{} {command}", rename(parent))
                    }
                    None if !row.disallow_alias && !config.aliases.contains_key(command) => {
                        // The legacy wire format may provide an already joined parent and child.
                        match command.split_once(' ') {
                            Some((parent, child)) => format!("{} {child}", rename(parent)),
                            None => command.to_owned(),
                        }
                    }
                    None => rename(command),
                };
                for spelling in std::iter::once(&name).chain(&row.aliases) {
                    index
                        .commands
                        .insert(spelling, id, row.dialect != Dialect::Pm, &expression)?;
                }
            } else {
                if row.parent.is_some() || !row.aliases.is_empty() {
                    return Err(RouterError::Registration(
                        "parent and aliases require a command".into(),
                    ));
                }
                let key = match kind(&row.kind) {
                    "raw" => "*",
                    other => other,
                };
                index.listeners.entry(key.to_owned()).or_default().push(id);
            }
            index.registrations.push(row);
        }
        Ok(index)
    }

    pub(crate) fn route(
        &self,
        config: &RouterConfig,
        event: &Event,
        enabled: &dyn Fn(&Registration) -> bool,
        allow_sudo: &dyn Fn(&Registration) -> bool,
    ) -> Dispatch {
        let event_kind = kind(&event.kind);
        let mut chosen = Vec::new();
        self.add_listeners(event_kind, enabled, &mut chosen);
        let command = CommandText::parse(config, event);
        let explicit_pm = command
            .as_ref()
            .is_some_and(|text| text.dialect == Some(Dialect::Pm));
        if let Some(command) = command {
            self.add_commands(&command, event_kind, enabled, allow_sudo, &mut chosen);
        }
        // Pyro's first=True inserts at the head, including legacy subcommands.
        let mut first_pyro = HashMap::new();
        for call in &chosen {
            if call.registration.dialect == Dialect::Pyro {
                let earliest = first_pyro.entry(call.priority).or_insert(call.slot);
                *earliest = (*earliest).min(call.slot);
            }
        }
        chosen.sort_by_key(|call| {
            let row = &call.registration;
            let within_group = if row.dialect == Dialect::Pyro
                && (row.first || (row.parent.is_some() && !row.allow_parent))
            {
                (first_pyro[&call.priority], false, usize::MAX - call.slot)
            } else {
                (call.slot, true, 0)
            };
            // A qualified native request must be able to produce its response
            // while the legacy process is frozen, even with a negative SDK group.
            (
                explicit_pm && row.command.is_none(),
                call.priority,
                within_group,
            )
        });
        Dispatch::new(chosen)
    }

    fn add_listeners(
        &self,
        event_kind: &str,
        enabled: &dyn Fn(&Registration) -> bool,
        chosen: &mut Vec<Invocation>,
    ) {
        let mut add = |key: &str| {
            for &id in self.listeners.get(key).into_iter().flatten() {
                let row = &self.registrations[id];
                if !enabled(row) {
                    continue;
                }
                chosen.push(Invocation {
                    slot: id,
                    registration: Arc::clone(row),
                    prefix: String::new(),
                    matched_command: String::new(),
                    arguments: String::new(),
                    parameter: Vec::new(),
                    sudo: false,
                    priority: i64::from(row.priority),
                });
            }
        };
        add("*");
        if event_kind != "*" {
            add(event_kind);
        }
        if matches!(event_kind, "message" | "edited") {
            add("messages");
        }
    }

    fn add_commands(
        &self,
        text: &CommandText<'_>,
        event_kind: &str,
        enabled: &dyn Fn(&Registration) -> bool,
        allow_sudo: &dyn Fn(&Registration) -> bool,
        chosen: &mut Vec<Invocation>,
    ) {
        let matches = self.commands.matches(text);
        let mut seen = HashSet::new();
        // Multiple aliases of one registration may match the same message.
        // Deliver one invocation, using its longest complete matching spelling.
        for (end, mut ids) in matches.into_iter().rev() {
            ids.retain(|id| enabled(&self.registrations[*id]));
            let Some(owner) = Owner::choose(&ids, &self.registrations, text) else {
                continue;
            };
            let tail = &text.body[end..];
            let raw = tail.strip_prefix(' ').unwrap_or(tail);
            for id in ids {
                let row = &self.registrations[id];
                if Owner::of(row) != owner
                    || !matches_kind(&row.kind, event_kind)
                    || (text.sudo && (!row.sudo || !allow_sudo(row)))
                    || !seen.insert(id)
                {
                    continue;
                }
                let name = row
                    .command
                    .as_deref()
                    .expect("command index contains commands");
                if row.dialect == Dialect::Modify
                    && !raw.is_empty()
                    && self
                        .modify_parents
                        .contains(&(row.plugin.clone(), name.to_owned()))
                {
                    continue;
                }
                let mut parameter = if raw.is_empty() {
                    Vec::new()
                } else {
                    raw.split(' ').map(str::to_owned).collect()
                };
                if row.parent.is_some() {
                    parameter.insert(0, name.to_owned());
                }
                let sudo = text.sudo;
                let mut priority = i64::from(row.priority);
                if row.builtin && row.need_admin {
                    priority = 0;
                } else if row.dialect != Dialect::Pm && priority == 0 {
                    priority = 1;
                }
                if row.dialect != Dialect::Pm {
                    priority += i64::from(sudo) * 50;
                    priority += i64::from(row.dialect == Dialect::Pyro && event_kind == "edited");
                }
                chosen.push(Invocation {
                    slot: id,
                    registration: Arc::clone(row),
                    prefix: text.prefix.to_owned(),
                    matched_command: text.body[..end].to_owned(),
                    arguments: raw.to_owned(),
                    parameter,
                    sudo,
                    priority,
                });
            }
        }
    }
}
