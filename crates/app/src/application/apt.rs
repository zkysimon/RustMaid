//! The owner's apt commands share the account's package lock and activation
//! transaction. The worker supplies command arguments only, never a path to send,
//! a destination, a catalog index, or code to run.
#[cfg(test)]
mod tests;

use anyhow::{anyhow, bail, ensure, Context, Result};
use pagermaid_catalog::{Applied, Catalog, CatalogSource, Dialect, LocalPlugin, RemotePlugin};
use pagermaid_model::Event;
use pagermaid_services::i18n::Catalog as Language;
use serde_json::{json, Value};

use super::Runtime;
use crate::{
    catalog_admin::Changes,
    contract::MANAGEMENT,
    packages::{self, Family},
};

const CHILDREN: &[&str] = &[
    "install", "remove", "status", "enable", "disable", "upload", "update", "search", "show",
    "list", "export", "move",
];

pub(super) fn registrations() -> Vec<Value> {
    let row = |name: &str, handler: &str| {
        json!({
            "plugin": MANAGEMENT, "handler":handler, "dialect":"pm", "command":name,
            "kind":"messages", "sudo":false, "builtin":true, "need_admin":true,
        })
    };
    let mut rows: Vec<_> = CHILDREN
        .iter()
        .map(|child| {
            let mut reg = row(child, &format!("apt.{child}"));
            reg["parent"] = "apt".into();
            reg
        })
        .collect();
    // All owner management registrations run at priority zero. Put children
    // before the fallback so a valid subcommand produces a single response.
    rows.extend([row("apt", "apt"), row("apt_source", "apt_source")]);
    rows
}

pub(super) fn handles(handler: &str) -> bool {
    matches!(handler, "apt" | "apt_source")
        || handler
            .strip_prefix("apt.")
            .is_some_and(|child| CHILDREN.contains(&child))
}

pub(super) fn arguments<'a>(handler: &str, text: &'a str) -> Vec<&'a str> {
    if handler == "apt.move" && !text.trim().is_empty() {
        vec![text.trim()]
    } else {
        text.split_whitespace().collect()
    }
}

pub(super) fn sensitive(handler: &str, args: &[&str]) -> bool {
    match handler {
        "apt.install" => true,
        "apt.update" => args.len() <= 1,
        "apt.enable" | "apt.disable" | "apt.remove" | "apt.upload" | "apt.move" => args.len() == 1,
        "apt_source" => matches!(args, ["add" | "del", _] | ["add", _, "pyro" | "modify"]),
        _ => false,
    }
}

/// A synchronous file helper may have already staged the owner's choice when
/// the native chat handler arrives. Keep its undo token until activation.
#[derive(Default)]
pub(super) struct PacketState {
    result: tokio::sync::OnceCell<std::result::Result<(), String>>,
    started: std::sync::atomic::AtomicBool,
    selection: std::sync::OnceLock<(String, Vec<String>)>,
    file: std::sync::Mutex<Option<Staged>>,
}

enum Staged {
    Moved(String),
    Removed(Applied),
}

impl PacketState {
    fn check(&self, handler: &str, args: &[&str]) -> Result<()> {
        let (old, parts) = self.selection.get_or_init(|| {
            (
                handler.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            )
        });
        ensure!(
            old == handler && parts.iter().map(String::as_str).eq(args.iter().copied()),
            "another package action already claimed this update"
        );
        Ok(())
    }
}

impl Drop for PacketState {
    fn drop(&mut self) {
        if let Some(Staged::Removed(change)) = self
            .file
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            // A standalone historical remove_plugin stages files without a reload.
            change.accept();
        }
    }
}

fn owner(event: &Event) -> Result<()> {
    let raw = event.raw.as_ref().unwrap_or(&Value::Null);
    ensure!(
        pagermaid_services::accepts_builtin_event(event)
            && event.outgoing
            && event.id > 0
            && event.chat_id != 0
            && raw["post"] != true
            && event.sender_id >= 0
            && raw["self_id"]
                .as_i64()
                .is_none_or(|id| event.sender_id == 0 || id == event.sender_id),
        "only the account owner can manage plugins"
    );
    Ok(())
}

impl Runtime {
    async fn activate_packages(&self, changes: Changes, allow_repair: bool) -> Result<()> {
        changes
            .activate(|| async {
                if self.current.read().await.is_none() {
                    return Ok(());
                }
                if allow_repair {
                    self.reload_available_locked().await
                } else {
                    self.load_locked().await
                }
            })
            .await
    }
    /// No reload hooks or Telegram actions on this endpoint: the legacy caller
    /// waits synchronously. Refuse a busy generation instead of blocking its hooks.
    pub(super) async fn stage_plugin_file(
        &self,
        packet_id: u64,
        event: &Event,
        handler: &str,
        selection: &str,
    ) -> Result<()> {
        owner(event)?;
        let lock = self
            .reload_lock
            .try_lock()
            .context("plugin manager is busy")?;
        let state = self.deliveries.package(packet_id)?;
        state.check(handler, &[selection])?;
        if let Some(result) = state.result.get() {
            return result.clone().map_err(|error| anyhow!(error));
        }
        if state
            .file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let catalog = crate::catalog_admin::open(self.root()).await?;
        let staged = match handler {
            "apt.move" => Staged::Moved(
                catalog
                    .move_attachment(
                        std::path::Path::new(selection),
                        catalog.sources()[0].dialect,
                    )
                    .await?,
            ),
            "apt.remove" => {
                let (lookup, legacy) = local_selector(selection);
                let bare = legacy.split_once(':').map_or(legacy.as_str(), |(_, n)| n);
                let dir = self.root().join("plugins");
                if packages::discover(&dir)?.iter().any(|p| p.name == bare) {
                    let p = packages::find(&dir, &lookup)?;
                    ensure!(
                        p.family == Family::Legacy && p.path.is_file(),
                        "select a historical plugin file"
                    );
                }
                let Some(change) = catalog.stage_removal(&legacy).await? else {
                    return Ok(());
                };
                Staged::Removed(change)
            }
            _ => bail!("unknown plugin file helper"),
        };
        *state.file.lock().unwrap_or_else(|e| e.into_inner()) = Some(staged);
        drop(lock);
        Ok(())
    }

    /// Both a routed owner command and a legacy callback may observe the same
    /// packet. Await one execution and one delivery, including its failure.
    pub(super) async fn run_apt(
        &self,
        packet_id: u64,
        event: &Event,
        handler: &str,
        args: &[&str],
        has_child: bool,
        prefix: &str,
        spelling: &str,
    ) -> Result<()> {
        owner(event)?;
        let sensitive = sensitive(handler, args);
        let state = sensitive
            .then(|| self.deliveries.package(packet_id))
            .transpose()?;
        if let Some(state) = &state {
            state.check(handler, args)?;
        }
        let execute = || async {
            let lock = if sensitive {
                Some(self.reload_lock.lock().await)
            } else {
                None
            };
            let services = self.builtins.services().clone();
            let root = self.root().to_owned();
            let (catalog, language) = tokio::task::spawn_blocking(move || -> Result<_> {
                Ok((Catalog::new(root)?, services.language()?))
            })
            .await??;
            let apt = Apt {
                runtime: self,
                catalog,
                lang: language,
                event,
                prefix,
                spelling,
            };
            if let ("apt.upload", [selector]) = (handler, args) {
                let file = apt.catalog.installed_file(selector).await;
                drop(lock);
                match file {
                    Ok((plugin, bytes)) => apt.upload(&plugin.name, &bytes).await?,
                    Err(error) => {
                        self.record(format!("apt upload: {selector}: {error:#}"));
                        self.transport
                            .invoke(event.response(apt.not_installed()))
                            .await?;
                    }
                }
                return Ok(());
            }
            let staged = state
                .as_ref()
                .and_then(|s| s.file.lock().unwrap_or_else(|e| e.into_inner()).take());
            let reply = match staged {
                Some(Staged::Removed(change)) => {
                    let name = change.plugin.name.clone();
                    self.activate_packages(Changes::from(change), true).await?;
                    Some(format!(
                        "{} {name}",
                        apt.text("apt_remove_success", "Removed")
                    ))
                }
                Some(Staged::Moved(name)) => {
                    Some(format!("{} {name}", apt.text("apt_installed", "Installed")))
                }
                None => apt.command(handler, args, has_child).await?,
            };
            drop(lock);
            if let Some(text) = reply {
                self.transport.invoke(event.response(text)).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        if let Some(packet) = &state {
            let result = packet
                .result
                .get_or_init(|| async {
                    // A cancelled caller may already have sent a document or committed
                    // a reload. Do not repeat a side effect for this delivery.
                    if packet
                        .started
                        .swap(true, std::sync::atomic::Ordering::AcqRel)
                    {
                        return Err("the previous package command was interrupted".into());
                    }
                    execute().await.map_err(|e| format!("{e:#}"))
                })
                .await;
            result.clone().map_err(|msg| anyhow!(msg))
        } else {
            execute().await
        }
    }
}

struct Apt<'a> {
    runtime: &'a Runtime,
    catalog: Catalog,
    lang: Language,
    event: &'a Event,
    prefix: &'a str,
    spelling: &'a str,
}

impl Apt<'_> {
    fn text<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.lang.text(key, default)
    }
    fn argument_error(&self) -> String {
        self.text("arg_error", "Invalid argument.").to_owned()
    }
    fn not_found(&self) -> String {
        self.text("apt_search_not_found", "No matching plugin was found.")
            .to_owned()
    }
    fn not_installed(&self) -> String {
        self.text("apt_not_exist", "That plugin is not installed.")
            .to_owned()
    }
    fn no_versions(&self) -> String {
        self.text(
            "apt_why_not_install_a_plugin",
            "No catalog plugins are installed.",
        )
        .to_owned()
    }
    fn title(&self) -> &str {
        self.text("apt_name", "RustMaid Plugins Manager")
    }
    fn example(&self) -> String {
        format!("{}{}", self.prefix, self.spelling)
    }

    async fn command(
        &self,
        handler: &str,
        args: &[&str],
        has_child: bool,
    ) -> Result<Option<String>> {
        let result = match (handler, args) {
            ("apt", _) => self.argument_error(),
            ("apt.status", []) if has_child => self.status().await?,
            ("apt.list", _) => self.list(args).await?,
            ("apt.search" | "apt.show", []) if has_child => self
                .text("apt_search_no_name", "Enter a plugin name.")
                .to_owned(),
            ("apt.search", [pattern]) => self.search(pattern).await?,
            ("apt.show", [name]) => self.show(name).await?,
            ("apt.show", _) => return Ok(None),
            ("apt.export", _) => self.export().await?,
            ("apt.install", []) if has_child => self.install_document().await?,
            ("apt.install", [_, ..]) => self.install_locked(args, false).await?,
            ("apt.move", [file]) => {
                let name = self
                    .catalog
                    .move_attachment(
                        std::path::Path::new(file),
                        self.catalog.sources()[0].dialect,
                    )
                    .await?;
                format!("{} {name}", self.text("apt_installed", "Installed"))
            }
            ("apt.update", []) => self.update_all().await?,
            ("apt.update", [name]) => self.install_locked(&[name], true).await?,
            ("apt.enable" | "apt.disable" | "apt.remove", [name]) => {
                self.change_local(name, handler).await?
            }
            ("apt_source", _) => self.sources(args).await?,
            _ => self.argument_error(),
        };
        Ok(Some(result))
    }

    async fn status(&self) -> Result<String> {
        let rows = self.runtime.local_plugins().await?;
        let names = |state: &str, empty: &str| {
            let names: Vec<_> = rows
                .iter()
                .filter(|r| r["state"] == state)
                .filter_map(|r| r["name"].as_str())
                .collect();
            if names.is_empty() {
                empty.to_owned()
            } else {
                names.join(", ")
            }
        };
        Ok(format!(
            "{}\n{}: {}\n{}: {}\n{}: {}",
            self.text("apt_plugin_list", "Plugin list"),
            self.text("apt_plugin_running", "Running"),
            names("enabled", self.text("apt_no_running_plugins", "None")),
            self.text("apt_plugin_disabled", "Disabled"),
            names("disabled", self.text("apt_no_disabled_plugins", "None")),
            self.text("apt_plugin_failed", "Failed"),
            names("failed", self.text("apt_no_load_failed_plugins", "None"))
        ))
    }

    async fn list(&self, args: &[&str]) -> Result<String> {
        let mut remote = self.catalog.list().await?;
        if remote.is_empty() {
            return Ok(self.not_found());
        }
        let pages = remote.len().div_ceil(15);
        let page = match args.first().map(|s| s.parse::<i64>()).transpose() {
            Err(_) => return Ok(self.argument_error()),
            Ok(Some(page)) if (1..=pages as i64).contains(&page) => page as usize,
            _ => 1,
        };
        remote.sort_by(|a, b| {
            a.qualified_name
                .split_once(':')
                .map(|(_, n)| n)
                .cmp(&b.qualified_name.split_once(':').map(|(_, n)| n))
        });
        let local = self.runtime.local_plugins().await?;
        let mut text = format!(
            "{} ({page}/{pages})\n",
            self.text("apt_plugin_list", "Plugin list")
        );
        for plugin in remote.iter().skip((page - 1) * 15).take(15) {
            let name = plugin
                .qualified_name
                .split_once(':')
                .expect("qualified catalog name")
                .1;
            let icon = if !plugin.installed {
                "⚪"
            } else if !plugin.status {
                "🔘"
            } else if local
                .iter()
                .any(|p| p["family"] == "legacy" && p["name"] == name && p["state"] == "failed")
            {
                "🔴"
            } else {
                "🟢"
            };
            text.push_str(&format!(
                "\n{icon} {}\n  · {}\n",
                plugin.catalog_name, plugin.des_short
            ));
        }
        text.push_str(&format!(
            "\n🟢: {}, 🔘: {}, 🔴: {}, ⚪: {}.\n",
            self.text("apt_plugin_running", "running"),
            self.text("apt_disable", "disabled"),
            self.text("apt_plugin_failed", "failed"),
            self.text("apt_plugin_not_installed", "not installed")
        ));
        let next = format!("{} list {}", self.example(), page % pages + 1);
        text.push_str(
            &self
                .text(
                    "apt_plugin_list_des",
                    "For example, use {command} to select a page.",
                )
                .replace("{command}", &next),
        );
        Ok(text)
    }

    async fn search(&self, pattern: &str) -> Result<String> {
        let rows = self.catalog.search(pattern).await?;
        if rows.is_empty() {
            return Ok(self.not_found());
        }
        let matches: Vec<_> = rows
            .iter()
            .map(|r| format!("{} / {}\n  {}", r.catalog_name, version(r), r.des_short))
            .collect();
        Ok(format!(
            "{}:\n\n{}",
            self.text("apt_search_result_hint", "Search results"),
            matches.join("\n\n")
        ))
    }

    async fn show(&self, name: &str) -> Result<String> {
        let Some(p) = self.catalog.lookup(name).await? else {
            return Ok(self.not_found());
        };
        let support = if p.supported {
            self.text("apt_search_supporting", "supported")
        } else {
            self.text("apt_search_not_supporting", "unsupported")
        };
        Ok(format!(
            "{}: {}\n{}: Ver {}\n{}: [{}] {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}",
            self.text("apt_plugin_name", "Plugin name"),
            p.catalog_name,
            self.text("apt_plugin_ver", "Version"),
            version(&p),
            self.text("apt_plugin_source", "Source"),
            p.dialect.as_str(),
            p.remote_source,
            self.text("apt_plugin_section", "Section"),
            p.section,
            self.text("apt_plugin_maintainer", "Maintainer"),
            p.maintainer,
            self.text("apt_plugin_size", "Size"),
            p.size,
            self.text("apt_plugin_support", "Support"),
            support,
            self.text("apt_plugin_des_short", "Description"),
            p.des_short
        ))
    }

    fn qualified(&self, p: &LocalPlugin) -> String {
        let dialect = p
            .origin
            .as_ref()
            .map(|o| o.dialect)
            .or(p.dialect)
            .unwrap_or(self.catalog.sources()[0].dialect);
        format!("{}:{}", dialect.as_str(), p.name)
    }

    async fn export(&self) -> Result<String> {
        let names: Vec<_> = self
            .catalog
            .discover()
            .await?
            .iter()
            .filter(|p| p.version.is_some_and(|v| v != 0.0))
            .map(|p| self.qualified(p))
            .collect();
        Ok(if names.is_empty() {
            self.no_versions()
        } else {
            format!("{} install {}", self.example(), names.join(" "))
        })
    }

    async fn install_document(&self) -> Result<String> {
        let host = crate::user_commands::Managed(self.runtime.transport.as_ref());
        let Some((name, document)) =
            pagermaid_user_commands::read_plugin_document(self.event, &host).await?
        else {
            return Ok(self
                .text("apt_no_py", "Select a .py plugin attachment.")
                .to_owned());
        };
        let dialect = if self.prefix == "-" { "modify" } else { "pyro" };
        let preferred = format!("{dialect}:{name}");
        let selector = if self.catalog.lookup(&preferred).await?.is_some() {
            preferred
        } else {
            name
        };
        let applied = self
            .catalog
            .install_matching_document(&selector, &document)
            .await?;
        let name = applied.qualified_name.clone();
        self.runtime
            .activate_packages(Changes::from(applied), false)
            .await?;
        Ok(format!(
            "{}\n\n{} {name} {}",
            self.title(),
            self.text("apt_plugin", "Plugin"),
            self.text("apt_installed", "installed")
        ))
    }

    async fn update_all(&self) -> Result<String> {
        let names: Vec<_> = self
            .catalog
            .discover()
            .await?
            .into_iter()
            .filter(|p| p.installed && p.version.is_some_and(|v| v != 0.0))
            .map(|p| p.name)
            .collect();
        if names.is_empty() {
            return Ok(self.no_versions());
        }
        let refs = names.iter().map(String::as_str).collect::<Vec<_>>();
        self.install_locked(&refs, true).await
    }

    async fn install_locked(&self, names: &[&str], update: bool) -> Result<String> {
        let mut changes = Changes::default();
        let mut installed = Vec::new();
        let mut failed = Vec::new();
        let mut current = Vec::new();
        for &name in names {
            let next = async {
                let remote = self
                    .catalog
                    .lookup(name)
                    .await?
                    .context("plugin unavailable")?;
                if remote.installed && !remote.update_available {
                    return Ok(None);
                }
                let applied = if update || remote.installed {
                    self.catalog
                        .update_reversible(&remote.qualified_name)
                        .await?
                } else {
                    self.catalog
                        .install_reversible(&remote.qualified_name)
                        .await?
                };
                Ok::<_, anyhow::Error>(Some(applied))
            }
            .await;
            match next {
                Ok(Some(change)) if change.changed() => {
                    changes.push(change);
                    installed.push(name);
                }
                Ok(_) => current.push(name),
                Err(error) => {
                    self.runtime.record(format!("apt: {name}: {error:#}"));
                    failed.push(name);
                }
            }
        }
        self.runtime.activate_packages(changes, false).await?;
        let mut lines = vec![self.title().to_owned()];
        if !installed.is_empty() {
            let label = if update {
                self.text("apt_updated", "Updated")
            } else {
                self.text("apt_install_success", "Installed")
            };
            lines.push(format!("{label}: {}", installed.join(", ")));
        }
        if !failed.is_empty() {
            lines.push(format!(
                "{} {}",
                self.text("apt_not_found", "Unavailable:"),
                failed.join(", ")
            ));
        }
        if !current.is_empty() {
            if update && installed.is_empty() && failed.is_empty() {
                lines.push(
                    self.text(
                        "apt_loading_from_online_but_nothing_need_to_update",
                        "All plugins are current.",
                    )
                    .to_owned(),
                );
            } else {
                lines.push(format!(
                    "{} {}",
                    self.text("apt_no_update", "Already current:"),
                    current.join(", ")
                ));
            }
        }
        Ok(lines.join("\n"))
    }

    async fn change_local(&self, selector: &str, handler: &str) -> Result<String> {
        let dir = self.runtime.root().join("plugins");
        let (lookup, legacy_selector) = local_selector(selector);
        let package = match packages::find(&dir, &lookup) {
            Ok(p) => p,
            Err(error) => {
                self.runtime.record(format!("apt: {selector}: {error:#}"));
                return Ok(self.not_installed());
            }
        };
        let historical = package.family == Family::Legacy && package.path.is_file();
        if !historical && (selector.starts_with("pyro:") || selector.starts_with("modify:")) {
            return Ok(self.not_installed());
        }
        if !historical {
            // Native components and Python directory packages retain the app's original replies.
            if handler == "apt.remove" {
                self.runtime.remove_locked(&lookup).await?;
                return Ok(format!("Removed {selector}"));
            }
            let enable = handler == "apt.enable";
            self.runtime.toggle_locked(&lookup, enable).await?;
            return Ok(format!(
                "{selector}: {}",
                if enable { "enable" } else { "disable" }
            ));
        }
        if handler == "apt.remove" {
            let change = self
                .catalog
                .remove_local_reversible(&legacy_selector)
                .await?;
            self.runtime
                .activate_packages(Changes::from(change), true)
                .await?;
            Ok(format!(
                "{} {selector}",
                self.text("apt_remove_success", "Removed")
            ))
        } else {
            let enable = handler == "apt.enable";
            let change = self
                .catalog
                .set_enabled_reversible(&legacy_selector, enable)
                .await?;
            if !change.changed() {
                return Ok(self.not_installed());
            }
            self.runtime
                .activate_packages(Changes::from(change), !enable)
                .await?;
            let label = if enable {
                self.text("apt_enable", "enabled")
            } else {
                self.text("apt_disable", "disabled")
            };
            Ok(format!(
                "{} {selector} {label}",
                self.text("apt_plugin", "Plugin")
            ))
        }
    }

    async fn upload(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let label = if self.prefix == "-" {
            "PagerMaid-Modify"
        } else {
            "PagerMaid-Pyro"
        };
        let caption = format!("{}\n\n{label} {name} plugin.", self.title());
        self.runtime
            .transport
            .invoke(
                self.event
                    .response(self.text("apt_uploading", "Uploading plugin…")),
            )
            .await?;
        pagermaid_user_commands::send_plugin_document(
            self.event,
            &crate::user_commands::Managed(self.runtime.transport.as_ref()),
            name,
            bytes,
            &caption,
        )
        .await
    }

    async fn sources(&self, args: &[&str]) -> Result<String> {
        if args.is_empty() {
            let lines: Vec<_> = self
                .catalog
                .sources()
                .iter()
                .map(|s| format!("[{}] {}", s.dialect.as_str(), s.url()))
                .collect();
            return Ok(format!(
                "{}\n\n{}",
                self.text("apt_source_header", "Plugin sources"),
                lines.join("\n")
            ));
        }
        let (add, url, dialect) = match args {
            ["add", url] => (true, *url, self.catalog.source_dialect(url)),
            ["add", url, "pyro"] => (true, *url, Dialect::Pyro),
            ["add", url, "modify"] => (true, *url, Dialect::Modify),
            ["del", url] => (false, *url, Dialect::Pyro),
            _ => return Ok(self.argument_error()),
        };
        let Ok(source) = CatalogSource::new(dialect, url) else {
            return Ok(self
                .text("apt_source_add_invalid", "Invalid catalog URL.")
                .to_owned());
        };
        if add {
            if self
                .catalog
                .sources()
                .iter()
                .any(|s| s.url() == source.url())
            {
                return Ok(self
                    .text("apt_source_add_failed", "Source already exists.")
                    .to_owned());
            }
            let root = self.runtime.root().to_owned();
            let feed = source.clone();
            let candidate =
                tokio::task::spawn_blocking(move || Catalog::with_sources(root, vec![feed]))
                    .await??;
            if !candidate.list().await.is_ok_and(|rows| !rows.is_empty()) {
                return Ok(self
                    .text("apt_source_add_invalid", "Invalid or empty catalog.")
                    .to_owned());
            }
        }
        let services = self.runtime.builtins.services().clone();
        let changed = tokio::task::spawn_blocking(move || {
            services.change_plugin_source(source.url(), add.then_some(dialect.as_str()))
        })
        .await??;
        Ok(match (add, changed) {
            (true, true) => self.text("apt_source_add_success", "Added source."),
            (true, false) => self.text("apt_source_add_failed", "Source already exists."),
            (false, true) => self.text("apt_source_del_success", "Removed source."),
            (false, false) => self.text("apt_source_del_failed", "No such custom source."),
        }
        .to_owned())
    }
}

fn local_selector(selector: &str) -> (String, String) {
    match selector.split_once(':') {
        Some(("pyro" | "modify", name)) => (format!("legacy:{name}"), selector.to_owned()),
        Some(("legacy", name)) => (selector.to_owned(), name.to_owned()),
        _ => (selector.to_owned(), selector.to_owned()),
    }
}

fn version(p: &RemotePlugin) -> String {
    p.version
        .map_or_else(|| "None".to_owned(), |v| format!("{v:?}"))
}
