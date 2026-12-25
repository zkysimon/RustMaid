//! Single publication path for package activation and explicitly targeted reload.
//! The caller owns the instance mutation lock and (for a package operation) the
//! original file/catalog undo token until a valid worker receipt is published.
use super::Runtime;
use crate::{
    catalog_admin::{Changes, UpdatedPackages},
    packages,
};
use anyhow::{ensure, Context, Result};

#[derive(Clone, Copy)]
pub(super) enum Activation {
    Strict,
    Repair,
    Update,
}

impl Runtime {
    /// Called after authorized package staging and before accepting its undo token.
    pub(super) async fn activate_changes(&self, changes: Changes, mode: Activation) -> Result<()> {
        let mut handoff = None;
        let targets = changes.updated_packages().clone();
        let mut pre_started = false;
        let result = changes
            .activate(|| async {
                if self.current.read().await.is_none() {
                    return Ok(());
                }
                self.activation_fallback_locked(mode, &targets, &mut pre_started, &mut handoff)
                    .await
            })
            .await;
        // A failed package candidate can leave old pre-hooks (e.g. a
        // newspaper queue cancellation) in effect. After successful disk
        // rollback, build the previous versions again in the same interpreter;
        // do not repeat those pre-hooks or pretend that merely restoring
        // files resumed their background jobs.
        if result
            .as_ref()
            .is_err_and(|error| error.is::<crate::catalog_admin::ActivationCommitted>())
        {
            return result;
        }
        if pre_started && result.is_err() {
            if !result
                .as_ref()
                .is_err_and(|err| err.is::<crate::catalog_admin::ActivationRestored>())
            {
                // The disk transaction itself could not restore its inputs.
                // Old pre-hooks may already have run; do not announce a
                // functional worker or load potentially inconsistent files.
                if handoff.is_none() {
                    handoff = Some(self.handoff.write().await);
                }
                self.publish_reload_fault().await?;
                return result.context(super::RestartRequired);
            }
            let previous = self.issues().await;
            let recovery_mode = if previous.is_empty() {
                super::Loading::Strict
            } else {
                super::Loading::Repair {
                    previous,
                    required: UpdatedPackages::new(),
                }
            };
            let mut recovery_pre = false;
            if let Err(error) = self
                .publish_candidate_locked(
                    recovery_mode,
                    true,
                    pre_started,
                    &mut recovery_pre,
                    &mut handoff,
                )
                .await
            {
                self.record(format!(
                    "Recovering previous plugins after rejected change: {error:#}"
                ));
                // A previously healthy plugin can become unimportable because
                // an unrelated external input changed. If its original module
                // graph is still admitted, restore the paused managed jobs
                // rather than discarding that live generation as well.
                let old = self.current.read().await.clone();
                if !error.is::<super::RestartRequired>() {
                    if let Some(old) = old.filter(|g| g.extensions.admitting()) {
                        if old
                            .extensions
                            .reload_phase(pagermaid_legacy_client::ReloadPhase::ReloadResume)
                            .await
                            .is_ok()
                        {
                            return result;
                        }
                    }
                }
                if handoff.is_none() {
                    handoff = Some(self.handoff.write().await);
                }
                self.publish_reload_fault().await?;
                return result.context(super::RestartRequired).context(format!(
                    "previous plugin runtime recovery also failed: {error:#}"
                ));
            }
        }
        result
    }

    pub(super) async fn activation_fallback_locked<'a>(
        &'a self,
        mode: Activation,
        targets: &UpdatedPackages,
        pre_started: &mut bool,
        handoff: &mut Option<tokio::sync::RwLockWriteGuard<'a, ()>>,
    ) -> Result<()> {
        if self.current.read().await.is_none() {
            return Ok(());
        }
        let previous = self.issues().await;
        let required = if matches!(mode, Activation::Update) {
            let directory = self.root().join("plugins");
            let targets = targets.clone();
            tokio::task::spawn_blocking(move || -> Result<UpdatedPackages> {
                Ok(packages::discover(&directory)?
                    .into_iter()
                    .filter(|p| p.enabled)
                    .map(|p| (p.family, p.name))
                    .filter(|key| targets.contains(key))
                    .collect())
            })
            .await??
        } else {
            UpdatedPackages::new()
        };
        let loading = if matches!(mode, Activation::Strict) || previous.is_empty() {
            super::Loading::Strict
        } else {
            super::Loading::Repair { previous, required }
        };
        self.publish_candidate_locked(loading, true, false, pre_started, handoff)
            .await
    }

    /// Named reload validates the requested enabled package, then invokes the
    /// same full in-process reload as package mutations and plain reload.
    pub(super) async fn reload_named_locked(&self, selector: &str) -> Result<()> {
        let package = self.catalog_package(selector)?;
        ensure!(package.enabled, "plugin is disabled");
        self.publish_locked(super::Loading::HotReload).await
    }
}
