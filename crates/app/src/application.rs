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

    async fn relogin(&self, _request: pagermaid_web::Relogin) -> Result<pagermaid_web::LoginState> {
        bail!("this account does not support session replacement")
    }
}

enum Loading<'batch> {
    Initial,
    Install {
        changes: &'batch mut Changes,
        failed: &'batch mut Vec<String>,
    },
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

// An early observation is only valid for the same SDK clients. A queued
// update must not keep the old interpreter alive across a reload.
pub(crate) struct QueuedUpdate {
    event: Arc<Event>,
    observation: tokio::task::JoinSet<Result<Option<(Weak<Extensions>, u64)>>>,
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
    // Queue new packets while replacing the plugin table.
    handoff: RwLock<()>,
    reload_lock: Mutex<()>,
    closing: watch::Sender<bool>,
    retirements: std::sync::Mutex<tokio::task::JoinSet<Result<()>>>,
    retiring_observers: std::sync::Mutex<Vec<Weak<Generation>>>,
    pub health: Health,
    pub(crate) worker_concurrency: usize,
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
        let worker_concurrency =
            crate::extensions::worker_concurrency(&builtins.services().config()?)?;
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
            reload_lock: Mutex::new(()),
            closing: watch::channel(false).0,
            retirements: std::sync::Mutex::new(tokio::task::JoinSet::new()),
            retiring_observers: Default::default(),
            health: Health::new(),
            worker_concurrency,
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

    /// Revalidate changed, enabled packages, without letting an unchanged,
    /// already-failed package block updates to the rest of the generation.
    async fn activate_package_update(&self, changes: Changes) -> Result<()> {
        self.activate_changes(changes, Activation::Update).await
    }

    async fn publish_locked(&self, mode: Loading<'_>) -> Result<()> {
        let mut handoff = None;
        let result = self.publish_candidate_locked(mode, &mut handoff).await;
        if result.is_err() && handoff.is_some() {
            self.keep_builtins_locked().await?;
        }
        result
    }

    // A global import failure after cleanup must leave -reload available.
    async fn keep_builtins_locked(&self) -> Result<()> {
        let old = self
            .current
            .read()
            .await
            .clone()
            .context("missing prior generation")?;
        if old.extensions.admitting() {
            return Ok(());
        }
        *old.effects.write().await = false;
        let registrations: Vec<_> = old
            .registrations
            .iter()
            .filter(|row| row["dialect"] == "pm")
            .cloned()
            .collect();
        let issues = vec![json!({"family":"legacy","plugin":null,"error":"plugin reload failed"})];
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

    async fn publish_candidate_locked<'a>(
        &'a self,
        mut mode: Loading<'_>,
        handoff: &mut Option<tokio::sync::RwLockWriteGuard<'a, ()>>,
    ) -> Result<()> {
        ensure!(!*self.closing.borrow(), "plugin runtime is closing");
        let predecessor = self
            .current
            .read()
            .await
            .clone()
            .filter(|g| g.extensions.has_live_worker());
        if let Some(old) = predecessor.as_ref().filter(|g| g.extensions.admitting()) {
            // A pre-hook may still need a reply delivered through the old routes.
            old.extensions.reload_phase(ReloadPhase::ReloadPre).await?;
            *handoff = Some(self.handoff.write().await);
            old.extensions.retire_admission();
            old.extensions
                .reload_phase(ReloadPhase::ReloadRetire)
                .await?;
            *old.effects.write().await = false;
        }
        let load = match mode {
            Loading::Strict => crate::extensions::LoadMode::Strict,
            Loading::Initial | Loading::Repair { .. } => crate::extensions::LoadMode::Initial,
            _ => crate::extensions::LoadMode::Available,
        };
        let staged = predecessor.is_some() || matches!(mode, Loading::Install { .. });
        let startup = if staged {
            WorkerStartup::StagedReload
        } else {
            WorkerStartup::Initial
        };
        let resident = predecessor
            .as_ref()
            .and_then(|g| g.extensions.python())
            .filter(|worker| worker.resident());
        let worker = if resident.is_none() {
            self.instance.worker(self.explicit_worker.as_deref()).ok()
        } else {
            None
        };
        let (extensions, worker_updates, effects, issues) = loop {
            let worker_updates = Arc::new(Mutex::new(()));
            let effects = Arc::new(RwLock::new(true));
            let endpoint = Arc::new(web_replies::Endpoint(framework::WorkerEndpoint {
                worker_updates: worker_updates.clone(),
                effects: effects.clone(),
                runtime: self.identity.clone(),
                account: self.transport.clone(),
            }));
            let extensions = Extensions::build(
                self.root(),
                worker.as_deref(),
                endpoint,
                load,
                startup,
                resident,
                self.worker_concurrency,
            )
            .await?;
            let issues = extensions.issues();
            for issue in &issues {
                self.record(format!("Plugin load: {issue}"));
            }
            if let Loading::Install { changes, failed } = &mut mode {
                let rejected = issues
                    .iter()
                    .filter_map(|issue| issue["plugin"].as_str())
                    .filter(|name| {
                        changes
                            .updated_packages()
                            .contains(&(Family::Legacy, name.to_string()))
                    })
                    .map(str::to_owned)
                    .collect::<std::collections::BTreeSet<_>>();
                if !rejected.is_empty() {
                    // Retire the unpublished candidate before restoring its files.
                    // Each retry removes at least one target from this batch.
                    extensions.shutdown().await?;
                    changes.rollback_installs(&rejected).await?;
                    failed.extend(rejected);
                    continue;
                }
            }
            break (extensions, worker_updates, effects, issues);
        };
        if let Loading::Repair { previous, required } = mode {
            check_repair_issues(&previous, &required, &issues)?;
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
        if handoff.is_none() {
            *handoff = Some(self.handoff.write().await);
        }
        if staged {
            next.extensions
                .reload_phase(if predecessor.is_none() {
                    ReloadPhase::Startup
                } else {
                    ReloadPhase::Reloaded
                })
                .await
                .context("activate replacement legacy plugins")?;
        }
        // Each packet retains one generation. In-flight callbacks finish with their original bindings.
        let previous = self.current.write().await.replace(next);
        if let Some(previous) = previous {
            self.retire(previous);
        }
        self.health.reloaded();
        Ok(())
    }

    /// Change help metadata and shared SDK translations without replacing listeners.
    async fn refresh_language(&self, name: &str) -> Result<()> {
        let generation = self.generation().await?;
        let _update = generation.worker_updates.lock().await;
        let current = self.generation().await?;
        let root = self.root().to_owned();
        let language = name.to_owned();
        let mut rows = tokio::task::spawn_blocking(move || {
            builtin_rows(&pagermaid_services::i18n::Catalog::load(
                &root,
                Some(&language),
            ))
        })
        .await?;
        rows.extend(
            current
                .registrations
                .iter()
                .filter(|row| row["dialect"] != "pm")
                .cloned(),
        );
        let next = Generation {
            commands: builtins::commands(&rows)?,
            routes: Routes::new(rows.clone())?,
            registrations: rows,
            extensions: current.extensions.clone(),
            issues: current.issues.clone(),
            worker_updates: current.worker_updates.clone(),
            effects: current.effects.clone(),
            active_packets: current.active_packets.clone(),
        };
        if let Some(worker) = current.extensions.python() {
            worker.set_language(name).await?;
        }
        *self.current.write().await = Some(Arc::new(next));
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
            self.publish_locked(Loading::Initial)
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
        self.route_update(Arc::new(event), None).await
    }

    pub(crate) fn queue_update(self: &Arc<Self>, event: Event) -> QueuedUpdate {
        let event = Arc::new(event);
        let mut observation = tokio::task::JoinSet::new();
        let app = self.clone();
        let incoming = event.clone();
        observation.spawn(async move {
            let (generation, packet) = {
                let _handoff = app.handoff.read().await;
                let generation = app.generation().await?;
                if !generation.extensions.has_live_worker() {
                    return Ok(None);
                }
                let packet = app.deliveries.pin(incoming.clone(), generation.clone())?;
                (generation, packet)
            };
            if app
                .builtins
                .rules(&incoming, &generation.commands)
                .await?
                .ignored
            {
                return Ok(None);
            }
            let (result, _) = tokio::join!(
                generation.extensions.observe_packet(&incoming, packet.id),
                app.observe_retired(&incoming, &generation)
            );
            // A failed notification must not discard independent commands or
            // replay a possibly delivered reply when the handlers run later.
            if let Err(error) = result {
                app.record(format!("Queued conversation observation: {error:#}"));
            }
            Ok(Some((Arc::downgrade(&generation.extensions), packet.id)))
        });
        QueuedUpdate { event, observation }
    }

    pub(crate) async fn dispatch_queued(&self, mut update: QueuedUpdate) -> Result<()> {
        let observed = update
            .observation
            .join_next()
            .await
            .expect("queued observation")?;
        self.route_update(update.event, observed?).await
    }

    async fn route_update(
        &self,
        event: Arc<Event>,
        observed: Option<(Weak<Extensions>, u64)>,
    ) -> Result<()> {
        let work = self.health.begin();
        let (generation, packet, observed) = {
            let _handoff = self.handoff.read().await;
            let current = self.current.read().await;
            let generation = current
                .as_ref()
                .context("no active plugin generation")?
                .clone();
            let id = observed.and_then(|(worker, id)| {
                Weak::ptr_eq(&worker, &Arc::downgrade(&generation.extensions)).then_some(id)
            });
            let packet = self
                .deliveries
                .pin_delivery(event.clone(), generation.clone(), id)?;
            (generation, packet, id.is_some())
        };
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        let invoker = ActiveCallbacks {
            runtime: self,
            generation: &generation,
            packet_id: packet.id,
            observed,
        };
        // Conversation waiters also need packets without a routed Python callback.
        // Run notification alongside routing so a stalled interpreter cannot delay
        // an independent built-in reply.
        let observation = async {
            if !observed
                && !rules.ignored
                && (generation.extensions.admitting()
                    || generation
                        .registrations
                        .iter()
                        .any(|row| row["dialect"] != "pm"))
            {
                generation
                    .extensions
                    .observe_packet(&event, packet.id)
                    .await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let old_observation = async {
            if !observed && !rules.ignored {
                self.observe_retired(&event, &generation).await;
            }
        };
        let (observed, routed, _) = tokio::join!(biased; observation, generation.routes.dispatch(&event, &rules, &invoker), old_observation);
        routed?;
        observed.context("notify legacy conversation waiters")?;
        work.complete();
        Ok(())
    }

    async fn observe_retired(&self, event: &Arc<Event>, generation: &Generation) {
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
                .pin_retired_observer(event.clone(), old.clone())
            {
                if let Err(error) = old.extensions.observe_retired_packet(event, pin.id).await {
                    self.record(format!("Retained conversation observation: {error:#}"));
                }
            }
        }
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
        if let Some(client) = self
            .current
            .read()
            .await
            .as_ref()
            .and_then(|g| g.extensions.python())
        {
            status["legacy_worker"] = client.load();
        }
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
}

struct ActiveCallbacks<'a> {
    packet_id: u64,
    observed: bool,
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
        // Already running callbacks may finish. Do not start another
        // listener from a packet that still holds the retired route table.
        if matches!(registration["dialect"].as_str(), Some("pyro" | "modify"))
            && !self.generation.extensions.admitting()
        {
            return Ok(CallbackResult::default());
        }
        let mut result = match plugin {
            MANAGEMENT => bail!("unknown management handler {handler}"),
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
                let _guard = self.runtime.reload_lock.lock().await;
                let outcome = self
                    .runtime
                    .builtins
                    .invoke(registration, event, arguments, &self.generation.commands)
                    .await?;
                if outcome.handled
                    && self.runtime.configured_language().await.as_deref() == Some(arguments.trim())
                {
                    self.runtime.refresh_language(arguments.trim()).await?;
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
                    .invoke_packet(registration, event, self.observed, self.packet_id)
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
    async fn retained_observations_cannot_extend_each_other() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(
            Instance::open(root.path())?,
            None,
            Arc::new(Replay::new(None)?),
        )?;
        runtime.reload().await?;
        let old = runtime.generation().await?;
        let event = Arc::new(serde_json::from_value::<Event>(
            json!({"id":1,"chat_id":42}),
        )?);
        let callback = runtime.deliveries.pin(event.clone(), old.clone())?;
        old.extensions.retire_admission();
        let observer = runtime
            .deliveries
            .pin_retired_observer(event.clone(), old.clone())?;
        drop(callback);
        assert!(runtime
            .deliveries
            .pin_retired_observer(event, old.clone())
            .is_err());
        drop(observer);
        assert_eq!(*old.active_packets.borrow(), 0);
        runtime.close_plugins().await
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
    async fn reload_skips_broken_plugins_and_watchdog_recovers_crashes() -> Result<()> {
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
        // Wait for the initial async startup hooks before breaking discovery.
        runtime.dispatch(event(20, "ready")?).await?;
        let original = runtime.generation().await?;
        // A global discovery error can precede a candidate's ready frame.
        let dialects = root.path().join("data/plugin_dialects.json");
        fs::write(&dialects, "{")?;
        let error = runtime.reload().await.unwrap_err();
        fs::remove_file(dialects)?;
        assert!(!original.extensions.admitting(), "{error:#}");
        let broken = plugins.join("broken.py");
        fs::write(&broken, "raise RuntimeError('invalid candidate')")?;
        runtime.reload().await?;
        assert_eq!(runtime.issues().await[0]["plugin"], "broken");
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
                "ready",
                "pre",
                "loaded",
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
