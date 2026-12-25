mod admin_http_catalog;
mod apt;
mod apt_cli;
pub(crate) mod backup;
mod framework;
mod global_reload;
mod progress;
mod reconcile;
use reconcile::Activation;
mod ping;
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

#[derive(Debug)]
struct RestartRequired;
impl std::fmt::Display for RestartRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the previous Python generation could not be restored safely; use restart")
    }
}
impl std::error::Error for RestartRequired {}

enum Loading {
    Initial,
    HotReload,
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

pub(crate) fn builtin_rows(language: &pagermaid_services::i18n::Catalog) -> Vec<Value> {
    let mut registrations = Builtins::registrations_for(language);
    registrations.extend(crate::user_commands::registrations_for(language));
    registrations.extend(apt::registrations(language));
    registrations.extend(backup::registrations(language));
    registrations.push(update::registration(language));
    registrations.extend(system::registrations(language));
    registrations
}

struct Generation {
    // One publication lock per worker, shared by every route snapshot bound to it.
    worker_updates: Arc<Mutex<()>>,
    active_packets: watch::Sender<usize>,
    // Read-held by an admitted account action; write-held at generation
    // handoff to drain detached background RPCs before new hooks start.
    effects: Arc<RwLock<bool>>,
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
    // Hold only during the final transition. Live ingestion already bounds
    // queued and active packets; arrivals wait here for a complete new table.
    handoff: RwLock<()>,
    reload_fault: std::sync::atomic::AtomicBool,
    reload_lock: Mutex<()>,
    closing: watch::Sender<bool>,
    retirements: std::sync::Mutex<tokio::task::JoinSet<Result<()>>>,
    retiring_observers: std::sync::Mutex<Vec<Weak<Generation>>>,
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
            handoff: RwLock::new(()),
            reload_fault: std::sync::atomic::AtomicBool::new(false),
            reload_lock: Mutex::new(()),
            closing: watch::channel(false).0,
            retirements: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            retiring_observers: Default::default(),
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

    pub(crate) async fn configured_language(&self) -> Option<String> {
        let services = self.builtins.services().clone();
        tokio::task::spawn_blocking(move || services.language_name())
            .await
            .ok()?
            .ok()?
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
        // A callback retained from the prior table may be waiting for a
        // Telegram reply. Keep observation (never new handler dispatch) for it
        // until its pinned packets are done.
        if *generation.active_packets.borrow() != 0 && generation.extensions.has_live_worker() {
            let mut observers = self
                .retiring_observers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            observers.retain(|old| old.strong_count() != 0);
            observers.push(Arc::downgrade(&generation));
        }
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
        self.publish_locked(Loading::HotReload).await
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
        let mut handoff = None;
        let mut pre_started = false;
        self.publish_candidate_locked(
            Loading::Strict,
            false,
            false,
            &mut pre_started,
            &mut handoff,
        )
        .await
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
        self.activate_changes(changes, Activation::Update).await
    }

    async fn publish_locked(&self, mode: Loading) -> Result<()> {
        let mut handoff = None;
        let warm = !matches!(mode, Loading::Initial);
        let mut pre_started = false;
        let result = self
            .publish_candidate_locked(mode, warm, false, &mut pre_started, &mut handoff)
            .await;
        if result.is_err() && pre_started {
            // No package transaction owns this reload. Keep the old routes
            // and resume admission to their managed scheduler, without
            // rerunning unrelated startup/load-success hooks.
            let predecessor = self.current.read().await.clone();
            if let Some(old) = predecessor {
                let compensated = async {
                    old.extensions
                        .reload_phase(ReloadPhase::ReloadCheck)
                        .await?;
                    old.extensions.reload_phase(ReloadPhase::ReloadResume).await
                }
                .await;
                if let Err(error) = compensated {
                    self.record(format!(
                        "Could not resume prior plugin scheduler: {error:#}"
                    ));
                    if handoff.is_none() {
                        handoff = Some(self.handoff.write().await);
                    }
                    self.publish_reload_fault().await?;
                    return result.context(RestartRequired);
                }
            }
        }
        result
    }

    async fn publish_reload_fault(&self) -> Result<()> {
        self.reload_fault
            .store(true, std::sync::atomic::Ordering::Release);
        let old = self
            .current
            .read()
            .await
            .clone()
            .context("missing prior generation")?;
        old.extensions.retire_admission();
        *old.effects.write().await = false;
        let registrations: Vec<_> = old
            .registrations
            .iter()
            .filter(|row| row["dialect"] == "pm")
            .cloned()
            .collect();
        let mut issues = old.issues.clone();
        issues.push(json!({"family":"legacy","plugin":null,
            "error":"plugin reload could not restore the previous runtime; restart required"}));
        let degraded = Arc::new(Generation {
            worker_updates: old.worker_updates.clone(),
            active_packets: old.active_packets.clone(),
            effects: old.effects.clone(),
            commands: builtins::commands(&registrations)?,
            routes: Routes::new(registrations.clone())?,
            extensions: old.extensions.clone(),
            registrations,
            issues,
        });
        *self.current.write().await = Some(degraded);
        Ok(())
    }

    // Execution strategy and registration validation are independent. A warm
    // package generation must satisfy precisely the same validation policy as
    // a newly started one. Rollback ordinarily restores within the same host.
    async fn publish_candidate_locked<'a>(
        &'a self,
        mode: Loading,
        warm: bool,
        skip_pre: bool,
        pre_started: &mut bool,
        handoff: &mut Option<tokio::sync::RwLockWriteGuard<'a, ()>>,
    ) -> Result<()> {
        ensure!(!*self.closing.borrow(), "plugin runtime is closing");
        if warm && self.reload_fault.load(std::sync::atomic::Ordering::Acquire) {
            bail!(RestartRequired);
        }
        // A pre-hook may flush state that the next process reads during import.
        // Release the current-generation lock before calling into the old event loop.
        let previous = self.current.read().await.clone();
        if warm
            && previous
                .as_ref()
                .is_some_and(|g| !g.extensions.supports_transactional_reload())
        {
            bail!(RestartRequired);
        }
        if warm
            && previous
                .as_ref()
                .is_some_and(|g| g.extensions.pending_retirements())
        {
            bail!(RestartRequired);
        }
        if warm
            && previous
                .as_ref()
                .is_some_and(|g| g.extensions.has_worker() && !g.extensions.has_live_worker())
        {
            bail!(RestartRequired);
        }
        let predecessor = previous.filter(|generation| generation.extensions.has_live_worker());
        let startup = if let Some(predecessor) = &predecessor {
            if warm {
                predecessor
                    .extensions
                    .reload_phase(ReloadPhase::ReloadCheck)
                    .await
                    .context(RestartRequired)?;
            }
            if !skip_pre {
                *pre_started = true;
                predecessor
                    .extensions
                    .reload_phase(ReloadPhase::ReloadPre)
                    .await
                    .context("run legacy reload_pre hook")?;
            }
            WorkerStartup::StagedReload
        } else {
            WorkerStartup::Initial
        };
        let partial = matches!(mode, Loading::Initial | Loading::Repair { .. });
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
        let effects = Arc::new(RwLock::new(true));
        let endpoint = Arc::new(web_replies::Endpoint(framework::WorkerEndpoint {
            worker_updates: worker_updates.clone(),
            effects: effects.clone(),
            runtime: self.identity.clone(),
            account: self.transport.clone(),
        }));
        let extensions = if let Some(previous) = predecessor.as_ref().filter(|_| warm) {
            previous
                .extensions
                .reload(
                    self.root(),
                    worker.as_deref(),
                    endpoint,
                    if partial {
                        crate::extensions::LoadMode::Initial
                    } else {
                        crate::extensions::LoadMode::Strict
                    },
                )
                .await?
        } else if partial {
            Extensions::load_initial(self.root(), worker.as_deref(), endpoint, startup).await?
        } else {
            Extensions::load(self.root(), worker.as_deref(), endpoint, startup).await?
        };
        let issues = extensions.issues();
        if let Loading::Repair { previous, required } = mode {
            check_repair_issues(&previous, &required, &issues)?;
        }
        for issue in &issues {
            self.record(format!("Plugin load: {issue}"));
        }
        // Load one fresh catalog on every generation build. All built-in
        // modules see the same locale even when the on-disk catalog is edited
        // during reload, and custom YAML is decoded only once per generation.
        let services = self.builtins.services().clone();
        let language = tokio::task::spawn_blocking(move || services.language()).await??;
        let mut registrations = builtin_rows(&language);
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
            effects,
            issues,
            commands,
            extensions: Arc::new(extensions),
            registrations,
            routes,
        });
        // The old scheduler has been paused/drained, and the candidate has
        // passed complete route/issue validation. Clear old-generation hooks
        // and stop admitting old routes before starting the candidate's hooks.
        // Its requesting callback may remain suspended until reload returns.
        // Old conversation waiters must be able to receive replies while
        // pre-hooks drain or the candidate imports. Block new admission only
        // at the final transition. Keep this guard through any rollback repair.
        if handoff.is_none() {
            *handoff = Some(self.handoff.write().await);
        }
        if let Some(old) = predecessor.as_ref() {
            old.extensions.retire_admission();
            old.extensions
                .reload_phase(ReloadPhase::ReloadRetire)
                .await
                .context("retire previous legacy plugin resources")?;
            // Wait for account work already admitted from the previous
            // generation, then fence future detached scheduler/timer RPCs.
            // Authorized in-flight packet callbacks retain their old binding.
            *old.effects.write().await = false;
        }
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
        self.reload_fault
            .store(false, std::sync::atomic::Ordering::Release);
        self.health.reloaded();
        Ok(())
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
            let _handoff = self.handoff.read().await;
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
        // an independent built-in reply.
        let observation = async {
            if !rules.ignored
                && (generation.extensions.admitting()
                    || generation
                        .registrations
                        .iter()
                        .any(|row| row["dialect"] != "pm"))
            {
                generation
                    .extensions
                    .observe_packet(event, packet.id)
                    .await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let old_observation = async {
            if rules.ignored {
                return;
            }
            let observers: Vec<_> = {
                let mut list = self
                    .retiring_observers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                list.retain(|entry| {
                    entry
                        .upgrade()
                        .is_some_and(|old| *old.active_packets.borrow() != 0)
                });
                list.iter()
                    .filter_map(Weak::upgrade)
                    .filter(|old| !Arc::ptr_eq(&old.worker_updates, &generation.worker_updates))
                    .collect()
            };
            for old in observers {
                if let Ok(pin) = self
                    .deliveries
                    .pin_retired_observer(Arc::new(event.clone()), old.clone())
                {
                    if let Err(error) = old.extensions.observe_retired_packet(event, pin.id).await {
                        self.record(format!("Retained conversation observation: {error:#}"));
                    }
                }
            }
        };
        let (observed, routed, _) = tokio::join!(biased; observation, generation.routes.dispatch(event, &rules, &invoker), old_observation);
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

    pub async fn plugin_summary(&self) -> (usize, usize, usize) {
        let generation = self.current.read().await;
        let Some(generation) = generation.as_ref() else {
            return (0, 0, 0);
        };
        let mut plugins = std::collections::BTreeSet::new();
        let mut handlers = 0;
        for row in &generation.registrations {
            if row["dialect"] != "pm" {
                if let Some(name) = row["plugin"].as_str() {
                    plugins.insert(name.to_owned());
                }
                handlers += 1;
            }
        }
        (plugins.len(), handlers, generation.issues.len())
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
        if self.reload_fault.load(std::sync::atomic::Ordering::Acquire)
            || self
                .current
                .read()
                .await
                .as_ref()
                .is_some_and(|g| g.extensions.pending_retirements())
        {
            status["plugin_reload_requires_restart"] = Value::Bool(true);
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
                let dialect = registered
                    .iter()
                    .find(|r| r["plugin"] == p.name && r["dialect"] != "pm")
                    .and_then(|r| r["dialect"].as_str());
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
                let row = json!({
                    "name":p.name, "selector":p.name, "status":p.enabled, "enabled":p.enabled,
                    "state":state, "family":family, "dialect":dialect,
                    "error":issue.filter(|_| p.enabled).map(|i| &i["error"])
                });
                rows.push(row);
            }
            Ok(rows)
        })
        .await?
    }

    async fn plugin_index(&self) -> Result<Vec<Value>> {
        let mut rows = self.local_plugins().await?;
        if rows.is_empty() {
            return Ok(rows);
        }
        let root = self.root().to_owned();
        tokio::task::spawn_blocking(move || {
            let versions = pagermaid_catalog::local_versions(&root)?;
            for row in &mut rows {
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

    async fn toggle(&self, name: &str, enabled: bool) -> Result<()> {
        let runtime = self.identity.upgrade().context("plugin runtime closed")?;
        let name = name.to_owned();
        tokio::spawn(async move { runtime.toggle_owned(&name, enabled).await })
            .await
            .context("plugin mutation task")?
    }

    async fn toggle_owned(&self, name: &str, enabled: bool) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = self.catalog_package(name)?;
        if self.local_receipt_version(&package, name)?.is_some() {
            return self.toggle_locked(name, enabled).await;
        }
        if package.path.is_file() {
            let checked = name.strip_prefix("legacy:").unwrap_or(name);
            let change = crate::catalog_admin::open(self.root())
                .await?
                .set_enabled_reversible(checked, enabled)
                .await?;
            return self
                .activate_packages(Changes::from(change), !enabled)
                .await;
        }
        self.toggle_locked(name, enabled).await
    }

    async fn toggle_locked(&self, name: &str, enabled: bool) -> Result<()> {
        let directory = self.root().join("plugins");
        let package = packages::find(&directory, name)?;
        if let Some(change) = packages::StateChange::stage(&directory, name, enabled)? {
            let mut changes = Changes::default();
            changes.push_state(change, package.family, package.name);
            self.activate_packages(changes, !enabled).await?;
        }
        Ok(())
    }

    async fn remove(&self, name: &str) -> Result<()> {
        let runtime = self.identity.upgrade().context("plugin runtime closed")?;
        let name = name.to_owned();
        tokio::spawn(async move { runtime.remove_owned(&name).await })
            .await
            .context("plugin mutation task")?
    }

    async fn remove_owned(&self, name: &str) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        let package = self.catalog_package(name)?;
        if self.local_receipt_version(&package, name)?.is_some() {
            return self.remove_local_distribution(&package.name).await;
        }
        if package.path.is_file() {
            let checked = name.strip_prefix("legacy:").unwrap_or(name);
            let change = crate::catalog_admin::open(self.root())
                .await?
                .remove_local_reversible(checked)
                .await?;
            return self.activate_packages(Changes::from(change), true).await;
        }
        self.remove_locked(name).await
    }

    async fn remove_locked(&self, name: &str) -> Result<()> {
        let directory = self.root().join("plugins");
        let package = packages::find(&directory, name)?;
        let removed = packages::Removal::stage(&directory, name)?;
        let mut changes = Changes::default();
        changes.push_removal(removed, package.family, package.name);
        self.activate_packages(changes, true).await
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
                json!({"version":pagermaid_model::VERSION,"health":self.health_details().await,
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
        let (result, attempted) = progress::run(
            self,
            event,
            None,
            Some(progress::Notice::delayed(
                "progress_reload",
                "Reloading plugins…",
            )),
            self.reload(),
        )
        .await;
        if let Err(error) = result {
            if attempted {
                self.record(format!("reload: {error:#}"));
                // Replace the transient notice on failure; retain the original
                // error result for health accounting and SDK callers.
                progress::failed(self, event, None).await;
            }
            return Err(error);
        }
        let services = self.builtins.services().clone();
        let language = tokio::task::spawn_blocking(move || services.language().unwrap_or_default())
            .await
            .unwrap_or_default();
        let reply = language.text("reload_all_success", "Reloaded all plugins.");
        Ok(CallbackResult::handled(vec![
            event.response(reply.to_owned())
        ]))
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
        let detailed_id = plugin == BUILTINS
            && handler == "id"
            && system::owner(event).is_ok()
            && event
                .raw
                .as_ref()
                .is_some_and(|r| r["tl"].is_string() || r["reply_to_message_id"].is_i64());
        let log_owner = (detailed_id
            || (plugin == crate::contract::ACCOUNT_COMMANDS && matches!(handler, "log" | "uslog")))
        .then(|| system::owner(event))
        .transpose()?;
        let management_transport = crate::user_commands::CommandTransport::new(
            self.runtime.transport.as_ref(),
            self.runtime.builtins.services(),
            log_owner,
        );
        let transport: &dyn Transport =
            if detailed_id || plugin == crate::contract::ACCOUNT_COMMANDS {
                &management_transport
            } else {
                self.runtime.transport.as_ref()
            };
        // Pin the target's admission through callback execution AND deferred
        // Telegram actions. A stale packet can otherwise run old code after a
        // successful targeted unload or send a reply computed before cutover.
        let _legacy_admission =
            if matches!(registration["dialect"].as_str(), Some("pyro" | "modify")) {
                let guard = self
                    .generation
                    .extensions
                    .legacy_owner_gate(plugin)?
                    .read_owned()
                    .await;
                if guard.contains(handler) {
                    return Ok(CallbackResult::default());
                }
                Some(guard)
            } else {
                None
            };
        let mut result = match plugin {
            MANAGEMENT => self.runtime.manage(handler, event).await?,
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
                    let (result, attempted) = progress::run(
                        self.runtime,
                        event,
                        None,
                        Some(progress::Notice::delayed(
                            "progress_reload",
                            "Reloading plugins…",
                        )),
                        async {
                            let _guard = self.runtime.reload_lock.lock().await;
                            self.runtime.reload_available_locked().await
                        },
                    )
                    .await;
                    if let Err(error) = result {
                        if attempted {
                            progress::failed(self.runtime, event, None).await;
                        }
                        return Err(error.context("load the selected plugin language"));
                    }
                }
                outcome
            }
            BUILTINS if detailed_id => {
                let mut account = registration.clone();
                account["plugin"] = crate::contract::ACCOUNT_COMMANDS.into();
                crate::user_commands::invoke(&account, event, arguments, transport).await?
            }
            BUILTINS if handler == "ping" => {
                let mut approved = self
                    .runtime
                    .builtins
                    .invoke(registration, event, arguments, &self.generation.commands)
                    .await?;
                if let Some(progress) = approved.actions.pop() {
                    let lang = self.runtime.builtins.services().language()?;
                    ping::measure(event, progress, self.runtime.transport.as_ref(), &lang).await?;
                }
                approved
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
                self.generation
                    .extensions
                    .invoke_packet(registration, event, arguments, self.packet_id)
                    .await?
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
        Command::Run(_) | Command::CommandSnapshot | Command::Update { .. } => {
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
        Command::Reload => apt_cli::reload(instance, worker).await,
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
        Command::Init(_) => Err(anyhow!("initialization already handled by the entry point")),
    }
}

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_builtin_help_uses_the_selected_catalog() -> Result<()> {
        use pagermaid_services::i18n::Catalog;
        let root = tempfile::tempdir()?;
        let defaults = builtin_rows(&Catalog::default());
        for (code, source) in [
            ("en", include_str!("../../../languages/built-in/en.yml")),
            (
                "zh-cn",
                include_str!("../../../languages/built-in/zh-cn.yml"),
            ),
            (
                "zh-tw",
                include_str!("../../../languages/built-in/zh-tw.yml"),
            ),
            ("ja", include_str!("../../../languages/built-in/ja.yml")),
        ] {
            // Compare with the source directly so English fallback cannot hide a missing key.
            let translations: Value = serde_yaml_ng::from_str(source)?;
            let language = Catalog::load(root.path(), Some(code));
            let rows = builtin_rows(&language);
            assert_eq!(rows.len(), defaults.len());
            let mut children = std::collections::BTreeMap::new();
            for (row, default) in rows.iter().zip(&defaults) {
                let Some(name) = row["command"].as_str() else {
                    continue;
                };
                let description = row["description"].as_str().unwrap_or_default();
                assert!(!description.trim().is_empty(), "{code}: {name}");
                if let Some(parent) = row["parent"].as_str() {
                    let key = format!("{parent}_{name}_des");
                    assert_eq!(translations[&key], description, "{code}: {key}");
                    let mut expected = default.clone();
                    if code == "en" {
                        assert_eq!(expected["description"], description, "{key}");
                    } else {
                        assert_ne!(expected["description"], description, "{code}: {key}");
                    }
                    // Localization must preserve the child order, handler and permission.
                    expected["description"] = description.into();
                    assert_eq!(row, &expected, "{code}: {key}");
                    children.entry(parent).or_insert_with(Vec::new).push(name);
                    continue;
                }
                let stem = match name {
                    "selfprune" => "sp",
                    "yourprune" => "yp",
                    "sysinfo" => {
                        assert!(description.contains(language.text("sysinfo_disk", "missing")));
                        assert!(!description.contains("{fields}"));
                        continue;
                    }
                    name => name,
                };
                assert_eq!(
                    translations[format!("{stem}_des")],
                    description,
                    "{code}: {name}"
                );
                if name == "reload" {
                    assert_eq!(row["parameters"], language.text("reload_parameters", ""));
                }
            }
            assert_eq!(
                children["apt"],
                [
                    "install", "remove", "status", "enable", "disable", "upload", "update",
                    "search", "show", "list", "export", "move", "setting", "source",
                ]
            );
            assert_eq!(
                children["sudo"],
                [
                    "on", "off", "add", "remove", "list", "glist", "gaddu", "gdelu", "gaddp",
                    "gdelp", "uaddp", "udelp", "grename",
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn custom_child_help_is_scoped_to_the_parent() -> Result<()> {
        use pagermaid_services::i18n::Catalog;
        let root = tempfile::tempdir()?;
        let dir = root.path().join("languages");
        std::fs::create_dir(&dir)?;
        std::fs::write(
            dir.join("custom.yml"),
            "apt_list_des: 'Available packages'\nsudo_list_des: 'Members'\napt_source_des: 'Feeds'\n",
        )?;
        let rows = builtin_rows(&Catalog::load(root.path(), Some("custom")));
        for (handler, description) in [
            ("apt.list", "Available packages"),
            ("sudo.list", "Members"),
            ("apt_source", "Feeds"),
            ("apt.remove", "Uninstall the specified plugin."),
        ] {
            let row = rows.iter().find(|r| r["handler"] == handler).unwrap();
            assert_eq!(row["description"], description, "{handler}");
        }
        Ok(())
    }

    #[test]
    fn locale_generation_uses_one_fresh_consistent_snapshot() -> Result<()> {
        use pagermaid_services::i18n::Catalog;
        let root = tempfile::tempdir()?;
        let dir = root.path().join("languages/built-in");
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("custom.yml");
        std::fs::write(
            &file,
            "help_des: 'old help'\nbio_des: 'old bio'\nrestart_des: 'old restart'\n",
        )?;
        let old = Catalog::load(root.path(), Some("custom"));
        std::fs::write(
            &file,
            "help_des: 'new help'\nbio_des: 'new bio'\nrestart_des: 'new restart'\n",
        )?;
        let lookup = |rows: Vec<Value>, command: &str| {
            rows.into_iter().find(|r| r["command"] == command).unwrap()["description"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            lookup(Builtins::registrations_for(&old), "help"),
            "old help"
        );
        assert_eq!(
            lookup(crate::user_commands::registrations_for(&old), "bio"),
            "old bio"
        );
        assert_eq!(
            lookup(system::registrations(&old).to_vec(), "restart"),
            "old restart"
        );
        let next = Catalog::load(root.path(), Some("custom"));
        assert_eq!(
            lookup(Builtins::registrations_for(&next), "help"),
            "new help"
        );
        assert_eq!(
            lookup(crate::user_commands::registrations_for(&next), "bio"),
            "new bio"
        );
        assert_eq!(
            lookup(system::registrations(&next).to_vec(), "restart"),
            "new restart"
        );
        Ok(())
    }

    #[test]
    #[ignore = "offline fresh custom-language generation benchmark"]
    fn locale_generation_snapshot_benchmark() -> Result<()> {
        use pagermaid_services::i18n::Catalog;
        use std::time::Instant;
        let root = tempfile::tempdir()?;
        let dir = root.path().join("languages/built-in");
        std::fs::create_dir_all(&dir)?;
        let mut content = String::from(
            "help_des: 'fixture help'\nbio_des: 'fixture bio'\nrestart_des: 'fixture restart'\n",
        );
        for i in 0..1000 {
            content.push_str(&format!(
                "extra_{i}: 'sample translation for local benchmark'\n"
            ));
        }
        std::fs::write(dir.join("custom.yml"), content)?;
        let load = || Catalog::load(root.path(), Some("custom"));
        let mut old = Vec::new();
        let mut new = Vec::new();
        for n in 0..31 {
            for baseline in if n % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                let start = Instant::now();
                let lang = load();
                let builtins = Builtins::registrations_for(&lang);
                let users = if baseline {
                    crate::user_commands::registrations_for(&load())
                } else {
                    crate::user_commands::registrations_for(&lang)
                };
                let sys = if baseline {
                    system::registrations(&load())
                } else {
                    system::registrations(&lang)
                };
                assert!(!builtins.is_empty() && !users.is_empty() && !sys.is_empty());
                if baseline {
                    old.push(start.elapsed());
                } else {
                    new.push(start.elapsed());
                }
            }
        }
        old.sort();
        new.sort();
        println!("same custom locale 1003 rows n=31: three independent loads {:?}, one generation snapshot {:?}; custom YAML file loads/parses 3->1",old[15],new[15]);
        Ok(())
    }

    #[tokio::test]
    async fn retiring_generation_finishes_its_packets_and_is_drained_on_shutdown() -> Result<()> {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let runtime = Runtime::open(instance, None, Arc::new(Replay::new(None)?))?;
        runtime.reload().await?;
        let old = runtime.generation().await?;
        let event: Event =
            serde_json::from_value(json!({"id":1,"chat_id":42,"outgoing":true,"text":",ping"}))?;
        let pinned = runtime
            .deliveries
            .pin(Arc::new(event.clone()), old.clone())?;
        runtime.reload().await?;
        old.extensions.observe_packet(&event, pinned.id).await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), runtime.close_plugins()).await??;
        assert!(old
            .extensions
            .observe_packet(&event, pinned.id)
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
        // Adding the first worker to a generation with only builtins is a cold load.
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
        // A global discovery error can precede a candidate's ready frame.
        let dialects = root.path().join("data/plugin_dialects.json");
        fs::write(&dialects, "{")?;
        assert!(runtime.reload().await.is_err());
        fs::remove_file(dialects)?;
        assert!(Arc::ptr_eq(&original, &runtime.generation().await?));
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
        let resumed = phases.iter().position(|phase| *phase == "resumed").unwrap();
        assert!(
            entries[..=resumed]
                .iter()
                .all(|(pid, _)| *pid == entries[0].0),
            "hot reload restarted the interpreter"
        );
        let recovered = entries.last().unwrap().0;
        assert_ne!(
            recovered, entries[0].0,
            "watchdog did not replace the crashed worker"
        );
        assert!(entries[resumed + 1..]
            .iter()
            .all(|(pid, _)| *pid == recovered));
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
