use std::collections::BTreeMap;

use anyhow::{ensure, Result};
use pagermaid_model::Event;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_KEYS: usize = 64;
pub(crate) const MAX_TIMERS: usize = 64;
pub(crate) const MAX_KEY_BYTES: usize = 128;
pub(crate) const MAX_VALUE_BYTES: usize = 16 * 1024;
pub(crate) const MAX_MAP_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: i64,
    pub outgoing: bool,
    pub topic_id: Option<i64>,
}

impl From<&Event> for Origin {
    fn from(event: &Event) -> Self {
        Self {
            id: event.id,
            chat_id: event.chat_id,
            sender_id: event.sender_id,
            outgoing: event.outgoing,
            topic_id: event.topic_id,
        }
    }
}

impl Origin {
    pub fn timer_event(self) -> Event {
        Event {
            id: self.id,
            chat_id: self.chat_id,
            sender_id: self.sender_id,
            outgoing: self.outgoing,
            topic_id: self.topic_id,
            kind: "timer".into(),
            text: String::new(),
            raw: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Timer {
    pub deadline_ms: u64,
    pub origin: Origin,
}

/// Host-owned, JSON-serializable per-plugin state. Deadlines are Unix epoch
/// milliseconds. Persist this in the application's data directory if required.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub(crate) plugin_id: String,
    pub(crate) settings: BTreeMap<String, String>,
    pub(crate) kv: BTreeMap<String, String>,
    pub(crate) timers: BTreeMap<String, Timer>,
}

impl Checkpoint {
    pub(crate) fn empty(plugin_id: &str) -> Self {
        Self {
            plugin_id: plugin_id.to_owned(),
            settings: BTreeMap::new(),
            kv: BTreeMap::new(),
            timers: BTreeMap::new(),
        }
    }

    pub(crate) fn validate(&self, expected_id: &str) -> Result<()> {
        ensure!(
            self.plugin_id == expected_id,
            "checkpoint belongs to another plugin"
        );
        validate_map(&self.kv)?;
        validate_map(&self.settings)?;
        ensure!(self.timers.len() <= MAX_TIMERS, "too many pending timers");
        for key in self.timers.keys() {
            validate_key(key)?;
        }
        Ok(())
    }
}

/// Validate a key accepted by the v1 host storage imports.
pub fn validate_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.chars().any(char::is_control),
        "invalid key (expected 1..={MAX_KEY_BYTES} UTF-8 bytes without control characters)"
    );
    Ok(())
}

fn map_bytes(map: &BTreeMap<String, String>) -> usize {
    map.iter().map(|(k, v)| k.len() + v.len()).sum()
}

/// Validate the entry count and UTF-8 byte limits for a v1 host map.
pub fn validate_map(map: &BTreeMap<String, String>) -> Result<()> {
    ensure!(map.len() <= MAX_KEYS, "too many entries");
    for (key, value) in map {
        validate_key(key)?;
        ensure!(value.len() <= MAX_VALUE_BYTES, "value is too large");
    }
    ensure!(map_bytes(map) <= MAX_MAP_BYTES, "map byte quota exceeded");
    Ok(())
}

pub(crate) fn put_value(
    map: &mut BTreeMap<String, String>,
    key: String,
    value: String,
) -> Result<()> {
    validate_key(&key)?;
    ensure!(value.len() <= MAX_VALUE_BYTES, "value is too large");
    let previous = map.get(&key);
    ensure!(
        previous.is_some() || map.len() < MAX_KEYS,
        "too many entries"
    );
    let old_bytes = previous.map_or(0, |old| key.len() + old.len());
    ensure!(
        map_bytes(map) - old_bytes + key.len() + value.len() <= MAX_MAP_BYTES,
        "map byte quota exceeded"
    );
    map.insert(key, value);
    Ok(())
}
