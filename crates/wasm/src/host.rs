use std::collections::BTreeSet;

use anyhow::{ensure, Context, Result};
use pagermaid_model::Action;
use serde_json::{json, Value};
use wasmtime::{StoreLimits, StoreLimitsBuilder};

use crate::{
    bindings::pagermaid::plugin::{host, types},
    state::{put_value, validate_key, Checkpoint, Origin, Timer, MAX_TIMERS},
    Capability,
};

pub(crate) const MEMORY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HOST_CALLS: usize = 64;
const MAX_ACTIONS: usize = 16;
const MAX_ACTION_TEXT_BYTES: usize = 16 * 1024;
const MAX_DELAY_MS: u64 = 366 * 24 * 60 * 60 * 1_000;

pub(crate) struct StoreData {
    pub limits: StoreLimits,
    pub state: Checkpoint,
    pub actions: Vec<Action>,
    pub origin: Option<Origin>,
    capabilities: BTreeSet<Capability>,
    calls_left: usize,
    now_ms: u64,
}

impl StoreData {
    pub fn new(capabilities: BTreeSet<Capability>, state: Checkpoint, now_ms: u64) -> Self {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MEMORY_BYTES)
            .memories(1)
            .table_elements(4096)
            .tables(4)
            .instances(8)
            .trap_on_grow_failure(true)
            .build();
        Self {
            limits,
            capabilities,
            state,
            now_ms,
            actions: Vec::new(),
            origin: None,
            calls_left: MAX_HOST_CALLS,
        }
    }

    fn authorize(&mut self, capability: Capability) -> Result<Origin> {
        self.calls_left = self
            .calls_left
            .checked_sub(1)
            .context("host call budget exhausted")?;
        let origin = self
            .origin
            .context("host calls require an active dispatch")?;
        ensure!(
            self.capabilities.contains(&capability),
            "plugin lacks capability '{}'",
            capability.as_str()
        );
        Ok(origin)
    }
}

impl types::Host for StoreData {}

type GuestResult<T> = Result<Result<T, String>>;

impl host::Host for StoreData {
    fn emit(&mut self, operation: types::Action) -> GuestResult<()> {
        use types::Action as Op;
        let (capability, text) = match operation {
            Op::Reply(text) => (Capability::Reply, text),
            Op::Edit(text) => (Capability::Edit, text),
            Op::Send(text) => (Capability::Send, text),
            Op::Delete => (Capability::Delete, String::new()),
        };
        let origin = self.authorize(capability)?;
        ensure!(self.actions.len() < MAX_ACTIONS, "action budget exhausted");
        ensure!(
            text.len() <= MAX_ACTION_TEXT_BYTES,
            "action text exceeds byte limit"
        );
        self.actions.push(Action {
            op: capability.as_str().to_owned(),
            chat_id: origin.chat_id,
            message_id: if capability == Capability::Send {
                None
            } else {
                Some(origin.id)
            },
            text,
            extra: origin
                .topic_id
                .map_or(Value::Null, |id| json!({ "topic_id": id })),
        });
        Ok(Ok(()))
    }

    fn kv_get(&mut self, key: String) -> GuestResult<Option<String>> {
        self.authorize(Capability::Kv)?;
        validate_key(&key)?;
        Ok(Ok(self.state.kv.get(&key).cloned()))
    }

    fn kv_put(&mut self, key: String, value: String) -> GuestResult<()> {
        self.authorize(Capability::Kv)?;
        Ok(put_value(&mut self.state.kv, key, value).map_err(|error| error.to_string()))
    }

    fn kv_delete(&mut self, key: String) -> GuestResult<()> {
        self.authorize(Capability::Kv)?;
        validate_key(&key)?;
        self.state.kv.remove(&key);
        Ok(Ok(()))
    }

    fn setting_get(&mut self, key: String) -> GuestResult<Option<String>> {
        self.authorize(Capability::Settings)?;
        validate_key(&key)?;
        Ok(Ok(self.state.settings.get(&key).cloned()))
    }

    fn timer_set(&mut self, key: String, delay_ms: u64) -> GuestResult<()> {
        let origin = self.authorize(Capability::Timers)?;
        validate_key(&key)?;
        if !(1..=MAX_DELAY_MS).contains(&delay_ms) {
            return Ok(Err(format!(
                "timer delay must be 1..={MAX_DELAY_MS} milliseconds"
            )));
        }
        if self.state.timers.len() >= MAX_TIMERS && !self.state.timers.contains_key(&key) {
            return Ok(Err("too many pending timers".into()));
        }
        let deadline_ms = self
            .now_ms
            .checked_add(delay_ms)
            .context("timer deadline overflow")?;
        self.state.timers.insert(
            key,
            Timer {
                deadline_ms,
                origin,
            },
        );
        Ok(Ok(()))
    }

    fn timer_cancel(&mut self, key: String) -> GuestResult<()> {
        self.authorize(Capability::Timers)?;
        validate_key(&key)?;
        self.state.timers.remove(&key);
        Ok(Ok(()))
    }
}
