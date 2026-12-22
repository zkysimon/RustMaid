//! Synchronous, fuel-metered host for the PagerMaid v1 component interface.
//! A plugin package is a directory containing `plugin.toml` and `plugin.wasm`.

mod host;
mod manifest;
mod state;

pub use manifest::{Capability, Metadata, API_VERSION, COMPONENT_FILE, MANIFEST_FILE};
pub use state::{
    validate_key as validate_setting_key, validate_map as validate_settings, Checkpoint,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use pagermaid_model::{Action, Event};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use wasmtime::{
    component::{Component, HasSelf, Linker},
    Config, Engine, Store,
};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../plugin-sdk/wit",
        world: "plugin",
        imports: { default: trappable },
    });
}

use bindings::pagermaid::plugin::types::{Event as GuestEvent, Trigger};
use host::{StoreData, MEMORY_BYTES};
use manifest::{package_directory, read_package_file, MAX_COMPONENT_BYTES};
use state::{validate_map, Origin};

const FUEL: u64 = 4_000_000;
const MAX_EVENT_TEXT_BYTES: usize = 64 * 1024;
const MAX_RAW_BYTES: usize = 256 * 1024;

pub struct Plugin {
    directory: PathBuf,
    metadata: Metadata,
    grants: BTreeSet<Capability>,
    compiled: bindings::PluginPre<StoreData>,
    state: Mutex<Checkpoint>,
}

impl Plugin {
    /// Load a locally approved manifest. The listed capabilities become the
    /// maximum grants for subsequent reloads of this handle.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_package(path.as_ref(), None)
    }

    /// Load only if all requested capabilities appear in the operator's grants.
    pub fn load_with_grants(
        path: impl AsRef<Path>,
        grants: impl IntoIterator<Item = Capability>,
    ) -> Result<Self> {
        Self::load_package(path.as_ref(), Some(grants.into_iter().collect()))
    }

    fn load_package(path: &Path, grants: Option<BTreeSet<Capability>>) -> Result<Self> {
        let directory = package_directory(path)?;
        let metadata = Metadata::from_directory(&directory)?;
        let grants = grants.unwrap_or_else(|| metadata.capabilities.iter().copied().collect());
        let mut config = Config::new();
        config
            .wasm_component_model(true)
            .consume_fuel(true)
            .max_wasm_stack(256 * 1024)
            .memory_reservation(MEMORY_BYTES as u64)
            .memory_reservation_for_growth(0);
        let engine = Engine::new(&config)?;
        let compiled = compile(&engine, &directory, &metadata, &grants)?;
        let state = Mutex::new(Checkpoint::empty(&metadata.id));
        Ok(Self {
            directory,
            metadata,
            grants,
            compiled,
            state,
        })
    }

    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Replace code and registration metadata only after the candidate passes
    /// linking, identity, and permission checks. Existing KV and settings survive.
    pub fn reload(&mut self) -> Result<()> {
        let metadata = Metadata::from_directory(&self.directory)?;
        ensure!(
            metadata.id == self.metadata.id,
            "reload cannot change plugin id"
        );
        let compiled = compile(
            self.compiled.engine(),
            &self.directory,
            &metadata,
            &self.grants,
        )?;
        if !metadata.capabilities.contains(&Capability::Timers) {
            self.state
                .get_mut()
                .map_err(|_| anyhow!("plugin state lock poisoned"))?
                .timers
                .clear();
        }
        self.compiled = compiled;
        self.metadata = metadata;
        Ok(())
    }

    /// Convenience entry point for standalone callers. For outgoing messages
    /// recognizes a simple prefixed command, otherwise delivers a subscribed event.
    /// An application with configured routing calls the two explicit methods below.
    pub fn dispatch(&self, event: &Event) -> Result<Vec<Action>> {
        if event.outgoing && matches!(manifest::canonical_kind(&event.kind), "message" | "edited") {
            let command = event
                .text
                .split(char::is_whitespace)
                .next()
                .and_then(|token| token.strip_prefix(['-', ',', '，', '.']))
                .map(|name| name.strip_prefix("pm:").unwrap_or(name));
            if let Some(name) =
                command.filter(|name| self.metadata.commands.iter().any(|c| c == name))
            {
                return self.dispatch_command(name, event);
            }
        }
        self.dispatch_event(event)
    }

    /// Invoke an already selected and authorized command. The original text and
    /// forum context are preserved even when the router matched an alias.
    pub fn dispatch_command(&self, command: &str, event: &Event) -> Result<Vec<Action>> {
        ensure!(
            self.metadata.commands.iter().any(|name| name == command),
            "unregistered command {command:?}"
        );
        let mut state = self.lock()?;
        self.invoke(
            &mut state,
            event,
            Trigger::Command(command.into()),
            now_ms()?,
        )
    }

    /// Invoke the ordinary observer once for a matching kind. This never parses
    /// the message text, so a command and an observer can share one plugin.
    pub fn dispatch_event(&self, event: &Event) -> Result<Vec<Action>> {
        if !self.metadata.subscribes_to(&event.kind) {
            return Ok(Vec::new());
        }
        let mut state = self.lock()?;
        self.invoke(&mut state, event, Trigger::Observed, now_ms()?)
    }

    /// Replace this plugin's read-only guest settings atomically.
    pub fn set_settings(&self, settings: BTreeMap<String, String>) -> Result<()> {
        self.replace_settings(settings).map(drop)
    }

    /// Install host-provided settings and return the previous snapshot. A
    /// serialized host callback can restore its original checkpoint settings
    /// after consuming an independently configured view.
    pub fn replace_settings(
        &self,
        settings: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        validate_map(&settings)?;
        Ok(std::mem::replace(&mut self.lock()?.settings, settings))
    }

    pub fn checkpoint(&self) -> Result<Checkpoint> {
        Ok(self.lock()?.clone())
    }

    pub fn restore(&self, mut checkpoint: Checkpoint) -> Result<()> {
        checkpoint.validate(&self.metadata.id)?;
        if !self.metadata.capabilities.contains(&Capability::Timers) {
            checkpoint.timers.clear();
        }
        *self.lock()? = checkpoint;
        Ok(())
    }

    /// Unix epoch milliseconds of the next scheduled callback.
    pub fn next_deadline_ms(&self) -> Result<Option<u64>> {
        Ok(self
            .lock()?
            .timers
            .values()
            .map(|timer| timer.deadline_ms)
            .min())
    }

    /// Deliver at most one due callback and remove it on success. Guest writes
    /// and actions roll back together on a trap. A failed timer remains pending.
    pub fn dispatch_next_timer(&self, now_ms: u64) -> Result<Option<Vec<Action>>> {
        let mut state = self.lock()?;
        let next = state
            .timers
            .iter()
            .filter(|(_, timer)| timer.deadline_ms <= now_ms)
            .min_by_key(|(key, timer)| (timer.deadline_ms, *key));
        let Some((key, timer)) = next else {
            return Ok(None);
        };
        let event = timer.origin.timer_event();
        let reason = Trigger::Timer(key.clone());
        self.invoke(&mut state, &event, reason, now_ms).map(Some)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Checkpoint>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("plugin state lock poisoned"))
    }

    fn invoke(
        &self,
        state: &mut Checkpoint,
        event: &Event,
        reason: Trigger,
        now_ms: u64,
    ) -> Result<Vec<Action>> {
        let update = guest_event(
            event,
            self.metadata.capabilities.contains(&Capability::RawEvent),
        )?;
        let mut staged = state.clone();
        if let Trigger::Timer(key) = &reason {
            staged.timers.remove(key);
        }
        let mut store = make_store(self.compiled.engine(), &self.metadata, staged, now_ms)?;
        let instance = self
            .compiled
            .instantiate(&mut store)
            .context("instantiate plugin for dispatch")?;
        store.data_mut().origin = Some(Origin::from(event));
        let result = instance
            .call_dispatch(&mut store, &update, &reason)
            .with_context(|| format!("plugin {} trapped during dispatch", self.metadata.id))?;
        if let Err(message) = result {
            let detail: String = message.chars().take(512).collect();
            bail!("plugin {} returned an error: {detail}", self.metadata.id);
        }
        let completed = store.into_data();
        *state = completed.state;
        Ok(completed.actions)
    }
}

fn compile(
    engine: &Engine,
    directory: &Path,
    metadata: &Metadata,
    grants: &BTreeSet<Capability>,
) -> Result<bindings::PluginPre<StoreData>> {
    for &cap in &metadata.capabilities {
        ensure!(
            grants.contains(&cap),
            "capability '{}' has not been granted",
            cap.as_str()
        );
    }
    let bytes = read_package_file(directory, COMPONENT_FILE, MAX_COMPONENT_BYTES)?;
    let component = Component::from_binary(engine, &bytes)
        .context("compile plugin.wasm as a WebAssembly component")?;
    let mut linker = Linker::new(engine);
    bindings::Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)?;
    let compiled = bindings::PluginPre::new(linker.instantiate_pre(&component)?)
        .context("link pagermaid:plugin@1.0.0 exports")?;
    let mut store = make_store(engine, metadata, Checkpoint::empty(&metadata.id), 0)?;
    let instance = compiled
        .instantiate(&mut store)
        .context("instantiate plugin for identity check")?;
    let identity = instance
        .call_identify(&mut store)
        .context("read component identity")?;
    ensure!(
        identity.id == metadata.id && identity.version == metadata.version,
        "component identity does not match plugin.toml (expected {} {})",
        metadata.id,
        metadata.version
    );
    Ok(compiled)
}

fn make_store(
    engine: &Engine,
    metadata: &Metadata,
    state: Checkpoint,
    now_ms: u64,
) -> Result<Store<StoreData>> {
    let data = StoreData::new(
        metadata.capabilities.iter().copied().collect(),
        state,
        now_ms,
    );
    let mut store = Store::new(engine, data);
    store.limiter(|data| &mut data.limits);
    store.set_fuel(FUEL)?;
    Ok(store)
}

fn now_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn guest_event(event: &Event, allow_raw: bool) -> Result<GuestEvent> {
    ensure!(
        event.kind.len() <= 128 && event.text.len() <= MAX_EVENT_TEXT_BYTES,
        "event exceeds guest input limit"
    );
    let raw_json = if allow_raw {
        event
            .raw
            .as_ref()
            .map(|value| {
                let mut bytes = Vec::new();
                serde_json::to_writer(BoundedWriter(&mut bytes), value)
                    .context("raw event exceeds guest input limit")?;
                Ok::<_, anyhow::Error>(String::from_utf8(bytes)?)
            })
            .transpose()?
    } else {
        None
    };
    Ok(GuestEvent {
        id: event.id,
        chat_id: event.chat_id,
        sender_id: event.sender_id,
        text: event.text.clone(),
        outgoing: event.outgoing,
        kind: event.kind.clone(),
        topic_id: event.topic_id,
        raw_json,
    })
}

struct BoundedWriter<'a>(&'a mut Vec<u8>);

impl std::io::Write for BoundedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_RAW_BYTES - self.0.len() {
            return Err(std::io::Error::other("raw event is too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
