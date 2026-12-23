mod admin_http_catalog;
mod apt;
mod apt_cli;
pub(crate) mod backup;
mod framework;
#[cfg(test)]
mod status_tests;
mod sudo;
mod system;
mod update;
mod web_lifecycle;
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
    catalog_admin::{Changes, UpdatedPackages},
    cli::{AptCommand, Command},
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
    /// Local account state used to reject callbacks retained across a session change.
    fn active_owner(&self) -> Result<i64> {
        bail!("no active account for Web lifecycle control")
    }

    async fn login(&self, operation: &str, params: Value) -> Result<Value>;
}

enum Loading {
    Initial,
    Strict,
    Repair {
        previous: Vec<Value>,
        required: UpdatedPackages,
    },
}

fn check_repair_issues(
    previous: &[Value],
    required: &UpdatedPackages,
    issues: &[Value],
) -> Result<()> {
    for issue in issues {
        ensure!(
            !required.iter().any(|(family, name)| {
                let family = match family {
                    Family::Native => "native",
                    Family::Legacy => "legacy",
                };
                issue["family"] == family
                    && (issue["plugin"].is_null() || issue["plugin"] == name.as_str())
            }),
            "an updated plugin could not be loaded: {issue}"
        );
        ensure!(
            previous.iter().any(|old| old["family"] == issue["family"]
                && (old["plugin"].is_null() || old["plugin"] == issue["plugin"])),
            "a previously healthy plugin failed: {issue}"
        );
    }
    Ok(())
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
    pub(super) web_console: web_lifecycle::WebConsole,
    deliveries: framework::Deliveries,
    backup: Mutex<backup::State>,
    update: Mutex<update::State>,
    update_request: Arc<Notify>,
    web_ready: watch::Sender<bool>,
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
            update: Mutex::default(),
            update_request: Arc::new(Notify::new()),
            web_ready: watch::channel(false).0,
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
        // Both the bound HTTP server and the disabled listener first wait here
        // after Web startup succeeds. Include this milestone in release health.
        self.web_ready.send_replace(true);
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
        self.reload_with_known_failures(UpdatedPackages::new())
            .await
    }

    async fn reload_with_known_failures(&self, required: UpdatedPackages) -> Result<()> {
        let old = self.issues().await;
        let mode = if old.is_empty() {
            Loading::Strict
        } else {
            Loading::Repair {
                previous: old,
                required,
            }
        };
        self.publish_locked(mode).await
    }

    /// Revalidate changed, enabled packages, without letting an unchanged,
    /// already-failed package block updates to the rest of the generation.
    async fn activate_package_update(&self, changes: Changes) -> Result<()> {
        let updated = changes.updated_packages().clone();
        changes
            .activate(|| async move {
                if self.current.read().await.is_none() {
                    return Ok(());
                }
                let directory = self.root().join("plugins");
                let required = tokio::task::spawn_blocking(move || -> Result<UpdatedPackages> {
                    Ok(packages::discover(&directory)?
                        .into_iter()
                        .filter(|package| package.enabled)
                        .map(|package| (package.family, package.name))
                        .filter(|key| updated.contains(key))
                        .collect())
                })
                .await??;
                self.reload_with_known_failures(required).await
            })
            .await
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
        if let Loading::Repair { previous, required } = mode {
            check_repair_issues(&previous, &required, &issues)?;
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
        registrations.push(update::registration());
        registrations.extend(system::registrations(self.builtins.services().clone()).await?);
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
        let (registered, issues) = self
            .current
            .read()
            .await
            .as_ref()
            .map(|g| (g.registrations.clone(), g.issues.clone()))
            .unwrap_or_default();
        let directory = self.root().join("plugins");
        tokio::task::spawn_blocking(move || {
            let mut packages = packages::discover(&directory)?;
            // Discovery sorts the bare-name winner first, as in packages::find.
            packages.dedup_by(|a, b| a.name == b.name);
            let mut rows = Vec::with_capacity(packages.len());
            for p in packages {
                let family = json!(p.family);
                let dialect = match p.family {
                    Family::Native => Some("pm"),
                    Family::Legacy => registered
                        .iter()
                        .find(|r| r["plugin"] == p.name && r["dialect"] != "pm")
                        .and_then(|r| r["dialect"].as_str()),
                };
                let issue = issues.iter().find(|i| {
                    i["family"] == family && (i["plugin"].is_null() || i["plugin"] == p.name)
                });
                let state = if !p.enabled {
                    "disabled"
                } else if issue.is_some() {
                    "failed"
                } else {
                    "enabled"
                };
                let mut row = json!({
                    "name":p.name, "selector":p.name, "status":p.enabled, "enabled":p.enabled,
                    "state":state, "family":family, "dialect":dialect,
                    "error":issue.filter(|_| p.enabled).map(|i| &i["error"])
                });
                if p.family == Family::Native {
                    let metadata = pagermaid_wasm::Metadata::load(&p.path)
                        .ok()
                        .filter(|m| m.id == p.name);
                    row["version"] = json!(metadata.map(|m| m.version));
                    row["installed"] = true.into();
                }
                rows.push(row);
            }
            Ok(rows)
        })
        .await?
    }

    async fn plugin_index(&self) -> Result<Vec<Value>> {
        let mut rows = self.local_plugins().await?;
        if !rows.iter().any(|row| row["family"] == "legacy") {
            return Ok(rows);
        }
        let root = self.root().to_owned();
        tokio::task::spawn_blocking(move || {
            let versions = pagermaid_catalog::local_versions(&root)?;
            for row in rows.iter_mut().filter(|row| row["family"] == "legacy") {
                let name = row["name"]
                    .as_str()
                    .context("missing installed package name")?;
                let historical = versions.get(name);
                let distribution = crate::local_apt::installed_version(&root, name)?;
                ensure!(
                    historical.is_none() || distribution.is_none(),
                    "conflicting Python installation records"
                );
                row["installed"] = (historical.is_some() || distribution.is_some()).into();
                row["version"] = match distribution {
                    Some(version) => version.into(),
                    None => json!(historical.copied().flatten()),
                };
            }
            Ok(rows)
        })
        .await?
    }

    async fn reload_after_change(&self, repair: bool) -> Result<()> {
        if self.current.read().await.is_none() {
            Ok(())
        } else if repair {
            self.reload_available_locked().await
        } else {
            self.load_locked().await
        }
    }

    async fn toggle(&self, name: &str, enabled: bool) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = self.catalog_package(name)?;
        if self.local_receipt_version(&package, name)?.is_some() {
            return self.toggle_locked(name, enabled).await;
        }
        if package.family == Family::Legacy && package.path.is_file() {
            let checked = name.strip_prefix("legacy:").unwrap_or(name);
            let change = crate::catalog_admin::open(self.root())
                .await?
                .set_enabled_reversible(checked, enabled)
                .await?;
            return crate::catalog_admin::Changes::from(change)
                .activate(|| self.reload_after_change(!enabled))
                .await;
        }
        self.toggle_locked(name, enabled).await
    }

    async fn toggle_locked(&self, name: &str, enabled: bool) -> Result<()> {
        let directory = self.root().join("plugins");
        if let Some(change) = packages::StateChange::stage(&directory, name, enabled)? {
            self.reload_after_change(!enabled).await?;
            change.commit();
        }
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = self.catalog_package(name)?;
        if self.local_receipt_version(&package, name)?.is_some() {
            return self.remove_local_distribution(&package.name).await;
        }
        if package.family == Family::Legacy && package.path.is_file() {
            let checked = name.strip_prefix("legacy:").unwrap_or(name);
            let change = crate::catalog_admin::open(self.root())
                .await?
                .remove_local_reversible(checked)
                .await?;
            return crate::catalog_admin::Changes::from(change)
                .activate(|| self.reload_after_change(true))
                .await;
        }
        self.remove_locked(name).await
    }

    async fn remove_locked(&self, name: &str) -> Result<()> {
        let removed = packages::Removal::stage(&self.root().join("plugins"), name)?;
        if let Err(e) = self.reload_after_change(true).await {
            removed
                .rollback()
                .with_context(|| format!("rollback after removal failed: {e:#}"))?;
            return Err(e);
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
            "update" => self.admin_update(params).await,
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
            "plugins" => self.plugin_index().await.map(Value::Array),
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
            "catalog.list" | "catalog.search" | "catalog.show" => {
                self.catalog_read(operation, &params).await
            }
            "catalog.install" | "catalog.update" | "catalog.remove" => {
                let name = params["name"].as_str().context("missing plugin name")?;
                self.catalog_change(operation, name).await
            }
            "reload" => {
                self.reload().await?;
                Ok(json!({"registrations": self.registered().await.len()}))
            }
            _ => self.builtins.admin(operation, params).await,
        }
    }

    async fn manage(&self, handler: &str, event: &Event) -> Result<CallbackResult> {
        ensure!(handler == "reload", "unknown management handler");
        apt::owner(event)?;
        self.reload().await?;
        let reply = format!("Reloaded {} handlers.", self.registered().await.len());
        Ok(CallbackResult::handled(vec![event.response(reply)]))
    }
}

struct ActiveCallbacks<'a> {
    packet_id: u64,
    runtime: &'a Runtime,
    generation: &'a Generation,
}

fn apt_spelling(matched: &str, child: bool) -> &str {
    if child {
        matched
            .rsplit_once(' ')
            .map_or(matched, |(parent, _)| parent)
    } else {
        matched
    }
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
        if plugin == BUILTINS && sudo::targets_peer(handler) {
            return self
                .runtime
                .run_sudo(self.packet_id, handler, arguments, None)
                .await;
        }
        if plugin == MANAGEMENT && handler == "update" {
            self.runtime.run_update(self.packet_id, None).await?;
            return Ok(CallbackResult::handled(vec![]));
        }
        if plugin == MANAGEMENT && backup::handles(handler) {
            self.runtime
                .run_backup(self.packet_id, handler, None)
                .await?;
            return Ok(CallbackResult::handled(vec![]));
        }
        if plugin == MANAGEMENT && apt::handles(handler) {
            let prefix = registration["matched_prefix"].as_str().unwrap_or(",");
            let spelling = apt_spelling(
                registration["matched_command"].as_str().unwrap_or("apt"),
                registration["parent"].is_string(),
            );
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
        // Saved Messages refers to the session executing the RPC. Keep every log
        // operation bound to the account that issued the command across a session change.
        let log_owner = (plugin == crate::contract::ACCOUNT_COMMANDS
            && matches!(handler, "log" | "uslog"))
        .then(|| system::owner(event))
        .transpose()?;
        let management_transport = crate::user_commands::CommandTransport::new(
            self.runtime.transport.as_ref(),
            self.runtime.builtins.services(),
            log_owner,
        );
        let transport: &dyn Transport = if plugin == crate::contract::ACCOUNT_COMMANDS {
            &management_transport
        } else {
            self.runtime.transport.as_ref()
        };
        let mut result = match plugin {
            MANAGEMENT => {
                self.runtime
                    .manage(handler, event)
                    .await?
            }
            BUILTINS if handler == "status" => {
                let snapshot = self.runtime.health.status_snapshot();
                self.runtime
                    .builtins
                    .status(event, arguments, &self.generation.commands, snapshot)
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
        Command::Run | Command::CommandSnapshot | Command::Update { .. } => {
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
        Command::Apt { operation } => apt_cli::execute(instance, worker, operation).await,
        Command::Plugins => {
            apt_cli::execute(instance, worker, AptCommand::Status { json: true }).await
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
            serde_json::from_value(json!({"id":1,"chat_id":42,"outgoing":true,"text":",ping"}))?;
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
