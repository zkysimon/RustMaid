//! Adapter between the app's router and the Pyro/Modify compatibility worker.

mod deadlines;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::{bail, ensure, Context, Result};
use pagermaid_legacy_client::{
    LegacyClient, Propagation, Registration, ReloadPhase, StartupIssue, Timeouts, WorkerStartup,
};
use pagermaid_model::Event;
use serde_json::{json, Value};

use crate::{
    contract::{is_builtin, CallbackResult},
    packages::{self, Family},
    transport::Transport,
};
use deadlines::WorkerDeadlines;

pub(crate) fn worker_concurrency(config: &Value) -> Result<usize> {
    use pagermaid_legacy_client::{DEFAULT_CONCURRENCY, MAX_CONCURRENCY};
    let value = &config["health"]["worker_concurrency"];
    if value.is_null() {
        return Ok(DEFAULT_CONCURRENCY);
    }
    let limit = value
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| (1..=MAX_CONCURRENCY).contains(n))
        .with_context(|| format!("health.worker_concurrency must be 1..={MAX_CONCURRENCY}"))?;
    Ok(limit)
}

struct Legacy {
    client: LegacyClient,
    deadlines: WorkerDeadlines,
}

pub(crate) struct LegacyReport {
    pub(crate) registrations: Vec<Value>,
    pub(crate) issues: Vec<Value>,
}

pub struct Extensions {
    legacy: Option<Legacy>,
    registrations: Vec<Value>,
    issues: Vec<Value>,
    stopping: AtomicBool,
    retiring: AtomicBool,
}

fn check_owner(id: &str) -> Result<()> {
    ensure!(!is_builtin(id), "reserved plugin identity {id:?}");
    Ok(())
}

fn legacy_rpc_error(error: anyhow::Error) -> String {
    error
        .downcast_ref::<pagermaid_telegram::TransportError>()
        .map(|cause| cause.as_json().to_string())
        .unwrap_or_else(|| format!("{error:#}"))
}

#[derive(Clone, Copy)]
pub(crate) enum LoadMode {
    Strict,
    // Skip broken plugins while still surfacing a worker-wide failure.
    Available,
    Initial,
}

impl LoadMode {
    fn accept<T>(
        self,
        result: Result<T>,
        family: Family,
        plugin: Option<&str>,
        issues: &mut Vec<Value>,
    ) -> Result<Option<T>> {
        match (self, result) {
            (_, Ok(value)) => Ok(Some(value)),
            (Self::Strict | Self::Available, Err(error)) => Err(error),
            (Self::Initial, Err(error)) => {
                issues.push(
                    json!({"family": family, "plugin": plugin, "error": format!("{error:#}")}),
                );
                Ok(None)
            }
        }
    }
}

impl LegacyReport {
    pub(crate) fn validate(
        names: BTreeSet<String>,
        mut registrations: Vec<Registration>,
        reported: Vec<StartupIssue>,
        mode: LoadMode,
    ) -> Result<Self> {
        let check_active = |id: &str| -> Result<()> {
            check_owner(id)?;
            ensure!(
                names.contains(id),
                "legacy worker reported an unknown or disabled plugin {id:?}"
            );
            Ok(())
        };
        let mut failed = BTreeSet::new();
        for issue in &reported {
            check_active(&issue.plugin)?;
            failed.insert(issue.plugin.as_str());
        }
        if matches!(mode, LoadMode::Strict) && !reported.is_empty() {
            let details = reported
                .iter()
                .map(|issue| format!("{}: {}", issue.plugin, issue.error))
                .collect::<Vec<_>>()
                .join("\n");
            bail!("legacy plugins failed to load:\n{details}");
        }

        registrations.retain(|row| !failed.contains(row.plugin.as_str()));
        let mut wire = Vec::with_capacity(registrations.len());
        for row in &registrations {
            check_active(&row.plugin)?;
            ensure!(
                !row.builtin
                    && matches!(
                        row.dialect,
                        pagermaid_router::Dialect::Pyro | pagermaid_router::Dialect::Modify
                    ),
                "worker may register only Pyro or Modify handlers"
            );
            wire.push(serde_json::to_value(row)?);
        }
        // A bad worker matcher must be rejected before its rows reach the
        // combined router that also serves the builtins.
        pagermaid_router::Router::new(Default::default(), registrations)
            .context("validate legacy worker routes")?;
        Ok(Self {
            registrations: wire,
            issues: reported
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<_>>()?,
        })
    }
}

impl Legacy {
    async fn load(
        root: &Path,
        worker: Option<&Path>,
        names: BTreeSet<String>,
        transport: Arc<dyn Transport>,
        mode: LoadMode,
        startup: WorkerStartup,
        predecessor: Option<&LegacyClient>,
        concurrency: usize,
    ) -> Result<(Self, LegacyReport)> {
        for name in &names {
            check_owner(name)?;
        }
        let deadlines = WorkerDeadlines::load(root).await?;
        let timeouts = Timeouts {
            shutdown: deadlines.shutdown,
            ..Timeouts::default()
        };
        let invoke = move |action| {
            let transport = Arc::clone(&transport);
            async move { transport.invoke(action).await.map_err(legacy_rpc_error) }
        };
        let client = if let Some(predecessor) = predecessor {
            predecessor
                .stage_generation(deadlines.shutdown, invoke)
                .await
                .context("stage plugins in the running legacy interpreter")?
                .context("the running Python worker cannot reload in place; use restart")?
        } else {
            let program = worker.context("enabled Python plugins require the legacy worker")?;
            LegacyClient::start_with_concurrency(
                program,
                root,
                timeouts,
                startup,
                concurrency,
                invoke,
            )
            .await
            .with_context(|| format!("start legacy plugin worker {}", program.display()))?
        };
        let registrations = client.registrations().to_vec();
        let reported = client.issues().to_vec();
        let report = tokio::task::spawn_blocking(move || {
            LegacyReport::validate(names, registrations, reported, mode)
        })
        .await
        .context("legacy registration task failed")
        .and_then(|result| result);
        match report {
            Ok(report) => Ok((Self { client, deadlines }, report)),
            Err(error) => {
                client
                    .shutdown()
                    .await
                    .with_context(|| format!("legacy registration failed: {error:#}"))?;
                Err(error)
            }
        }
    }
}

impl Extensions {
    #[cfg(test)]
    pub async fn load(
        root: &Path,
        worker: Option<&Path>,
        transport: Arc<dyn Transport>,
        startup: WorkerStartup,
    ) -> Result<Self> {
        Self::build(
            root,
            worker,
            transport,
            LoadMode::Strict,
            startup,
            None,
            pagermaid_legacy_client::DEFAULT_CONCURRENCY,
        )
        .await
    }

    /// Build the first live generation with every available extension.
    #[cfg(test)]
    pub async fn load_initial(
        root: &Path,
        worker: Option<&Path>,
        transport: Arc<dyn Transport>,
        startup: WorkerStartup,
    ) -> Result<Self> {
        Self::build(
            root,
            worker,
            transport,
            LoadMode::Initial,
            startup,
            None,
            pagermaid_legacy_client::DEFAULT_CONCURRENCY,
        )
        .await
    }

    pub(super) async fn build(
        root: &Path,
        worker: Option<&Path>,
        transport: Arc<dyn Transport>,
        mode: LoadMode,
        startup: WorkerStartup,
        predecessor: Option<&LegacyClient>,
        concurrency: usize,
    ) -> Result<Self> {
        let directory = root.to_owned();
        let legacy_names = tokio::task::spawn_blocking(move || -> Result<_> {
            let root = directory
                .canonicalize()
                .context("resolve plugin instance directory")?;
            Ok(packages::discover(&root.join("plugins"))?
                .into_iter()
                .filter(|p| p.enabled)
                .map(|p| p.name)
                .collect::<BTreeSet<_>>())
        })
        .await
        .context("discover Python plugins")??;
        let mut extensions = Self {
            legacy: None,
            registrations: Vec::new(),
            issues: Vec::new(),
            stopping: AtomicBool::new(false),
            retiring: AtomicBool::new(false),
        };
        // An ordinary final-plugin removal still opens an empty generation in
        // the resident host. Reinstalling later must not start another process.
        if !legacy_names.is_empty() || predecessor.is_some() {
            // The worker imports the enabled Python packages in one process. Only
            // publish its registrations after the entire ready frame is accepted.
            let candidate = Legacy::load(
                root,
                worker,
                legacy_names,
                transport,
                mode,
                startup,
                predecessor,
                concurrency,
            )
            .await;
            let accepted = if predecessor.is_some() {
                // An in-place generation failure is not a tolerable missing
                // worker, even during repair of a previously broken plugin.
                Some(candidate?)
            } else {
                mode.accept(candidate, Family::Legacy, None, &mut extensions.issues)?
            };
            if let Some((legacy, report)) = accepted {
                extensions.legacy = Some(legacy);
                extensions.registrations.extend(report.registrations);
                extensions.issues.extend(report.issues);
            }
        }
        Ok(extensions)
    }

    /// Initial-load failures. A null plugin identifies the entire legacy worker.
    pub fn issues(&self) -> Vec<Value> {
        self.issues.clone()
    }

    pub fn registrations(&self) -> Vec<Value> {
        self.registrations.clone()
    }

    #[cfg(test)]
    pub(super) fn shares_worker(&self, other: &Self) -> bool {
        self.legacy
            .as_ref()
            .zip(other.legacy.as_ref())
            .is_some_and(|(a, b)| a.client.shares_process(&b.client))
    }

    pub(super) fn admitting(&self) -> bool {
        !self.retiring.load(Ordering::Acquire)
    }

    pub(super) fn retire_admission(&self) {
        self.retiring.store(true, Ordering::Release);
    }

    pub fn has_live_worker(&self) -> bool {
        self.legacy
            .as_ref()
            .is_some_and(|worker| !worker.client.is_closed())
    }

    pub async fn reload_phase(&self, phase: ReloadPhase) -> Result<()> {
        if let Some(worker) = &self.legacy {
            worker.client.reload_phase(phase).await?;
        }
        Ok(())
    }

    pub fn needs_restart(&self) -> bool {
        !self.stopping.load(Ordering::Acquire)
            && self
                .legacy
                .as_ref()
                .is_some_and(|worker| worker.client.is_closed())
    }

    /// Probe the worker event loop using its reserved IPC heartbeat.
    pub async fn check_health(&self) -> Result<()> {
        if self.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(worker) = &self.legacy {
            if let Some(timeout) = worker.deadlines.watchdog {
                worker
                    .client
                    .heartbeat(timeout)
                    .await
                    .context("legacy worker heartbeat")?;
            }
        }
        Ok(())
    }

    pub(super) fn python(&self) -> Option<&LegacyClient> {
        self.legacy.as_ref().map(|worker| &worker.client)
    }

    /// Stop admission and reap the optional Python worker.
    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = &self.legacy {
            worker
                .client
                .shutdown()
                .await
                .context("reap legacy plugin worker")?;
        }
        Ok(())
    }

    /// Feed the real SDK conversation waiters, including for an update that
    /// has no registered handler. Assign a fresh ID to each delivery, including
    /// consecutive deliveries containing identical event data.
    pub async fn observe_packet(&self, event: &Event, packet_id: u64) -> Result<()> {
        if !self.admitting() && !self.has_live_worker() {
            return Ok(());
        }
        self.observe_retired_packet(event, packet_id).await
    }

    pub(super) async fn observe_retired_packet(&self, event: &Event, packet_id: u64) -> Result<()> {
        ensure!(
            !self.stopping.load(Ordering::Acquire),
            "extension runtime is shutting down"
        );
        if let Some(worker) = &self.legacy {
            let outcome = worker.client.observe_packet(event, packet_id).await?;
            ensure!(
                outcome.actions.is_empty(),
                "legacy conversation observation returned deferred actions"
            );
        }
        Ok(())
    }

    /// Use the same packet ID for observation and all handlers for one incoming update.
    pub async fn invoke_packet(
        &self,
        reg: &Value,
        event: &Event,
        observed: bool,
        packet_id: u64,
    ) -> Result<CallbackResult> {
        ensure!(
            !self.stopping.load(Ordering::Acquire),
            "extension runtime is shutting down"
        );
        let owner = reg["plugin"].as_str().context("missing plugin identity")?;
        check_owner(owner)?;
        let handler = reg["handler"].as_str().context("missing plugin handler")?;
        // Both Python dialects receive the original update, including its text and topic.
        match reg["dialect"].as_str() {
            Some("pyro" | "modify") => {
                let worker = self.legacy.as_ref().context("legacy worker is inactive")?;
                let budget = if reg["command"].is_string() {
                    worker.deadlines.command
                } else {
                    worker.deadlines.callback
                };
                let result = worker
                    .client
                    .dispatch_packet_with_timeout(
                        owner,
                        handler,
                        event,
                        reg["matched_prefix"].as_str(),
                        reg["matched_command"].as_str(),
                        pagermaid_legacy_client::Packet {
                            id: packet_id,
                            observed,
                        },
                        budget,
                    )
                    .await?;
                let stop = result.stop || result.propagation == Some(Propagation::Stop);
                // A direct Pyro handler can explicitly keep its group open. The
                // router still applies a configured stop after an accepted callback.
                let handled = stop
                    || match result.propagation {
                        Some(Propagation::Skipped) => false,
                        Some(Propagation::Continue) => reg["stop"] == true,
                        _ => true,
                    };
                Ok(CallbackResult {
                    actions: result.actions,
                    handled,
                    stop,
                })
            }
            dialect => bail!("unknown plugin dialect {dialect:?}"),
        }
    }
}
