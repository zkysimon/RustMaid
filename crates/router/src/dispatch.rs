use std::collections::HashSet;
use std::sync::Arc;
use std::vec::IntoIter;

use serde::{Deserialize, Serialize};

use crate::{Dialect, Registration};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Invocation {
    /// Index in the original registration list, including when wire metadata is opaque to Rust.
    pub slot: usize,
    pub registration: Arc<Registration>,
    /// Actual owner prefix or slash. Empty for a passive subscription.
    pub prefix: String,
    /// Original matched command spelling, excluding prefix and qualifier.
    pub matched_command: String,
    /// Unmodified capture after the command's first separating ASCII space.
    pub arguments: String,
    /// Splits on literal spaces, including empty interior and trailing fields.
    pub parameter: Vec<String>,
    pub sudo: bool,
    /// Effective group, including legacy sudo and Pyro edit offsets.
    pub priority: i64,
}

impl Invocation {
    /// Legacy child callbacks receive the child name prepended to the captured arguments.
    pub fn legacy_arguments(&self) -> std::borrow::Cow<'_, str> {
        if self.registration.parent.is_some() {
            let child = self.registration.command.as_deref().unwrap_or_default();
            return format!("{child} {}", self.arguments)
                .trim()
                .to_owned()
                .into();
        }
        self.arguments.as_str().into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Propagation {
    /// The handler's SDK filter rejected this event.
    Skipped,
    /// The callback explicitly continued propagation.
    Continue,
    /// The callback returned normally. Claim this command spelling and, for
    /// Pyro, close this priority group. Other SDKs continue to observe the update.
    Handled,
    /// Stop delivery of this update across all three dialects.
    Stop,
}

struct Pending {
    command_len: Option<usize>,
    pyro_group: Option<i64>,
    stop: bool,
}

/// Per-update delivery cursor. Call complete after each SDK filter/callback.
/// Advancing without a report treats the previous callback as handled.
pub struct Dispatch {
    candidates: IntoIter<Invocation>,
    pending: Option<Pending>,
    closed_pyro_group: Option<i64>,
    claimed_commands: HashSet<usize>,
    stopped: bool,
}

impl Dispatch {
    pub(crate) fn new(candidates: Vec<Invocation>) -> Self {
        Self {
            candidates: candidates.into_iter(),
            pending: None,
            closed_pyro_group: None,
            claimed_commands: HashSet::new(),
            stopped: false,
        }
    }

    pub fn complete(&mut self, outcome: Propagation) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if outcome == Propagation::Skipped {
            return;
        }
        if outcome == Propagation::Stop || pending.stop {
            self.stopped = true;
        } else if outcome == Propagation::Handled {
            self.claim(&pending);
        }
    }

    /// An invocation that failed may already have produced a side effect. Keep
    /// its command and Pyro group claimed while delivering unrelated callbacks.
    /// A transport error alone does not establish a global stop.
    pub fn failed(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.claim(&pending);
        }
    }

    fn claim(&mut self, pending: &Pending) {
        if let Some(length) = pending.command_len {
            // All spellings in one cursor are prefixes of the same command body.
            self.claimed_commands.insert(length);
        }
        if let Some(group) = pending.pyro_group {
            self.closed_pyro_group = Some(group);
        }
    }
}

impl Iterator for Dispatch {
    type Item = Invocation;

    fn next(&mut self) -> Option<Self::Item> {
        self.complete(Propagation::Handled);
        if self.stopped {
            return None;
        }
        for invocation in self.candidates.by_ref() {
            let row = &invocation.registration;
            if row.dialect == Dialect::Pyro && self.closed_pyro_group == Some(invocation.priority) {
                continue;
            }
            let command_len = row
                .command
                .as_ref()
                .map(|_| invocation.matched_command.len());
            if command_len.is_some_and(|len| self.claimed_commands.contains(&len)) {
                continue;
            }
            self.pending = Some(Pending {
                command_len,
                pyro_group: (row.dialect == Dialect::Pyro).then_some(invocation.priority),
                stop: row.stop || (row.parent.is_some() && !row.allow_parent),
            });
            return Some(invocation);
        }
        None
    }
}
