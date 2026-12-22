use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex, OnceLock, Weak,
    },
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use pagermaid_model::{Action, Event};
use pagermaid_services::Services;
use pagermaid_wasm::{Capability, Checkpoint, Plugin};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};

use crate::{contract::CallbackResult, packages::Package};

// Shared across current and retiring generations. A cancelled future cannot
// release its slot or its state lock while a blocking dispatch is still running.
static CPU: Semaphore = Semaphore::const_new(4);

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let slot = CPU.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        work()
    })
    .await
    .context("native plugin task failed")?
}

// In-flight callbacks keep their original code after reload. All generations
// of one plugin must still see the same KV values and pending timers.
static STATES: LazyLock<Mutex<BTreeMap<PathBuf, Weak<SharedState>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

struct Saved {
    checkpoint: Checkpoint,
    json: Vec<u8>,
}

struct SharedState {
    file: PathBuf,
    saved: Arc<AsyncMutex<Saved>>,
    next_deadline: watch::Sender<Option<u64>>,
}

impl SharedState {
    fn open(file: PathBuf, plugin: &Plugin) -> Result<Arc<Self>> {
        let mut states = STATES
            .lock()
            .map_err(|_| anyhow!("native state registry lock poisoned"))?;
        states.retain(|_, state| state.strong_count() != 0);
        if let Some(state) = states.get(&file).and_then(Weak::upgrade) {
            return Ok(state);
        }

        let checkpoint = match fs::File::open(&file) {
            Ok(input) => {
                // Two 128 KiB maps, timer records and JSON string escaping.
                const MAX_BYTES: u64 = 2 * 1024 * 1024;
                let metadata = input.metadata()?;
                ensure!(
                    metadata.is_file() && metadata.len() <= MAX_BYTES,
                    "invalid checkpoint {}",
                    file.display()
                );
                let mut bytes = Vec::with_capacity(metadata.len() as usize);
                input.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 <= MAX_BYTES,
                    "checkpoint exceeds size limit"
                );
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("decode checkpoint {}", file.display()))?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => plugin.checkpoint()?,
            Err(e) => return Err(e).with_context(|| format!("open checkpoint {}", file.display())),
        };
        let json = serde_json::to_vec(&checkpoint)?;
        plugin.restore(checkpoint)?;
        let checkpoint = plugin.checkpoint()?;
        let state = Arc::new(Self {
            file: file.clone(),
            saved: Arc::new(AsyncMutex::new(Saved { checkpoint, json })),
            next_deadline: watch::Sender::new(plugin.next_deadline_ms()?),
        });
        states.insert(file, Arc::downgrade(&state));
        Ok(state)
    }

    fn commit(&self, saved: &mut Saved, plugin: &Plugin) -> Result<()> {
        let checkpoint = plugin.checkpoint()?;
        let json = serde_json::to_vec(&checkpoint)?;
        let deadline = plugin.next_deadline_ms()?;
        if json != saved.json {
            let directory = self.file.parent().context("missing checkpoint directory")?;
            fs::create_dir_all(directory)?;
            let mut temp = tempfile::NamedTempFile::new_in(directory)?;
            temp.write_all(&json)?;
            temp.as_file().sync_all()?;
            temp.persist(&self.file)
                .with_context(|| format!("publish checkpoint {}", self.file.display()))?;
            *saved = Saved { checkpoint, json };
        }
        self.next_deadline.send_replace(deadline);
        Ok(())
    }
}

pub(super) struct Native {
    plugin: Plugin,
    state: Arc<SharedState>,
    instance_settings: OnceLock<Services>,
    stateful: bool,
    timers: bool,
    stopping: Arc<AtomicBool>,
}

impl super::Extensions {
    /// Bind this generation before publication. Standalone extensions still
    /// use the settings in their explicitly restored checkpoints.
    pub(crate) fn use_instance_settings(&self, services: &Services) {
        for native in self.native.values() {
            if native
                .plugin
                .metadata()
                .capabilities
                .contains(&Capability::Settings)
            {
                native.instance_settings.get_or_init(|| services.clone());
            }
        }
    }
}

impl Native {
    pub(super) fn load(
        package: &Package,
        state_directory: &Path,
        stopping: Arc<AtomicBool>,
    ) -> Result<Self> {
        super::check_owner(&package.name)?;
        let plugin = Plugin::load(&package.path)?;
        let metadata = plugin.metadata();
        ensure!(
            metadata.id == package.name,
            "manifest identity {:?} differs from installed directory {:?}",
            metadata.id,
            package.name
        );
        let timers = metadata.capabilities.contains(&Capability::Timers);
        let stateful = timers
            || metadata.capabilities.contains(&Capability::Kv)
            || metadata.capabilities.contains(&Capability::Settings);
        let state = SharedState::open(
            state_directory.join(format!("{}.json", metadata.id)),
            &plugin,
        )?;
        Ok(Self {
            plugin,
            state,
            instance_settings: OnceLock::new(),
            stateful,
            timers,
            stopping,
        })
    }

    pub(super) fn registrations(&self) -> Vec<Value> {
        let metadata = self.plugin.metadata();
        let mut rows = Vec::new();
        for name in &metadata.commands {
            for kind in ["message", "edited"] {
                rows.push(json!({
                    "plugin": metadata.id, "handler": format!("command:{kind}:{name}"),
                    "dialect": "pm", "command": name, "kind": kind, "sudo": true,
                }));
            }
        }

        // The router's raw subscription sees every update. Use just one row
        // for a wildcard or a component's more specific Telegram update kinds.
        let observer_kinds: &[&str] = if metadata
            .events
            .iter()
            .any(|kind| !matches!(kind.as_str(), "message" | "edited" | "messages"))
        {
            &["raw"]
        } else {
            &["message", "edited"]
        };
        for &kind in observer_kinds {
            if kind == "raw" || metadata.subscribes_to(kind) {
                rows.push(json!({
                    "plugin": metadata.id, "handler": format!("event:{kind}"),
                    "dialect": "pm", "command": null, "kind": kind, "sudo": false,
                }));
            }
        }
        rows
    }

    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        callback: impl FnOnce(&Plugin) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut saved = self.state.saved.clone().lock_owned().await;
        // Shutdown sets the flag before waiting for this same lock. A queued
        // callback cannot begin after the persistence barrier has passed it.
        ensure!(
            !self.stopping.load(Ordering::Acquire),
            "extension runtime is shutting down"
        );
        let native = Arc::clone(self);
        blocking(move || {
            if native.stateful {
                native.plugin.restore(saved.checkpoint.clone())?;
            }
            let previous = if let Some(services) = native.instance_settings.get() {
                let settings = services.plugin_settings(&native.plugin.metadata().id)?;
                Some(native.plugin.replace_settings(settings)?)
            } else {
                None
            };
            let result = callback(&native.plugin);
            if let Some(settings) = previous {
                // Restore the checkpoint's own settings before persisting KV and timers.
                // The bound settings live in the instance SQLite database.
                native.plugin.set_settings(settings)?;
            }
            let result = result?;
            if native.stateful {
                // Keep the old snapshot on failure. The next invocation restores
                // it before running, and actions are only released after commit.
                native.state.commit(&mut saved, &native.plugin)?;
            }
            Ok(result)
        })
        .await
    }

    pub(super) async fn invoke(
        self: &Arc<Self>,
        row: &Value,
        event: &Event,
    ) -> Result<CallbackResult> {
        let command = match &row["command"] {
            Value::String(name) => Some(name.clone()),
            Value::Null if self.plugin.metadata().subscribes_to(&event.kind) => None,
            Value::Null => return Ok(CallbackResult::default()),
            _ => bail!("invalid native command registration"),
        };
        let event = event.clone();
        let actions = self
            .run(move |plugin| match command {
                Some(name) => plugin.dispatch_command(&name, &event),
                None => plugin.dispatch_event(&event),
            })
            .await?;
        Ok(CallbackResult::handled(actions))
    }

    pub(super) async fn drain(&self) {
        drop(self.state.saved.lock().await);
    }

    pub(super) fn next_deadline_ms(&self) -> Option<u64> {
        if self.timers {
            *self.state.next_deadline.borrow()
        } else {
            None
        }
    }

    pub(super) async fn dispatch_timer(
        self: &Arc<Self>,
        now_ms: u64,
    ) -> Result<Option<Vec<Action>>> {
        self.run(move |plugin| plugin.dispatch_next_timer(now_ms))
            .await
    }
}
