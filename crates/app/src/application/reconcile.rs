//! Single publication path for package activation and explicitly targeted reload.
//! The caller owns the instance mutation lock and (for a package operation) the
//! original file/catalog undo token until a valid worker receipt is published.
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use super::{Generation, Runtime};
use crate::{
    builtins,
    catalog_admin::{Changes, UpdatedPackages},
    contract::is_builtin,
    extensions::{LegacyReport, LoadMode},
    packages::{self, Family},
    routing::Routes,
};

#[derive(Clone, Copy)]
pub(super) enum Activation {
    Strict,
    Repair,
    Update,
}

fn target(row: &Value, name: &str) -> bool {
    row["plugin"] == name && matches!(row["dialect"].as_str(), Some("pyro" | "modify"))
}

impl Runtime {
    /// Called after authorized package staging and before accepting its undo token.
    pub(super) async fn activate_changes(&self, changes: Changes, mode: Activation) -> Result<()> {
        let tracked = changes.single_tracked_target();
        let targets = changes.updated_packages().clone();
        let mut uncertain = false;
        let result = changes
            .activate(|| async {
                if self.current.read().await.is_none() {
                    return Ok(());
                }
                if let Some((Family::Legacy, name)) =
                    tracked.then(|| targets.iter().next()).flatten()
                {
                    if self.reconcile_locked(name, &mut uncertain).await? {
                        return Ok(());
                    }
                }
                self.activation_fallback_locked(mode, &targets).await
            })
            .await;
        // The commit receipt is ambiguous; the client closes its worker.
        // Restore catalog/disk first, then replace the unusable worker. Even a
        // successful recovery cannot turn the interrupted mutation into success.
        if uncertain {
            if let Err(error) = self.reload_after_change(true).await {
                self.record(format!(
                    "Recovering after uncertain plugin change: {error:#}"
                ));
            }
        }
        result
    }

    pub(super) async fn activation_fallback_locked(
        &self,
        mode: Activation,
        targets: &UpdatedPackages,
    ) -> Result<()> {
        match mode {
            Activation::Strict => self.reload_after_change(false).await,
            Activation::Repair => self.reload_after_change(true).await,
            Activation::Update => {
                let directory = self.root().join("plugins");
                let targets = targets.clone();
                let required = tokio::task::spawn_blocking(move || -> Result<UpdatedPackages> {
                    Ok(packages::discover(&directory)?
                        .into_iter()
                        .filter(|p| p.enabled)
                        .map(|p| (p.family, p.name))
                        .filter(|key| targets.contains(key))
                        .collect())
                })
                .await??;
                self.reload_with_known_failures(required).await
            }
        }
    }

    /// False means a definite, unchanged-worker decline and requests a full
    /// fallback. Only a single owner with an unambiguous legacy file qualifies.
    pub(super) async fn reconcile_locked(&self, name: &str, uncertain: &mut bool) -> Result<bool> {
        if packages::valid_name(name).is_err()
            || is_builtin(name)
            || name.contains(['.', '/', '\\', ':'])
            || name.chars().any(char::is_control)
        {
            return Ok(false);
        }
        let previous = match self.current.read().await.clone() {
            Some(g) if g.extensions.has_live_worker() && g.issues.is_empty() => g,
            _ => return Ok(false),
        };
        let _updates = previous.worker_updates.lock().await;
        if *self.closing.borrow()
            || !self
                .current
                .read()
                .await
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(g, &previous))
        {
            return Ok(false);
        }
        let directory = self.root().join("plugins");
        let installed = packages::discover(&directory)?;
        let selected = installed
            .iter()
            .filter(|p| p.name == name)
            .collect::<Vec<_>>();
        if selected.len() > 1
            || selected
                .iter()
                .any(|p| p.family != Family::Legacy || !p.path.is_file())
        {
            return Ok(false);
        }
        let enabled = selected.first().is_some_and(|p| p.enabled);
        let Ok(mut gate) = previous
            .extensions
            .legacy_owner_gate(name)?
            .try_write_owned()
        else {
            return Ok(false);
        };
        let old_target: BTreeSet<String> = previous
            .registrations
            .iter()
            .filter(|r| target(r, name))
            .filter_map(|r| r["handler"].as_str().map(str::to_owned))
            .collect();
        if !enabled && old_target.is_empty() {
            return Ok(false);
        }
        let registrations = if enabled {
            let Some(snapshot) = previous.extensions.plan_reconcile(name).await? else {
                return Ok(false);
            };
            let known = installed
                .iter()
                .filter(|p| p.enabled && p.family == Family::Legacy)
                .map(|p| p.name.clone())
                .collect();
            let report = LegacyReport::validate(
                known,
                snapshot.registrations,
                snapshot.issues,
                LoadMode::Strict,
            )?;
            // Existing unrelated bindings are immutable, in their original order.
            let unrelated = |r: &&Value| !target(r, name);
            let old = previous
                .registrations
                .iter()
                .filter(|r| r["dialect"] != "pm")
                .filter(unrelated);
            ensure!(
                old.eq(report.registrations.iter().filter(unrelated)),
                "targeted reload changed unrelated legacy registrations"
            );
            let mut ids: HashSet<(&str, &str)> = HashSet::new();
            let mut new_target_count = 0;
            for row in &report.registrations {
                let owner = row["plugin"].as_str().context("missing plugin owner")?;
                let handler = row["handler"].as_str().context("missing plugin handler")?;
                ensure!(ids.insert((owner, handler)), "duplicate worker handler");
                if owner == name {
                    new_target_count += 1;
                    ensure!(
                        !gate.contains(handler) && !old_target.contains(handler),
                        "reused retired handler identity"
                    );
                }
            }
            ensure!(
                new_target_count != 0,
                "targeted reload reported no replacement handler"
            );
            let mut next: Vec<_> = previous
                .registrations
                .iter()
                .filter(|r| r["dialect"] == "pm")
                .cloned()
                .collect();
            next.extend(report.registrations);
            next
        } else {
            if !previous.extensions.plan_unload(name).await? {
                return Ok(false);
            }
            previous
                .registrations
                .iter()
                .filter(|r| !target(r, name))
                .cloned()
                .collect()
        };
        let replacement = Arc::new(Generation {
            worker_updates: previous.worker_updates.clone(),
            active_packets: previous.active_packets.clone(),
            extensions: previous.extensions.clone(),
            commands: builtins::commands(&registrations)?,
            routes: Routes::new(registrations.clone())?,
            registrations,
            issues: previous.issues.clone(),
        });
        let receipt = if enabled {
            previous.extensions.commit_reconcile(name).await
        } else {
            previous.extensions.commit_unload(name).await
        };
        match receipt {
            Ok(true) => {
                gate.extend(old_target);
                previous.extensions.invalidate_global_proof();
                *self.current.write().await = Some(replacement);
                self.health.reloaded();
                self.timer_changed.notify_one();
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(error) => {
                *uncertain = true;
                Err(error)
            }
        }
    }

    /// Explicit reload never changes the disk. Unknown or disabled names cannot
    /// accidentally trigger a global restart. Complex supported plugins use the
    /// same strict full-generation fallback as package activation.
    pub(super) async fn reload_named_locked(&self, selector: &str) -> Result<bool> {
        let package = self.catalog_package(selector)?;
        ensure!(package.enabled, "plugin is disabled");
        let mut uncertain = false;
        let result = if package.family == Family::Legacy && package.path.is_file() {
            self.reconcile_locked(&package.name, &mut uncertain).await
        } else {
            Ok(false)
        };
        if uncertain {
            if let Err(error) = self.reload_after_change(true).await {
                self.record(format!("Recovering after uncertain reload: {error:#}"));
            }
        }
        if result? {
            return Ok(true);
        }
        self.publish_locked(super::Loading::HotReload).await?;
        Ok(false)
    }
}
