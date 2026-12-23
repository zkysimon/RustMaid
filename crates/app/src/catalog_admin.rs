//! Owner authorization, serialization of mutations, and runtime reload belong to the
//! calling app. Read-only catalog commands never trigger reload. No feed is contacted
//! during app startup. Creating the manager here reads only the selected instance.

use std::{collections::BTreeSet, fmt, future::Future, path::Path};

use anyhow::{anyhow, bail, Context, Result};
use pagermaid_catalog::{Applied, Catalog};
use serde_json::{json, Value};

use crate::{local_apt::LocalChange, native_apt::NativeChange, packages::Family};

pub(crate) type UpdatedPackages = BTreeSet<(Family, String)>;

pub(crate) async fn open(root: &Path) -> Result<Catalog> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || Catalog::new(root)).await?
}

/// Hold undo tokens in publication order until the parent accepts the generation.
#[derive(Default)]
pub(crate) struct Changes {
    entries: Vec<Change>,
    updated: UpdatedPackages,
    untracked: bool,
}

/// The activation failed without leaving any of the tentative package files in place.
#[derive(Debug)]
pub(crate) struct ActivationRestored;

impl fmt::Display for ActivationRestored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("plugin reload failed; restored previous catalog files")
    }
}

enum Change {
    Legacy(Applied),
    Native(NativeChange),
    Local(LocalChange),
    State(crate::packages::StateChange),
    Removal(crate::packages::Removal),
}

impl Change {
    fn changed(&self) -> bool {
        match self {
            Self::Legacy(change) => change.changed(),
            Self::Native(change) => change.changed(),
            Self::Local(change) => change.changed(),
            Self::State(_) | Self::Removal(_) => true,
        }
    }

    fn accept(self) -> Result<()> {
        match self {
            Self::Legacy(change) => {
                change.accept();
            }
            Self::Native(change) => change.accept(),
            Self::Local(change) => change.accept(),
            Self::State(change) => change.commit(),
            Self::Removal(change) => change.commit()?,
        }
        Ok(())
    }

    async fn rollback(self) -> Result<()> {
        match self {
            Self::Legacy(change) => change.rollback().await,
            Self::Native(change) => change.rollback(),
            Self::Local(change) => change.rollback(),
            Self::State(change) => change.rollback(),
            Self::Removal(change) => change.rollback(),
        }
    }
}

impl From<Applied> for Changes {
    fn from(change: Applied) -> Self {
        let updated = if change.changed() {
            [(Family::Legacy, change.plugin.name.clone())]
                .into_iter()
                .collect()
        } else {
            UpdatedPackages::new()
        };
        Self {
            entries: vec![Change::Legacy(change)],
            updated,
            untracked: false,
        }
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        // A batch may select more than one dialect of the same filename.
        while let Some(applied) = self.entries.pop() {
            drop(applied);
        }
    }
}

impl Changes {
    pub fn push(&mut self, change: Applied) {
        if change.changed() {
            self.record_update(Family::Legacy, change.plugin.name.clone());
        }
        self.entries.push(Change::Legacy(change));
    }

    #[cfg(test)]
    pub fn push_native(&mut self, change: NativeChange) {
        self.untracked |= change.changed();
        self.entries.push(Change::Native(change));
    }

    #[cfg(test)]
    pub fn push_local(&mut self, change: LocalChange) {
        self.untracked |= change.changed();
        self.entries.push(Change::Local(change));
    }

    pub fn push_native_for(&mut self, change: NativeChange, name: String) {
        if change.changed() {
            self.record_update(Family::Native, name);
        }
        self.entries.push(Change::Native(change));
    }

    pub fn push_local_for(&mut self, change: LocalChange, name: String) {
        if change.changed() {
            self.record_update(Family::Legacy, name);
        }
        self.entries.push(Change::Local(change));
    }

    pub fn single_tracked_target(&self) -> bool {
        !self.untracked && self.updated.len() == 1
    }

    pub fn push_state(
        &mut self,
        change: crate::packages::StateChange,
        family: Family,
        name: String,
    ) {
        self.record_update(family, name);
        self.entries.push(Change::State(change));
    }

    pub fn push_removal(&mut self, change: crate::packages::Removal, family: Family, name: String) {
        self.record_update(family, name);
        self.entries.push(Change::Removal(change));
    }

    pub fn record_update(&mut self, family: Family, name: String) {
        self.updated.insert((family, name));
    }

    pub fn updated_packages(&self) -> &UpdatedPackages {
        &self.updated
    }

    pub async fn activate<F, Fut>(mut self, reload: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        if self.entries.iter().any(Change::changed) {
            if let Err(error) = reload().await {
                let mut failures = Vec::new();
                while let Some(change) = self.entries.pop() {
                    if let Err(rollback) = change.rollback().await {
                        failures.push(format!("{rollback:#}"));
                    }
                }
                if !failures.is_empty() {
                    return Err(anyhow!(
                        "plugin reload failed ({error:#}); restoring plugin files also failed ({})",
                        failures.join(", ")
                    ));
                }
                return Err(error).context(ActivationRestored);
            }
        }
        // Publication has committed; accept every undo token even if cleaning
        // a staged removal directory fails. Never roll back half of a live batch.
        let mut cleanup_errors = Vec::new();
        for change in self.entries.drain(..) {
            if let Err(error) = change.accept() {
                cleanup_errors.push(format!("{error:#}"));
            }
        }
        if cleanup_errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "plugin change activated, but cleanup failed: {}",
                cleanup_errors.join(", ")
            ))
        }
    }
}

/// Direct catalog operation for callers managing files without a live runtime.
pub async fn request(root: &Path, operation: &str, params: Value) -> Result<Value> {
    request_checked(root, operation, params, || async { Ok(()) }).await
}

/// Hold the app mutation lock through this call. For a changed install/update/remove the
/// callback runs after the files are committed. If it rejects them, the old file and
/// manifest records are restored before the error is returned. A runtime that changed
/// its in-memory generation before failing must also reload the restored generation.
pub async fn request_checked<F, Fut>(
    root: &Path,
    operation: &str,
    params: Value,
    reload: F,
) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let argument = match operation {
        "catalog.list" => "",
        "catalog.search" => params["query"]
            .as_str()
            .context("catalog.search requires a query")?,
        "catalog.install" | "catalog.update" | "catalog.remove" | "catalog.remove_local" => params
            ["name"]
            .as_str()
            .context("catalog mutation requires a name")?,
        _ => bail!("unsupported catalog operation"),
    };
    if operation == "catalog.install" {
        pagermaid_catalog::check_install_selector(argument)?;
    }
    let catalog = open(root).await?;
    let applied = match operation {
        "catalog.list" => return Ok(serde_json::to_value(catalog.list().await?)?),
        "catalog.search" => return Ok(serde_json::to_value(catalog.search(argument).await?)?),
        "catalog.remove_local" => catalog.remove_local_reversible(argument).await?,
        "catalog.install" => catalog.install_reversible(argument).await?,
        "catalog.update" => catalog.update_reversible(argument).await?,
        _ => catalog.remove_reversible(argument).await?,
    };
    let changed = applied.changed();
    let qualified_name = applied.qualified_name.clone();
    let plugin = applied.plugin.clone();
    Changes::from(applied).activate(reload).await?;
    if matches!(operation, "catalog.remove" | "catalog.remove_local") {
        return Ok(
            json!({ "changed": changed, "name": plugin.name, "qualified_name": qualified_name, "removed": true, "plugin": null }),
        );
    }
    Ok(json!({
        "changed": changed,
        "name": plugin.name,
        "qualified_name": qualified_name,
        "plugin": plugin,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    async fn cancel_during_reload(root: &Path, operation: &'static str, params: Value) {
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let check_root = root.to_owned();
        let waiting = entered.clone();
        let pending = tokio::spawn(async move {
            request_checked(&check_root, operation, params, || async {
                waiting.notify_one();
                std::future::pending().await
            })
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn raw_commands_use_instance_mirrors_and_rollback_failed_or_cancelled_activation() {
        let instance = tempfile::tempdir().unwrap();
        let root = instance.path();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        fs::create_dir(root.join("data")).unwrap();
        fs::write(root.join("data/config.yml"), format!(
            "git_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\nplugin_dialects: {{dupe: pyro}}\n"
        )).unwrap();
        let fixture = tokio::spawn(async move {
            while let Ok((socket, _)) = server.accept().await {
                let mut request = BufReader::new(socket);
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    line.clear();
                    if request.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body: &[u8] = match path.as_str() {
                    "/pyro/list.json" | "/modify/list.json" => br#"{"list":[{"name":"dupe","version":"1","section":"chat","maintainer":"fixture","size":"tiny","supported":true}]}"#,
                    "/pyro/dupe/main.py" => b"# inert fixture bytes",
                    _ => panic!("unexpected request {path}"),
                };
                let mut connection = request.into_inner();
                connection
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                connection.write_all(body).await.unwrap();
            }
        });

        let list = request(root, "catalog.list", json!({})).await.unwrap();
        assert_eq!(list[0]["name"], "modify:dupe");
        assert_eq!(list[1]["qualified_name"], "pyro:dupe");
        let found = request(root, "catalog.search", json!({"query":"^pyro:"}))
            .await
            .unwrap();
        assert_eq!(found.as_array().unwrap().len(), 1);
        for selector in ["modify:dupe", "pyro:dupe"] {
            assert!(request(root, "catalog.install", json!({"name":selector}))
                .await
                .is_err());
        }
        let params = json!({"name":"dupe"});
        let rejected = request_checked(root, "catalog.install", params.clone(), || async {
            assert_eq!(
                fs::read(root.join("plugins/dupe.py"))?,
                b"# inert fixture bytes"
            );
            bail!("test reload rejection")
        })
        .await;
        assert!(rejected.is_err());
        assert_eq!(fs::read_dir(root.join("plugins")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("data")).unwrap().count(), 1);

        cancel_during_reload(root, "catalog.install", params.clone()).await;
        assert_eq!(fs::read_dir(root.join("plugins")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("data")).unwrap().count(), 1);

        let installed = request(root, "catalog.install", params.clone())
            .await
            .unwrap();
        assert_eq!(installed["qualified_name"], "pyro:dupe");
        assert_eq!(installed["plugin"]["dialect"], "pyro");
        assert_eq!(installed["changed"], true);
        let current = request_checked(root, "catalog.update", params.clone(), || async {
            bail!("current version should skip reload")
        })
        .await
        .unwrap();
        assert_eq!(current["changed"], false);
        let removal = json!({"name":"pyro:dupe"});
        let active = root.join("plugins/dupe.py");
        let disabled = root.join("plugins/dupe.py.disabled");
        fs::rename(&active, &disabled).unwrap();
        let versions = root.join("plugins/version.json");
        let metadata = fs::read(&versions).unwrap();
        let rejected = request_checked(root, "catalog.remove", removal.clone(), || async {
            assert!(!disabled.exists() && !active.exists());
            bail!("test uninstall reload rejection")
        })
        .await;
        assert!(rejected.is_err());
        assert_eq!(fs::read(&disabled).unwrap(), b"# inert fixture bytes");
        assert_eq!(fs::read(&versions).unwrap(), metadata);
        cancel_during_reload(root, "catalog.remove", removal.clone()).await;
        assert_eq!(fs::read(&disabled).unwrap(), b"# inert fixture bytes");
        assert!(!active.exists());
        assert_eq!(fs::read(&versions).unwrap(), metadata);
        let removed = request(root, "catalog.remove", removal).await.unwrap();
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["qualified_name"], "pyro:dupe");
        assert!(removed["plugin"].is_null());
        assert!(!disabled.exists() && !active.exists());
        fixture.abort();
    }
}
