//! Keep package undo tokens until the replacement handlers are active.
use super::Runtime;
use crate::{
    catalog_admin::{Changes, UpdatedPackages},
    packages,
};
use anyhow::{Context, Result};

#[derive(Clone, Copy)]
pub(super) enum Activation {
    Install,
    Strict,
    Repair,
    Update,
}

impl Runtime {
    /// Called after authorized package staging and before accepting its undo token.
    pub(super) async fn activate_changes(&self, changes: Changes, mode: Activation) -> Result<()> {
        self.apply_packages(changes, mode).await.map(|_| ())
    }

    pub(super) async fn install_batch(&self, changes: Changes) -> Result<Vec<String>> {
        self.apply_packages(changes, Activation::Install).await
    }

    async fn apply_packages(&self, mut changes: Changes, mode: Activation) -> Result<Vec<String>> {
        let mut handoff = None;
        let mut failed = Vec::new();
        let loaded = if changes.changed() && self.current.read().await.is_some() {
            let loading = if matches!(mode, Activation::Install) {
                super::Loading::Install {
                    changes: &mut changes,
                    failed: &mut failed,
                }
            } else {
                self.package_loading(mode, changes.updated_packages())
                    .await?
            };
            self.publish_candidate_locked(loading, &mut handoff).await
        } else {
            Ok(())
        };
        let result = changes.finish(loaded).await.map(|()| failed);

        // Only apt owns a disk rollback. Reimport the restored files once,
        // without running the previous generation's cleanup a second time.
        if handoff.is_some() {
            if let Err(error) = &result {
                if error.is::<crate::catalog_admin::ActivationRestored>() {
                    if let Err(recovery) = self
                        .publish_candidate_locked(super::Loading::HotReload, &mut handoff)
                        .await
                    {
                        self.keep_builtins_locked().await?;
                        return result
                            .context(format!("reloading restored plugins failed: {recovery:#}"));
                    }
                } else if !error.is::<crate::catalog_admin::ActivationCommitted>() {
                    self.keep_builtins_locked().await?;
                }
            }
        }
        result
    }

    async fn package_loading(
        &self,
        mode: Activation,
        targets: &UpdatedPackages,
    ) -> Result<super::Loading<'static>> {
        let previous = self.issues().await;
        if matches!(mode, Activation::Strict) || previous.is_empty() {
            return Ok(super::Loading::Strict);
        }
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
        Ok(super::Loading::Repair { previous, required })
    }
}
