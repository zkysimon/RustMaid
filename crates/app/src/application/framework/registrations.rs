//! Publish an additive load_all() report from the worker that owns the callbacks.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use pagermaid_legacy_client::RegistrationSnapshot;
use serde_json::Value;

use super::{Generation, Runtime, WorkerEndpoint};
use crate::{
    builtins,
    extensions::{LegacyReport, LoadMode},
    packages::{self, Family},
    routing::Routes,
};

impl WorkerEndpoint {
    fn check_current(&self, generation: &Generation) -> Result<()> {
        ensure!(
            Arc::ptr_eq(&self.worker_updates, &generation.worker_updates)
                && generation.extensions.has_live_worker(),
            "registration report is not from the current legacy worker"
        );
        Ok(())
    }

    pub(super) async fn publish_registrations(
        &self,
        runtime: &Runtime,
        extra: Value,
    ) -> Result<Value> {
        let _update = self.worker_updates.lock().await;
        let previous = runtime.generation().await?;
        self.check_current(&previous)?;
        let directory = runtime.root().join("plugins");
        let next = tokio::task::spawn_blocking(move || {
            ensure!(extra.is_object(), "expected a legacy registration report");
            previous.with_registrations(&directory, serde_json::from_value(extra)?)
        })
        .await??;

        // A generation reload may have won while discovery and route compilation ran.
        let mut slot = runtime.current.write().await;
        self.check_current(slot.as_ref().context("no current legacy worker")?)?;
        ensure!(!*runtime.closing.borrow(), "plugin runtime is closing");
        *slot = Some(next);
        Ok(Value::Null)
    }
}

impl Generation {
    fn with_registrations(
        self: Arc<Self>,
        directory: &Path,
        snapshot: RegistrationSnapshot,
    ) -> Result<Arc<Self>> {
        let mut callbacks = HashMap::new();
        for row in &snapshot.registrations {
            let (dialect, handlers) = callbacks
                .entry(&row.plugin)
                .or_insert_with(|| (row.dialect, HashSet::new()));
            ensure!(
                *dialect == row.dialect,
                "conflicting dialects for {:?}",
                row.plugin
            );
            ensure!(
                handlers.insert(&row.handler),
                "duplicate legacy handler {:?}/{:?}",
                row.plugin,
                row.handler
            );
        }

        let installed = installed_entrypoints(directory)?;
        let old = self.registrations.iter().filter(|r| r["dialect"] != "pm");
        // Existing modules and failures stay in the interpreter until a full reload,
        // even if an administrator has already renamed the underlying file.
        let mut known = installed.clone();
        known.extend(
            old.clone()
                .filter_map(|r| r["plugin"].as_str().map(str::to_owned)),
        );
        let reported: HashSet<_> = snapshot
            .issues
            .iter()
            .map(|i| (i.plugin.as_str(), i.error.as_str()))
            .collect();
        for previous in self.issues.iter().filter(|i| i["family"] == "legacy") {
            let plugin = previous["plugin"]
                .as_str()
                .context("inactive legacy worker")?;
            let error = previous["error"]
                .as_str()
                .context("invalid published issue")?;
            ensure!(
                reported.contains(&(plugin, error)),
                "registration report omitted a published issue for {plugin:?}"
            );
            known.insert(plugin.to_owned());
        }
        let report = LegacyReport::validate(
            known,
            snapshot.registrations,
            snapshot.issues,
            LoadMode::Initial,
        )?;
        let mut additions = report.registrations.into_iter();
        for previous in old {
            ensure!(
                additions.next().as_ref() == Some(previous),
                "registration report removed or modified a published legacy handler"
            );
        }
        let mut issues: Vec<_> = self
            .issues
            .iter()
            .filter(|i| i["family"] != "legacy")
            .cloned()
            .collect();
        issues.extend(report.issues);
        if additions.len() == 0 && issues == self.issues {
            return Ok(self);
        }

        let mut registrations = self.registrations.clone();
        for row in additions {
            let owner = row["plugin"].as_str().context("missing legacy owner")?;
            ensure!(
                installed.contains(owner),
                "unknown or disabled legacy plugin {owner:?}"
            );
            registrations.push(row);
        }
        self.extensions.invalidate_global_proof();
        Ok(Arc::new(Self {
            worker_updates: self.worker_updates.clone(),
            active_packets: self.active_packets.clone(),
            extensions: self.extensions.clone(),
            commands: builtins::commands(&registrations)?,
            routes: Routes::new(registrations.clone())?,
            registrations,
            issues,
        }))
    }
}

fn installed_entrypoints(directory: &Path) -> Result<BTreeSet<String>> {
    let mut counts = HashMap::new();
    for p in packages::discover(directory)? {
        if p.enabled
            && p.family == Family::Legacy
            && !p.name.contains(['.', '/', '\\', ':'])
            && !p.name.chars().any(char::is_control)
        {
            *counts.entry(p.name).or_insert(0) += 1;
        }
    }
    // A package and a .py file with the same ID cannot identify a single callback owner.
    Ok(counts
        .into_iter()
        .filter_map(|(name, count)| (count == 1).then_some(name))
        .collect())
}

#[cfg(test)]
mod tests;
