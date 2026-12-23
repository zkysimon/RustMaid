//! Adapt owner-authorized package operations to the management API's catalog records.

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

use super::{apt::available, Runtime};
use crate::{
    catalog_admin::{self, Changes},
    packages::{self, Family},
};

impl Runtime {
    pub(crate) async fn manage_plugin_setting(
        self: &std::sync::Arc<Self>,
        plugin: String,
        key: String,
        value: Option<String>,
        unset: bool,
    ) -> Result<Value> {
        let runtime = self.clone();
        // Keep package selection and the database operation under the same lock even
        // if the HTTP client disconnects after its change has started.
        tokio::spawn(async move {
            let _guard = runtime.reload_lock.lock().await;
            let root = runtime.root().to_owned();
            tokio::task::spawn_blocking(move || {
                crate::plugin_settings::execute(&root, &plugin, &key, value.as_deref(), unset)
            })
            .await?
        })
        .await?
    }

    pub(super) async fn catalog_read(&self, operation: &str, params: &Value) -> Result<Value> {
        let catalog = catalog_admin::open(self.root()).await?;
        let offers = match operation {
            "catalog.show" => {
                let selector = params["name"].as_str().context("missing plugin name")?;
                available::lookup(self.root(), &catalog, selector)
                    .await?
                    .into_iter()
                    .collect()
            }
            "catalog.search" => {
                let query = params["query"].as_str().context("missing search query")?;
                available::list(self.root(), &catalog, Some(query)).await?
            }
            _ => available::list(self.root(), &catalog, None).await?,
        };
        let local = self.plugin_index().await?;
        let installed: std::collections::BTreeMap<_, _> = local
            .iter()
            .filter_map(|p| Some((p["name"].as_str()?, p)))
            .collect();
        let mut rows = Vec::with_capacity(offers.len());
        for offer in offers {
            let name = offer.name().to_owned();
            let local = installed.get(name.as_str()).copied();
            let mut row = match offer {
                available::Offer::Python(p) => {
                    // A qualified catalog name can also mean that the installed origin is
                    // unavailable. Use the bare selection for the same description as install.
                    if operation != "catalog.show" && p.name != name {
                        let Some(selected) = catalog.lookup(&name).await? else {
                            continue;
                        };
                        json!(selected)
                    } else {
                        json!(p)
                    }
                }
                available::Offer::Local(p) => {
                    let mut row = local
                        .filter(|row| row["family"] == json!(p.family))
                        .cloned()
                        .unwrap_or_else(|| json!({"status":p.enabled}));
                    row["installed"] = true.into();
                    row["source_available"] = false.into();
                    row
                }
                distribution => {
                    let (family, prefix) = if matches!(distribution, available::Offer::Native(_)) {
                        ("native", "pm")
                    } else {
                        ("legacy", "legacy")
                    };
                    // An untracked local file can be adopted only by an explicit install
                    // whose bytes match the distribution. An update requires a receipt.
                    let local =
                        local.filter(|row| row["family"] == family && row["installed"] == true);
                    let version = distribution.version();
                    let installed_version = local.and_then(|row| row["version"].as_str());
                    let update = if matches!(distribution, available::Offer::Distribution(_)) {
                        installed_version.map(|installed| installed != version)
                    } else {
                        installed_version
                            .and_then(|v| semver::Version::parse(v).ok())
                            .zip(semver::Version::parse(&version).ok())
                            .map(|(installed, offered)| offered.cmp_precedence(&installed).is_gt())
                    };
                    json!({"qualified_name":format!("{prefix}:{name}"),"version":version,
                        "des":distribution.description(),"des_short":distribution.description(),
                        "remote_source":distribution.source(&catalog),
                        "installed":local.is_some(),"status":local.is_some_and(|row| row["status"] == true),
                        "update_available":update})
                }
            };
            row["name"] = json!(name);
            row["catalog_name"] = json!(name);
            rows.push(row);
        }
        if operation == "catalog.show" {
            Ok(rows.pop().unwrap_or(Value::Null))
        } else {
            Ok(Value::Array(rows))
        }
    }

    pub(super) fn catalog_package(&self, selector: &str) -> Result<packages::Package> {
        let directory = self.root().join("plugins");
        match selector.split_once(':') {
            Some(("pyro" | "modify", name)) => {
                let package = packages::find(&directory, &format!("legacy:{name}"))?;
                ensure!(package.path.is_file(), "expected an installed catalog file");
                Ok(package)
            }
            _ => packages::find(&directory, selector),
        }
    }

    pub(super) fn local_receipt_version(
        &self,
        package: &packages::Package,
        selector: &str,
    ) -> Result<Option<String>> {
        if package.family != Family::Legacy {
            return Ok(None);
        }
        let version = crate::local_apt::installed_version(self.root(), &package.name)?;
        if version.is_some() {
            ensure!(
                !matches!(selector.split_once(':'), Some(("pyro" | "modify", _)))
                    && !pagermaid_catalog::local_versions(self.root())?.contains_key(&package.name),
                "installed package belongs to a different or conflicting source"
            );
        }
        Ok(version)
    }

    // Called with the instance package lock held. A disconnected source can still be removed.
    pub(super) async fn remove_local_distribution(&self, name: &str) -> Result<()> {
        let change = crate::local_apt::stage_remove(self.root(), name)?
            .context("missing installed package receipt")?;
        let mut changes = Changes::default();
        changes.push_local_for(change, name.to_owned());
        self.activate_packages(changes, true).await
    }

    async fn remove_catalog_plugin(&self, selector: &str) -> Result<Value> {
        let package = self.catalog_package(selector)?;
        let qualified = if self.local_receipt_version(&package, selector)?.is_some() {
            self.remove_local_distribution(&package.name).await?;
            format!("legacy:{}", package.name)
        } else if package.family == Family::Native {
            let qualified = format!("pm:{}", package.name);
            self.remove_locked(&qualified).await?;
            qualified
        } else {
            let catalog = catalog_admin::open(self.root()).await?;
            let (qualified, _) = historical_record(&catalog, selector).await?;
            let change = catalog.remove_reversible(&qualified).await?;
            self.activate_packages(Changes::from(change), true).await?;
            qualified
        };
        Ok(
            json!({"name":package.name,"qualified_name":qualified,"changed":true,"removed":true,"plugin":null}),
        )
    }

    pub(super) async fn catalog_change(&self, operation: &str, selector: &str) -> Result<Value> {
        let runtime = self.identity.upgrade().context("plugin runtime closed")?;
        let operation = operation.to_owned();
        let selector = selector.to_owned();
        tokio::spawn(async move { runtime.catalog_change_owned(&operation, &selector).await })
            .await
            .context("catalog mutation task")?
    }

    async fn catalog_change_owned(&self, operation: &str, selector: &str) -> Result<Value> {
        let _guard = self.reload_lock.lock().await;
        if operation == "catalog.remove" {
            return self.remove_catalog_plugin(selector).await;
        }
        let catalog = catalog_admin::open(self.root()).await?;
        let mut changes = Changes::default();
        let changed = available::stage(
            self.root(),
            &catalog,
            selector,
            operation == "catalog.update",
            &mut changes,
        )
        .await?;
        let package = self.catalog_package(selector)?;
        let revision = match package.family {
            Family::Native => Some(("pm", pagermaid_wasm::Metadata::load(&package.path)?.version)),
            Family::Legacy => self
                .local_receipt_version(&package, selector)?
                .map(|v| ("legacy", v)),
        };
        let (qualified, plugin) = if let Some((prefix, version)) = revision {
            (
                format!("{prefix}:{}", package.name),
                json!({"name":package.name,"installed":true,"status":package.enabled,"version":version}),
            )
        } else {
            let (qualified, plugin) = historical_record(&catalog, selector).await?;
            (qualified, json!(plugin))
        };
        if operation == "catalog.update" {
            self.activate_package_update(changes).await?;
        } else {
            self.activate_packages(changes, false).await?;
        }
        Ok(
            json!({"name":package.name,"qualified_name":qualified,"changed":changed,"plugin":plugin}),
        )
    }
}

async fn historical_record(
    catalog: &pagermaid_catalog::Catalog,
    selector: &str,
) -> Result<(String, pagermaid_catalog::LocalPlugin)> {
    let checked = selector.strip_prefix("legacy:").unwrap_or(selector);
    let (plugin, _) = catalog.installed_file(checked).await?;
    let dialect = plugin
        .origin
        .as_ref()
        .map(|origin| origin.dialect)
        .or(plugin.dialect)
        .context("plugin has no catalog origin")?;
    Ok((format!("{}:{}", dialect.as_str(), plugin.name), plugin))
}
