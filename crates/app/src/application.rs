mod apt;
pub(crate) mod backup;
mod framework;
mod system;
mod web_replies;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_legacy_client::{ReloadPhase, WorkerStartup};
use pagermaid_model::{Action, Event};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex, Notify, RwLock};

use crate::{
    builtins::{self, Builtins, Commands},
    cli::{Command, PluginCommand},
    contract::{CallbackResult, Invoke, BUILTINS, MANAGEMENT},
    extensions::Extensions,
    health::Health,
    instance::Instance,
    journal::Journal,
    packages::{self, Family},
    replay::{Events, Replay},
    routing::Routes,
    transport::Transport,
};

#[async_trait]
pub trait Login: Send + Sync {
    async fn login(&self, operation: &str, params: Value) -> Result<Value>;
}

enum Loading {
    Initial,
    Strict,
    Repair(Vec<Value>),
}

struct Generation {
    // One publication lock per worker, shared by every route snapshot bound to it.
    worker_updates: Arc<Mutex<()>>,
    active_packets: watch::Sender<usize>,
    issues: Vec<Value>,
    commands: Commands,
    extensions: Arc<Extensions>,
    registrations: Vec<Value>,
    routes: Routes,
}

pub struct Runtime {
    identity: Weak<Self>,
    pub(super) web_console: std::sync::OnceLock<Weak<pagermaid_web::LegacyConsole>>,
    deliveries: framework::Deliveries,
    backup: Mutex<backup::State>,
    web_replies: Arc<web_replies::Replies>,
    instance: Arc<Instance>,
    journal: Option<Arc<Journal>>,
    restart_request: Arc<Notify>,
    restart_notice: Mutex<()>,
    stop_web: watch::Sender<bool>,
    explicit_worker: Option<PathBuf>,
    transport: Arc<dyn Transport>,
    builtins: Builtins,
    current: RwLock<Option<Arc<Generation>>>,
    reload_lock: Mutex<()>,
    closing: watch::Sender<bool>,
    retirements: std::sync::Mutex<tokio::task::JoinSet<Result<()>>>,
    timer_changed: Notify,
    pub health: Health,
}

impl Runtime {
    pub fn open(
        instance: Instance,
        worker: Option<&Path>,
        transport: Arc<dyn Transport>,
    ) -> Result<Arc<Self>> {
        Self::open_with_journal(Arc::new(instance), worker, transport, None)
    }

    pub fn open_with_journal(
        instance: Arc<Instance>,
        worker: Option<&Path>,
        transport: Arc<dyn Transport>,
        journal: Option<Arc<Journal>>,
    ) -> Result<Arc<Self>> {
        let builtins = Builtins::open(&instance.root)?;
        Ok(Arc::new_cyclic(|identity| Self {
            identity: identity.clone(),
            web_console: Default::default(),
            deliveries: framework::Deliveries::default(),
            backup: Mutex::default(),
            web_replies: Default::default(),
            instance,
            journal,
            restart_request: Arc::new(Notify::new()),
            restart_notice: Mutex::new(()),
            stop_web: watch::channel(false).0,
            explicit_worker: worker.map(Path::to_path_buf),
            transport,
            builtins,
            current: RwLock::new(None),
            reload_lock: Mutex::new(()),
            closing: watch::channel(false).0,
            retirements: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            timer_changed: Notify::new(),
            health: Health::new(),
        }))
    }

    pub(super) async fn web_view(&self, request: Value) -> Result<Value> {
        ensure!(!*self.stop_web.borrow(), "instance Web console is stopping");
        let console = self
            .web_console
            .get()
            .and_then(Weak::upgrade)
            .context("no authenticated Web console for this instance")?;
        console.forward(request).await.map_err(anyhow::Error::msg)
    }

    pub fn root(&self) -> &Path {
        &self.instance.root
    }

    pub fn record(&self, message: impl AsRef<str>) {
        if let Some(log) = &self.journal {
            log.record(message);
        } else {
            eprintln!("{}", message.as_ref());
        }
    }

    pub async fn restarting(&self) {
        self.restart_request.notified().await;
    }

    pub async fn stopping(&self) {
        let mut stop = self.stop_web.subscribe();
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    pub fn stop_web(&self) {
        self.stop_web.send_replace(true);
    }

    fn retire(&self, generation: Arc<Generation>) {
        let mut tasks = self.retirements.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(done) = tasks.try_join_next() {
            if let Err(err) = done.context("plugin retirement task").and_then(|r| r) {
                self.record(format!("Retiring plugins: {err:#}"));
            }
        }
        let mut closing = self.closing.subscribe();
        tasks.spawn(async move {
            let mut active = generation.active_packets.subscribe();
            tokio::select! {
                _ = active.wait_for(|count| *count == 0) => (),
                _ = closing.wait_for(|stop| *stop) => (),
            }
            generation.extensions.shutdown().await
        });
    }

    pub async fn close_plugins(&self) -> Result<()> {
        self.closing.send_replace(true);
        let _guard = self.reload_lock.lock().await;
        if let Some(current) = self.current.write().await.take() {
            self.retire(current);
        }
        let mut tasks =
            std::mem::take(&mut *self.retirements.lock().unwrap_or_else(|e| e.into_inner()));
        let mut failure = None;
        while let Some(done) = tasks.join_next().await {
            if let Err(err) = done.context("stop plugin generation").and_then(|r| r) {
                self.record(format!("Stopping plugins: {err:#}"));
                failure.get_or_insert(err);
            }
        }
        match failure {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub async fn reload(&self) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        self.load_locked().await
    }

    pub async fn start_plugins(&self) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let mode = if self.current.read().await.is_some() {
            Loading::Strict
        } else {
            Loading::Initial
        };
        self.publish_locked(mode).await
    }

    async fn load_locked(&self) -> Result<()> {
        self.publish_locked(Loading::Strict).await
    }

    async fn reload_available_locked(&self) -> Result<()> {
        let old = self.issues().await;
        let mode = if old.is_empty() {
            Loading::Strict
        } else {
            Loading::Repair(old)
        };
        self.publish_locked(mode).await
    }

    async fn publish_locked(&self, mode: Loading) -> Result<()> {
        ensure!(!*self.closing.borrow(), "plugin runtime is closing");
        // A pre-hook may flush state that the next process reads during import.
        // Release the current-generation lock before calling into the old event loop.
        let predecessor = self
            .current
            .read()
            .await
            .as_ref()
            .filter(|generation| generation.extensions.has_live_worker())
            .cloned();
        let startup = if let Some(predecessor) = predecessor {
            predecessor
                .extensions
                .reload_phase(ReloadPhase::ReloadPre)
                .await
                .context("run legacy reload_pre hook")?;
            WorkerStartup::StagedReload
        } else {
            WorkerStartup::Initial
        };
        let partial = !matches!(mode, Loading::Strict);
        let worker = if self.instance.has_legacy_plugins()? {
            match self.instance.worker(self.explicit_worker.as_deref()) {
                Ok(path) => Some(path),
                Err(error) if partial => {
                    self.record(format!("Legacy worker unavailable: {error:#}"));
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let worker_updates = Arc::new(Mutex::new(()));
        let endpoint = Arc::new(web_replies::Endpoint(framework::WorkerEndpoint {
            worker_updates: worker_updates.clone(),
            runtime: self.identity.clone(),
            account: self.transport.clone(),
        }));
        let extensions = if partial {
            Extensions::load_initial(self.root(), worker.as_deref(), endpoint, startup).await?
        } else {
            Extensions::load(self.root(), worker.as_deref(), endpoint, startup).await?
        };
        extensions.use_instance_settings(self.builtins.services());
        let issues = extensions.issues();
        if let Loading::Repair(previous) = mode {
            for issue in &issues {
                ensure!(
                    previous.iter().any(|old| old["family"] == issue["family"]
                        && (old["plugin"].is_null() || old["plugin"] == issue["plugin"])),
                    "a previously healthy plugin failed: {issue}"
                );
            }
        }
        for issue in &issues {
            self.record(format!("Plugin load: {issue}"));
        }
        let mut registrations = self.builtins.configured_registrations().await?;
        registrations.extend(
            crate::user_commands::configured_registrations(self.builtins.services()).await?,
        );
        registrations.extend(apt::registrations());
        registrations.extend(backup::registrations());
        registrations.extend(system::registrations(self.builtins.services().clone()).await?);
        for name in ["plugins", "reload"] {
            registrations.push(json!({"plugin":MANAGEMENT,"handler":name,"dialect":"pm","command":name,"kind":"messages","sudo":false,"builtin":true,"need_admin":true}));
        }
        for registration in extensions.registrations() {
            let name = registration["plugin"]
                .as_str()
                .context("missing external plugin name")?;
            ensure!(
                !crate::contract::is_builtin(name),
                "external plugin uses reserved identity {name:?}"
            );
            registrations.push(registration);
        }
        let commands = builtins::commands(&registrations)?;
        let routes = Routes::new(registrations.clone())?;
        let next = Arc::new(Generation {
            worker_updates,
            active_packets: watch::channel(0).0,
            issues,
            commands,
            extensions: Arc::new(extensions),
            registrations,
            routes,
        });
        // Run load_success only on a validated replacement. Its requesting callback
        // can remain suspended in the old worker until the reload returns.
        if matches!(startup, WorkerStartup::StagedReload) {
            next.extensions
                .reload_phase(ReloadPhase::Reloaded)
                .await
                .context("activate replacement legacy plugins")?;
        }
        // Each packet retains one generation. In-flight callbacks finish with their original bindings.
        let previous = self.current.write().await.replace(next);
        if let Some(previous) = previous {
            self.retire(previous);
        }
        self.health.reloaded();
        self.timer_changed.notify_one();
        Ok(())
    }

    /// Timer state is consumed from one published generation before sending its actions.
    pub async fn timers(&self) {
        loop {
            let result = self.timer_batch().await;
            let delay = match result {
                Ok(Some(next)) => {
                    Duration::from_millis(next.saturating_sub(unix_ms()).clamp(1, 60000))
                }
                Ok(None) => Duration::from_secs(60),
                Err(error) => {
                    self.record(format!("Native plugin timer: {error:#}"));
                    Duration::from_secs(1)
                }
            };
            tokio::select! { _ = self.timer_changed.notified() => (), _ = tokio::time::sleep(delay) => () }
        }
    }

    async fn timer_batch(&self) -> Result<Option<u64>> {
        let (actions, next) = {
            let _lock = self.reload_lock.lock().await;
            self.generation()
                .await?
                .extensions
                .poll_timers(unix_ms())
                .await?
        };
        for action in actions {
            self.transport.invoke(action).await?;
        }
        Ok(next)
    }

    pub async fn recover_worker(&self) -> Result<()> {
        let generation = self.generation().await?;
        if !generation.extensions.needs_restart() {
            match generation.extensions.check_health().await {
                Ok(()) => return Ok(()),
                Err(err) if !generation.extensions.needs_restart() => return Err(err),
                Err(err) => self.record(format!("Legacy worker heartbeat failed: {err:#}")),
            }
        }
        let _guard = self.reload_lock.lock().await;
        let still_current = self.current.read().await.as_ref().is_some_and(|current| {
            Arc::ptr_eq(&current.worker_updates, &generation.worker_updates)
        });
        if still_current {
            self.load_locked()
                .await
                .context("restart optional legacy host")?;
            self.health.recovered_worker();
            self.record("Legacy worker restarted; previous requests were not replayed");
        }
        Ok(())
    }

    async fn generation(&self) -> Result<Arc<Generation>> {
        self.current
            .read()
            .await
            .as_ref()
            .cloned()
            .context("plugin runtime is waiting for account authorization")
    }

    pub async fn dispatch(&self, event: Event) -> Result<()> {
        let work = self.health.begin();
        let event = Arc::new(event);
        let (generation, packet) = {
            let current = self.current.read().await;
            let generation = current
                .as_ref()
                .context("no active plugin generation")?
                .clone();
            let packet = self.deliveries.pin(event.clone(), generation.clone())?;
            (generation, packet)
        };
        let event = event.as_ref();
        let rules = self.builtins.rules(event, &generation.commands).await?;
        let invoker = ActiveCallbacks {
            runtime: self,
            generation: &generation,
            packet_id: packet.id,
        };
        // Conversation waiters also need packets without a routed Python callback.
        // Run notification alongside routing so a stalled interpreter cannot delay
        // an independent native reply.
        let observation = async {
            if !rules.ignored {
                generation
                    .extensions
                    .observe_packet(event, packet.id)
                    .await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let (observed, routed) =
            tokio::join!(biased; observation, generation.routes.dispatch(event, &rules, &invoker));
        routed?;
        observed.context("notify legacy conversation waiters")?;
        work.complete();
        Ok(())
    }

    pub async fn registered(&self) -> Vec<Value> {
        self.current
            .read()
            .await
            .as_ref()
            .map(|g| g.registrations.clone())
            .unwrap_or_default()
    }

    async fn issues(&self) -> Vec<Value> {
        self.current
            .read()
            .await
            .as_ref()
            .map(|g| g.issues.clone())
            .unwrap_or_default()
    }

    async fn health_details(&self) -> Value {
        let mut status = self.health.snapshot();
        let issues = self.issues().await;
        if !issues.is_empty() {
            status["plugin_load_errors"] = Value::Array(issues);
        }
        status
    }

    async fn local_plugins(&self) -> Result<Vec<Value>> {
        let registered = self.registered().await;
        let issues = self.issues().await;
        let packages = packages::discover(&self.root().join("plugins"))?;
        Ok(packages.into_iter().map(|p| {
            let dialect = if p.family == Family::Native { Some("pm") } else {
                registered.iter().find(|v| v["plugin"] == p.name.as_str() && v["dialect"] != "pm")
                    .and_then(|v| v["dialect"].as_str())
            };
            let family = if p.family == Family::Native { "native" } else { "legacy" };
            let error = issues.iter().find(|i| i["family"] == family && (i["plugin"].is_null() || i["plugin"] == p.name.as_str()));
            let state = if !p.enabled { "disabled" } else if error.is_some() { "failed" } else { "enabled" };
            json!({"name":p.name,"status":p.enabled,"enabled":p.enabled,"state":state,"family":p.family,"dialect":dialect,
                "error":error.filter(|_|p.enabled).map(|i|&i["error"])})
        }).collect())
    }

    async fn plugin_index(&self) -> Result<Value> {
        let mut rows = self.local_plugins().await?;
        if rows.iter().any(|r| r["family"] == "legacy") {
            let root = self.root().to_owned();
            let versions =
                tokio::task::spawn_blocking(move || pagermaid_catalog::local_versions(&root))
                    .await??;
            for row in rows.iter_mut().filter(|r| r["family"] == "legacy") {
                let version = row["name"].as_str().and_then(|name| versions.get(name));
                row["installed"] = version.is_some().into();
                row["version"] = json!(version.copied().flatten());
            }
        }
        Ok(Value::Array(rows))
    }

    async fn toggle(&self, name: &str, enabled: bool) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = packages::find(&self.root().join("plugins"), name)?;
        if package.family == Family::Legacy && package.path.is_file() {
            crate::catalog_admin::open(self.root())
                .await?
                .installed_file(&package.name)
                .await?;
        }
        self.toggle_locked(name, enabled).await
    }

    async fn toggle_locked(&self, name: &str, enabled: bool) -> Result<()> {
        let directory = self.root().join("plugins");
        if let Some(change) = packages::StateChange::stage(&directory, name, enabled)? {
            if self.current.read().await.is_some() {
                if enabled {
                    self.load_locked().await?;
                } else {
                    self.reload_available_locked().await?;
                }
            }
            change.commit();
        }
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = packages::find(&self.root().join("plugins"), name)?;
        if package.family == Family::Legacy && package.path.is_file() {
            crate::catalog_admin::request_checked(
                self.root(),
                "catalog.remove_local",
                json!({"name": package.name}),
                || async {
                    if self.current.read().await.is_some() {
                        self.reload_available_locked().await?;
                    }
                    Ok(())
                },
            )
            .await?;
            return Ok(());
        }
        self.remove_locked(name).await
    }

    async fn remove_locked(&self, name: &str) -> Result<()> {
        let removed = packages::Removal::stage(&self.root().join("plugins"), name)?;
        if self.current.read().await.is_some() {
            if let Err(e) = self.reload_available_locked().await {
                removed
                    .rollback()
                    .with_context(|| format!("rollback after removal failed: {e:#}"))?;
                return Err(e);
            }
        }
        removed.commit()
    }

    pub async fn admin(&self, operation: &str, params: Value) -> Result<Value> {
        match operation {
            "health" => Ok(self.health_details().await),
            "log" => {
                let lines = pagermaid_web::instance_log_tail(
                    self.root(),
                    params["num"].as_i64().unwrap_or(100),
                )
                .await?;
                Ok(json!(lines.lines().collect::<Vec<_>>()))
            }
            "restart" => {
                ensure!(
                    self.journal.is_some(),
                    "restart requires a running account service"
                );
                self.restart_request.notify_one();
                Ok(json!({"restart":true}))
            }
            "status" => Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"health":self.health_details().await,
                "plugins":self.local_plugins().await?.len()}),
            ),
            "help" => Ok(Value::Array(
                self.registered()
                    .await
                    .into_iter()
                    .filter(|r| r["command"].is_string())
                    .collect(),
            )),
            "plugins" => self.plugin_index().await,
            "plugin.set" => {
                let name = params["name"].as_str().context("missing plugin name")?;
                let enabled = params["enabled"]
                    .as_bool()
                    .context("missing plugin state")?;
                self.toggle(name, enabled).await?;
                Ok(json!({"name":name,"enabled":enabled}))
            }
            "plugin.remove" => {
                let name = params["name"].as_str().context("missing plugin name")?;
                self.remove(name).await?;
                Ok(json!({"name":name}))
            }
            "catalog.list" | "catalog.search" => {
                crate::catalog_admin::request(self.root(), operation, params).await
            }
            "catalog.install" | "catalog.update" | "catalog.remove" => {
                let _guard = self.reload_lock.lock().await;
                crate::catalog_admin::request_checked(self.root(), operation, params, || async {
                    if self.current.read().await.is_some() {
                        if operation == "catalog.remove" {
                            self.reload_available_locked().await?;
                        } else {
                            self.load_locked().await?;
                        }
                    }
                    Ok(())
                })
                .await
            }
            "reload" => {
                self.reload().await?;
                Ok(json!({"registrations": self.registered().await.len()}))
            }
            _ => self.builtins.admin(operation, params).await,
        }
    }

    async fn manage(&self, handler: &str, event: &Event, args: &str) -> Result<CallbackResult> {
        ensure!(
            event.outgoing,
            "only the account owner can manage the instance"
        );
        let message = match handler {
            "reload" => {
                self.reload().await?;
                format!("Reloaded {} handlers.", self.registered().await.len())
            }
            "plugins" => {
                let mut words = args.split_whitespace();
                match words.next().unwrap_or("list") {
                    "list" | "status" => {
                        let rows = self.local_plugins().await?;
                        if rows.is_empty() { "No external plugins installed.".to_owned() } else {
                            rows.iter().map(|row| format!("{}  {}  {}",
                                row["name"].as_str().unwrap_or_default(),
                                row["dialect"].as_str().unwrap_or("legacy"),
                                row["state"].as_str().unwrap_or("unknown")))
                                .collect::<Vec<_>>().join("\n")
                        }
                    }
                    command @ ("enable" | "disable") => {
                        let name = words.next().context("missing plugin name")?;
                        ensure!(words.next().is_none(), "expected one plugin name");
                        self.toggle(name, command == "enable").await?;
                        format!("{name}: {command}")
                    }
                    "remove" => {
                        let name = words.next().context("missing plugin name")?;
                        self.remove(name).await?;
                        format!("Removed {name}")
                    }
                    op @ ("search" | "install" | "update") => {
                        let arg = words.collect::<Vec<_>>().join(" ");
                        ensure!(!arg.is_empty(), "missing plugin name or search query");
                        let params = if op == "search" { json!({"query":arg}) } else { json!({"name":arg}) };
                        self.admin(&format!("catalog.{op}"),params).await?.to_string()
                    }
                    _ => "Usage: apt list | search QUERY | install NAME | update NAME | enable NAME | disable NAME | remove NAME".to_owned(),
                }
            }
            _ => bail!("unknown management handler"),
        };
        Ok(CallbackResult::handled(vec![event.response(message)]))
    }
}

struct ActiveCallbacks<'a> {
    packet_id: u64,
    runtime: &'a Runtime,
    generation: &'a Generation,
}

#[async_trait]
impl Invoke for ActiveCallbacks<'_> {
    async fn invoke(
        &self,
        registration: &Value,
        event: &Event,
        arguments: &str,
    ) -> Result<CallbackResult> {
        let plugin = registration["plugin"]
            .as_str()
            .context("missing plugin identity")?;
        let handler = registration["handler"]
            .as_str()
            .context("missing handler")?;
        if plugin == MANAGEMENT && backup::handles(handler) {
            self.runtime
                .run_backup(self.packet_id, handler, None)
                .await?;
            return Ok(CallbackResult::handled(vec![]));
        }
        if plugin == MANAGEMENT && apt::handles(handler) {
            let prefix = registration["matched_prefix"].as_str().unwrap_or(",");
            let spelling = registration["matched_command"]
                .as_str()
                .and_then(|v| v.rsplit_once(' ').map(|(p, _)| p))
                .unwrap_or("apt");
            let parts = apt::arguments(handler, arguments);
            self.runtime
                .run_apt(
                    self.packet_id,
                    event,
                    handler,
                    &parts,
                    true,
                    prefix,
                    spelling,
                )
                .await?;
            return Ok(CallbackResult::handled(vec![]));
        }
        if plugin == MANAGEMENT && system::handles(handler) {
            self.runtime
                .run_system(self.packet_id, handler, None)
                .await?;
            return Ok(CallbackResult::handled(vec![]));
        }
        let management_transport = crate::user_commands::CommandTransport::new(
            self.runtime.transport.as_ref(),
            self.runtime.builtins.services(),
        );
        let transport: &dyn Transport = if plugin == crate::contract::ACCOUNT_COMMANDS {
            &management_transport
        } else {
            self.runtime.transport.as_ref()
        };
        let mut result = match plugin {
            MANAGEMENT => {
                self.runtime
                    .manage(
                        registration["handler"]
                            .as_str()
                            .context("missing handler")?,
                        event,
                        arguments,
                    )
                    .await?
            }
            BUILTINS if registration["command"] == "status" && arguments.trim() == "health" => {
                self.runtime
                    .builtins
                    .status_health(
                        event,
                        arguments,
                        &self.generation.commands,
                        self.runtime.health_details().await,
                    )
                    .await?
            }
            BUILTINS
                if registration["handler"] == "lang"
                    && event.outgoing
                    && !arguments.trim().is_empty()
                    && std::env::var_os("PGM_LANGUAGE").is_none() =>
            {
                let key = json!({"key":"application_language"});
                let before = self
                    .runtime
                    .builtins
                    .admin("config.get", key.clone())
                    .await?;
                let outcome = self
                    .runtime
                    .builtins
                    .invoke(registration, event, arguments, &self.generation.commands)
                    .await?;
                if outcome.handled
                    && self.runtime.builtins.admin("config.get", key).await? != before
                {
                    let _guard = self.runtime.reload_lock.lock().await;
                    self.runtime
                        .reload_available_locked()
                        .await
                        .context("load the selected plugin language")?;
                }
                outcome
            }
            BUILTINS => {
                self.runtime
                    .builtins
                    .invoke(registration, event, arguments, &self.generation.commands)
                    .await?
            }
            crate::contract::ACCOUNT_COMMANDS => {
                crate::user_commands::invoke(registration, event, arguments, transport).await?
            }
            _ => {
                let result = self
                    .generation
                    .extensions
                    .invoke_packet(registration, event, arguments, self.packet_id)
                    .await?;
                self.runtime.timer_changed.notify_one();
                result
            }
        };
        for mut action in result.actions.drain(..) {
            inherit_topic(&mut action, event);
            transport
                .invoke(action)
                .await
                .with_context(|| format!("Telegram action for plugin {plugin}"))?;
        }
        Ok(result)
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn inherit_topic(action: &mut Action, event: &Event) {
    let Some(topic) = event.topic_id else {
        return;
    };
    if action.chat_id != event.chat_id || !matches!(action.op.as_str(), "send" | "edit" | "reply") {
        return;
    }
    if action.message_id.is_some_and(|id| id != event.id) {
        return;
    }
    if action.extra.is_null() {
        action.extra = json!({});
    }
    if let Some(options) = action.extra.as_object_mut() {
        if ![
            "topic_id",
            "reply_to",
            "reply_to_message_id",
            "message_thread_id",
        ]
        .iter()
        .any(|k| options.contains_key(*k))
        {
            options.insert("topic_id".to_owned(), topic.into());
        }
    }
}

pub async fn execute(instance: Instance, worker: Option<&Path>, command: Command) -> Result<()> {
    match command {
        Command::Run | Command::CommandSnapshot => {
            unreachable!("handled by the synchronous supervisor")
        }
        Command::Replay { events, responses } => {
            ensure!(
                !(events == Path::new("-") && responses.as_deref() == Some(Path::new("-"))),
                "events and RPC responses cannot both read from standard input"
            );
            let replay = Arc::new(Replay::new(responses.as_deref())?);
            let runtime = Runtime::open(instance, worker, replay.clone())?;
            runtime.reload().await?;
            let result = async {
                let mut events = Events::open(&events)?;
                while let Some(event) = events.next()? {
                    runtime.dispatch(event).await?;
                }
                replay.finish()
            }
            .await;
            let closed = runtime.close_plugins().await;
            result.and(closed)
        }
        Command::Plugins => {
            let runtime = Runtime::open(instance, worker, Arc::new(Replay::new(None)?))?;
            runtime.start_plugins().await?;
            let issues = runtime.issues().await;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "plugins":runtime.local_plugins().await?, "registrations":runtime.registered().await,"load_errors":&issues
                }))?
            );
            runtime.close_plugins().await?;
            ensure!(
                issues.is_empty(),
                "one or more installed plugins failed to load"
            );
            Ok(())
        }
        Command::Plugin { operation } => {
            let directory = instance.root.join("plugins");
            match operation {
                PluginCommand::Setting {
                    plugin,
                    key,
                    value,
                    unset,
                } => {
                    let root = instance.root.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        crate::plugin_settings::execute(
                            &root,
                            &plugin,
                            &key,
                            value.as_deref(),
                            unset,
                        )
                    })
                    .await??;
                    println!("{result}");
                }
                PluginCommand::Install { source } => {
                    let name = tokio::task::spawn_blocking(move || -> Result<String> {
                        if source.is_dir() && source.join("plugin.toml").is_file() {
                            let (name, component) = crate::extensions::native_info(&source)?;
                            packages::install_native(
                                &directory,
                                &source,
                                &name,
                                &component,
                                |staged| {
                                    let (id, _) = crate::extensions::native_info(staged)?;
                                    ensure!(
                                        id == name,
                                        "plugin identity changed during installation"
                                    );
                                    Ok(())
                                },
                            )?;
                            Ok(name)
                        } else if source.is_dir() {
                            packages::install_python_package(&directory, &source)
                        } else {
                            packages::install_python(&directory, &source)
                        }
                    })
                    .await??;
                    println!("Installed {name}");
                }
                PluginCommand::Enable { name } => {
                    packages::set_enabled(&directory, &name, true)?;
                }
                PluginCommand::Disable { name } => {
                    packages::set_enabled(&directory, &name, false)?;
                }
                PluginCommand::Remove { name } => {
                    packages::Removal::stage(&directory, &name)?.commit()?;
                }
                PluginCommand::Search { query } => println!(
                    "{}",
                    crate::catalog_admin::request(
                        &instance.root,
                        "catalog.search",
                        json!({"query":query})
                    )
                    .await?
                ),
                PluginCommand::Fetch { name } => println!(
                    "{}",
                    crate::catalog_admin::request(
                        &instance.root,
                        "catalog.install",
                        json!({"name":name})
                    )
                    .await?
                ),
                PluginCommand::Update { name } => println!(
                    "{}",
                    crate::catalog_admin::request(
                        &instance.root,
                        "catalog.update",
                        json!({"name":name})
                    )
                    .await?
                ),
            }
            Ok(())
        }
        Command::Backup { archive } => {
            pagermaid_backup::create(&instance.root, &archive).context("back up instance")?;
            println!("Wrote {}", archive.display());
            Ok(())
        }
        Command::Restore { archive } => {
            pagermaid_backup::restore(&instance.root, &archive).context("restore instance")?;
            println!("Restored {}", instance.root.display());
            Ok(())
        }
        Command::Init => Err(anyhow!("initialization already handled by the entry point")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn retiring_generation_finishes_its_packets_and_is_drained_on_shutdown() -> Result<()> {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let package = root.path().join("plugins/ping");
        std::fs::create_dir(&package)?;
        std::fs::write(
            package.join("plugin.toml"),
            include_bytes!("../../../examples/ping/plugin.toml"),
        )?;
        std::fs::write(
            package.join("plugin.wasm"),
            include_bytes!("../../wasm/tests/fixtures/ping.wasm"),
        )?;
        let runtime = Runtime::open(instance, None, Arc::new(Replay::new(None)?))?;
        runtime.reload().await?;
        let old = runtime.generation().await?;
        let event: Event =
            serde_json::from_value(json!({"id":1,"chat_id":42,"outgoing":true,"text":",pm:ping"}))?;
        let pinned = runtime
            .deliveries
            .pin(Arc::new(event.clone()), old.clone())?;
        let reg = old
            .registrations
            .iter()
            .find(|r| r["plugin"] == "ping" && r["kind"] == "message")
            .unwrap();
        runtime.reload().await?;
        assert_eq!(
            old.extensions
                .invoke_packet(reg, &event, "", pinned.id)
                .await?
                .actions
                .len(),
            1
        );
        tokio::time::timeout(Duration::from_secs(5), runtime.close_plugins()).await??;
        assert!(old
            .extensions
            .invoke_packet(reg, &event, "", pinned.id)
            .await
            .is_err());
        assert!(runtime.reload().await.is_err());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
    async fn rejected_reload_and_watchdog_recovery_preserve_lifecycle_order() -> Result<()> {
        use std::fs;
        let worker =
            std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(
            Instance::open(root.path())?,
            Some(Path::new(&worker)),
            Arc::new(Replay::new(None)?),
        )?;
        // Adding the first worker to an existing native-only generation is a cold load.
        runtime.reload().await?;
        let plugins = root.path().join("plugins");
        fs::write(
            plugins.join("probe.py"),
            r#"import json, os, pyrogram
from pagermaid import bot, _bridge
from pagermaid.hook import Hook

def record(phase):
    with open("lifecycle.ndjson", "a") as log:
        print(json.dumps([os.getpid(), phase]), file=log)

@Hook.load_success()
async def loaded():
    record("loaded")

@Hook.on_startup()
async def startup():
    record("startup")

@Hook.reload_preprocessor()
async def before():
    try:
        await _bridge.wire.framework("command", "prefix", {})
    except PermissionError:
        pass
    else:
        raise AssertionError("reload_pre inherited the requesting callback's authority")
    await _bridge.wire.framework("query", "health", {})
    record("pre")

@bot.on_message()
async def observe(client, message):
    if message.text == "replace":
        from pagermaid.common.reload import reload_all
        await reload_all()
        record("resumed")
    elif message.text == "crash":
        os._exit(23)
    else:
        record(str(message.text))
"#,
        )?;
        runtime.reload().await?;
        let event = |id, text: &str| -> Result<Event> {
            Ok(serde_json::from_value(json!({
                "id":id,"chat_id":101,"sender_id":101,"outgoing":true,"text":text
            }))?)
        };
        let original = runtime.generation().await?;
        let broken = plugins.join("broken.py");
        fs::write(&broken, "raise RuntimeError('invalid candidate')")?;
        assert!(runtime.reload().await.is_err());
        assert!(Arc::ptr_eq(&original, &runtime.generation().await?));
        runtime.dispatch(event(1, "still active")?).await?;
        fs::remove_file(broken)?;

        runtime.dispatch(event(2, "replace")?).await?;
        assert!(runtime.dispatch(event(3, "crash")?).await.is_err());
        runtime.recover_worker().await?;
        runtime.dispatch(event(4, "recovered")?).await?;
        runtime.close_plugins().await?;

        let log = fs::read_to_string(root.path().join("lifecycle.ndjson"))?;
        let entries: Vec<(u32, String)> = log
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        let phases: Vec<_> = entries.iter().map(|(_, phase)| phase.as_str()).collect();
        assert_eq!(
            phases,
            [
                "loaded",
                "startup",
                "pre",
                "still active",
                "pre",
                "loaded",
                "resumed",
                "loaded",
                "startup",
                "recovered"
            ]
        );
        assert!(entries[..5].iter().all(|(pid, _)| *pid == entries[0].0));
        assert_ne!(entries[4].0, entries[5].0);
        assert_eq!(entries[6].0, entries[0].0);
        assert_ne!(entries[5].0, entries[7].0);
        assert!(entries[7..].iter().all(|(pid, _)| *pid == entries[7].0));
        Ok(())
    }

    #[test]
    fn implicit_topic_is_local_and_explicit_target_wins() {
        let event: Event =
            serde_json::from_value(json!({"id":10,"chat_id":23,"topic_id":7})).unwrap();
        let mut action = event.response("hello");
        action.extra = Value::Null;
        inherit_topic(&mut action, &event);
        assert_eq!(action.extra["topic_id"], 7);
        action.extra = json!({"topic_id":1});
        inherit_topic(&mut action, &event);
        assert_eq!(action.extra["topic_id"], 1);
        action.extra = Value::Null;
        action.chat_id = 42;
        inherit_topic(&mut action, &event);
        assert!(action.extra.is_null());
    }
}
