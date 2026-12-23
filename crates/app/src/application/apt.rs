//! The owner's apt commands share the account's package lock and activation
//! transaction. The worker supplies command arguments only, never a path to send,
//! a destination, a catalog index, or code to run.
pub(super) mod available;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, bail, ensure, Context, Result};
use pagermaid_catalog::{Applied, Catalog};
use pagermaid_model::{Event, FormattedText, TextStyle};
use pagermaid_services::i18n::Catalog as Language;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Runtime;
use crate::{
    catalog_admin::Changes,
    contract::MANAGEMENT,
    local_apt,
    packages::{self, Family},
};

const CHILDREN: &[&str] = &[
    "install", "remove", "status", "enable", "disable", "upload", "update", "search", "show",
    "list", "export", "move", "setting",
];

const USAGE: &str = "[list|update|search|show|status|install|remove|enable|disable|upload|export|reload|source|setting]";

pub(super) fn registrations() -> Vec<Value> {
    let row = |name: &str, handler: &str| {
        json!({
            "plugin": MANAGEMENT, "handler":handler, "dialect":"pm", "command":name,
            "kind":"messages", "sudo":false, "builtin":true, "need_admin":true,
        })
    };
    let child = |name: &str, handler: &str| {
        let mut reg = row(name, handler);
        reg["parent"] = "apt".into();
        reg
    };
    let mut rows: Vec<_> = CHILDREN
        .iter()
        .map(|name| child(name, &format!("apt.{name}")))
        .collect();
    // All owner management registrations run at priority zero. Put children
    // before the fallback so a valid subcommand produces a single response.
    let mut apt = row("apt", "apt");
    apt["parameters"] = USAGE.into();
    apt["description"] = "Manage plugins and their sources.".into();
    rows.extend([
        child("source", "apt_source"),
        child("reload", "reload"),
        apt,
    ]);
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
        return vec![text.trim()];
    }
    if !text.contains('"') {
        return text.split_whitespace().collect();
    }
    // Double quotes cannot occur in a package filename, so names with spaces
    // round-trip through export without interpreting escapes or shell syntax.
    let mut args = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        if let Some((name, tail)) = rest.strip_prefix('"').and_then(|s| s.split_once('"')) {
            if tail.is_empty() || tail.starts_with(char::is_whitespace) {
                args.push(name);
                rest = tail.trim_start();
                continue;
            }
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        args.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    args
}

pub(super) fn sensitive(handler: &str, args: &[&str]) -> bool {
    match handler {
        "apt.install" => true,
        "apt.update" => args.len() <= 1,
        "apt.enable" | "apt.disable" | "apt.remove" | "apt.upload" | "apt.move" => args.len() == 1,
        "apt_source" => matches!(args.first(), Some(&"add" | &"del")),
        "apt.setting" => true,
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
    Removed(Removal),
}

enum Removal {
    Catalog(Applied),
    Distribution(String, local_apt::LocalChange),
}

impl Removal {
    fn accept(self) {
        match self {
            Self::Catalog(change) => {
                change.accept();
            }
            Self::Distribution(_, change) => change.accept(),
        }
    }

    fn into_changes(self) -> (String, Changes) {
        match self {
            Self::Catalog(change) => (change.plugin.name.clone(), Changes::from(change)),
            Self::Distribution(name, change) => {
                let mut changes = Changes::default();
                changes.push_local(change);
                (name, changes)
            }
        }
    }
}

enum Reply {
    Text(FormattedText),
    Document(crate::package_exchange::Document),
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

fn failure_notice(handler: &str) -> &'static str {
    match handler {
        "apt.update" => "Could not update the selected plugins from their installed sources.",
        "apt.install" | "apt.move" => "Could not install the selected plugin.",
        "apt.upload" => "Could not share the selected plugin.",
        "apt.enable" | "apt.disable" => "Could not change the plugin state.",
        "apt.remove" => "Could not remove the selected plugin.",
        "apt.setting" => "Could not access the requested plugin setting.",
        "apt_source" => "Could not access the requested plugin source.",
        _ => "Could not read the plugin list.",
    }
}

pub(super) fn owner(event: &Event) -> Result<()> {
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

fn saved_attachment_owner(event: &Event) -> Option<i64> {
    let owner = event.raw.as_ref()?.get("self_id")?.as_i64()?;
    (owner > 0
        && event.outgoing
        && event.sender_id == owner
        && pagermaid_user_commands::original_saved_text(event, owner))
    .then_some(owner)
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
        if state.started.load(std::sync::atomic::Ordering::Acquire) {
            // The routed command owns this packet, even while its reply is in flight.
            return Ok(());
        }
        if state
            .file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let staged = async {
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
                    let dir = self.root().join("plugins");
                    match packages::find(&dir, &lookup) {
                        Ok(package) => {
                            ensure!(package.family == Family::Legacy, "select a plugin file");
                            if local_apt::managed_names(self.root())?.contains(&package.name) {
                                let change = remove_distribution(self.root(), &package, selection)?;
                                return Ok(Some(Staged::Removed(change)));
                            }
                            ensure!(package.path.is_file(), "select a plugin file");
                        }
                        Err(error) if error.is::<packages::NotInstalled>() => {
                            // Only an actually missing name can discard orphaned historical
                            // metadata. An explicit selector for the wrong family cannot.
                            let name = available::bare_name(selection);
                            ensure!(
                                !packages::discover(&dir)?.iter().any(|p| p.name == name),
                                "a different installed package owns the selected name"
                            );
                        }
                        Err(error) => return Err(error),
                    }
                    let Some(change) = catalog.stage_removal(&legacy).await? else {
                        return Ok(None);
                    };
                    Staged::Removed(Removal::Catalog(change))
                }
                _ => bail!("unknown plugin file helper"),
            };
            Ok::<_, anyhow::Error>(Some(staged))
        }
        .await
        .map_err(|error| {
            self.record(format!("apt file helper {handler}: {error:#}"));
            anyhow!(failure_notice(handler))
        })?;
        *state.file.lock().unwrap_or_else(|e| e.into_inner()) = staged;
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
        let attachment_owner = (handler == "apt.install" && args.is_empty())
            .then(|| saved_attachment_owner(event))
            .flatten();
        let sensitive = sensitive(handler, args);
        let state = sensitive
            .then(|| self.deliveries.package(packet_id))
            .transpose()?;
        if let Some(state) = &state {
            state.check(handler, args)?;
        }
        let prepare = || async {
            let _lock = if sensitive {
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
                let exported =
                    crate::package_exchange::export(self.root(), &apt.catalog, selector).await;
                let reply = match exported {
                    Ok(document) => Reply::Document(document),
                    Err(error) if error.is::<packages::NotInstalled>() => {
                        Reply::Text(apt.not_installed().into())
                    }
                    Err(error) => return Err(error),
                };
                return Ok((apt, Some(reply)));
            }
            let staged = state
                .as_ref()
                .and_then(|s| s.file.lock().unwrap_or_else(|e| e.into_inner()).take());
            let text = match staged {
                Some(Staged::Removed(change)) => {
                    let (name, changes) = change.into_changes();
                    self.activate_packages(changes, true).await?;
                    Some(format!("{} {name}", apt.text("apt_remove_success", "Removed")).into())
                }
                Some(Staged::Moved(name)) => {
                    Some(format!("{} {name}", apt.text("apt_installed", "Installed")).into())
                }
                None => apt.command(handler, args, has_child).await?,
            };
            Ok::<_, anyhow::Error>((apt, text.map(Reply::Text)))
        };
        let deliver = || async {
            // The mutation lock has been released before delivering either a
            // bounded document snapshot or a reply to the pinned owner packet.
            let text = match prepare().await {
                Ok((_, None)) => return Ok(()),
                Ok((_, Some(Reply::Text(text)))) => text,
                Ok((apt, Some(Reply::Document(file)))) => {
                    match apt.upload(&file.filename, &file.bytes).await {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            self.record(format!("apt upload: {error:#}"));
                            failure_notice(handler).into()
                        }
                    }
                }
                Err(error) => {
                    // Store diagnostic chains (potential paths or worker output)
                    // only in the local journal.
                    self.record(format!("{handler}: {error:#}"));
                    match error.downcast_ref::<crate::package_exchange::PrivatePackageFile>() {
                        Some(refusal) => refusal.to_string().into(),
                        None if handler == "apt.update"
                            && error.is::<crate::catalog_admin::ActivationRestored>() =>
                        {
                            "Plugin update rolled back after a load error. Previous plugin files were restored.".into()
                        }
                        None => failure_notice(handler).into(),
                    }
                }
            };
            let action = event.formatted_response(text);
            let action = if handler == "apt_source" && matches!(args, [] | ["list"]) {
                action.no_link_preview()
            } else {
                action
            };
            match attachment_owner {
                Some(owner) => self.transport.invoke_as_owner(owner, action).await,
                None => self.transport.invoke(action).await,
            }
            .map(|_| ())
            .map_err(|error| {
                self.record(format!("deliver {handler} result: {error:#}"));
                anyhow!("Could not deliver the plugin command result.")
            })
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
                    deliver().await.map_err(|e| e.to_string())
                })
                .await;
            result.clone().map_err(|msg| anyhow!(msg))
        } else {
            deliver().await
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
    fn heading(&self) -> FormattedText {
        let mut text = FormattedText::new();
        text.styled(TextStyle::Bold, self.title());
        text
    }
    fn example(&self) -> String {
        format!("{}{}", self.prefix, self.spelling)
    }

    async fn command(
        &self,
        handler: &str,
        args: &[&str],
        has_child: bool,
    ) -> Result<Option<FormattedText>> {
        let result = match (handler, args) {
            ("apt", [] | ["help"]) => {
                let mut text = self.heading();
                text.push("\n");
                text.styled(TextStyle::Code, &format!("{} {USAGE}", self.example()));
                text
            }
            ("apt", _) => self.argument_error().into(),
            ("apt.status", []) if has_child => self.status().await?,
            ("apt.list", _) => self.list(args).await?,
            ("apt.search" | "apt.show", []) if has_child => self
                .text("apt_search_no_name", "Enter a plugin name.")
                .into(),
            ("apt.search", [pattern]) => self.search(pattern).await?,
            ("apt.show", [name]) => self.show(name).await?,
            ("apt.show", _) => return Ok(None),
            ("apt.export", _) => self.export().await?.into(),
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
                format!("{} {name}", self.text("apt_installed", "Installed")).into()
            }
            ("apt.update", []) => self.update_all().await?,
            ("apt.update", [name]) => self.install_locked(&[name], true).await?,
            ("apt.enable" | "apt.disable" | "apt.remove", [name]) => {
                self.change_local(name, handler).await?.into()
            }
            ("apt_source", _) => self.sources(args).await?,
            ("apt.setting", [name, key, rest @ ..]) => self.setting(name, key, rest).await?.into(),
            _ => self.argument_error().into(),
        };
        Ok(Some(result))
    }

    async fn setting(&self, name: &str, key: &str, args: &[&str]) -> Result<String> {
        let root = self.runtime.root().to_owned();
        let name = name.to_owned();
        let key = key.to_owned();
        let unset = args == ["--unset"];
        if !unset && args.contains(&"--unset") {
            return Ok(self.argument_error());
        }
        let value = (!args.is_empty() && !unset).then(|| args.join(" "));
        let result = tokio::task::spawn_blocking(move || {
            crate::plugin_settings::execute(&root, &name, &key, value.as_deref(), unset)
        })
        .await??;
        Ok(result.to_string())
    }

    async fn status(&self) -> Result<FormattedText> {
        let mut rows = self.runtime.local_plugins().await?;
        rows.dedup_by(|a, b| a["name"] == b["name"]);
        let mut text = FormattedText::new();
        text.styled(TextStyle::Bold, self.text("apt_plugin_list", "Plugin list"));
        for (state, label, empty) in [
            (
                "enabled",
                self.text("apt_plugin_running", "Running"),
                self.text("apt_no_running_plugins", "None"),
            ),
            (
                "disabled",
                self.text("apt_plugin_disabled", "Disabled"),
                self.text("apt_no_disabled_plugins", "None"),
            ),
            (
                "failed",
                self.text("apt_plugin_failed", "Failed"),
                self.text("apt_no_load_failed_plugins", "None"),
            ),
        ] {
            text.push(&format!("\n{label}: "));
            let names: Vec<_> = rows
                .iter()
                .filter(|r| r["state"] == state)
                .filter_map(|r| r["name"].as_str())
                .collect();
            if names.is_empty() {
                text.styled(TextStyle::Code, empty);
            } else {
                text.push(&names.join(", "));
            }
        }
        Ok(text)
    }

    async fn list(&self, args: &[&str]) -> Result<FormattedText> {
        let remote = available::list(self.runtime.root(), &self.catalog, None).await?;
        if remote.is_empty() {
            return Ok(self.not_found().into());
        }
        let pages = remote.len().div_ceil(15);
        let page = match args.first().map(|s| s.parse::<i64>()).transpose() {
            Err(_) => return Ok(self.argument_error().into()),
            Ok(Some(page)) if (1..=pages as i64).contains(&page) => page as usize,
            _ => 1,
        };

        let local = self.runtime.local_plugins().await?;
        let mut text = FormattedText::new();
        text.styled(
            TextStyle::Bold,
            &format!(
                "{} ({page}/{pages})",
                self.text("apt_plugin_list", "Plugin list")
            ),
        );
        text.push("\n\n");
        text.span(TextStyle::ExpandableBlockquote, |quote| {
            for plugin in remote.iter().skip((page - 1) * 15).take(15) {
                let state = local.iter().find(|p| p["name"] == plugin.name());
                let icon = match state.and_then(|p| p["state"].as_str()) {
                    Some("enabled") => "🟢",
                    Some("disabled") => "🔘",
                    Some("failed") => "🔴",
                    _ => "⚪️",
                };
                quote.push(icon);
                quote.push(" ");
                quote.styled(TextStyle::Code, plugin.name());
                quote.push("\n  · ");
                quote.push(plugin.description());
                quote.push("\n");
            }
            quote.push(&format!(
                "\n🟢: {}, 🔘: {}, 🔴: {}, ⚪️: {}.",
                self.text("apt_plugin_running", "running"),
                self.text("apt_disable", "disabled"),
                self.text("apt_plugin_failed", "failed"),
                self.text("apt_plugin_not_installed", "not installed")
            ));
        });
        text.push("\n");
        let next = format!("{} list {}", self.example(), page % pages + 1);
        let mut hint = self
            .text(
                "apt_plugin_list_des",
                "For example, use {command} to select a page.",
            )
            .split("{command}");
        text.push(hint.next().unwrap_or_default());
        for part in hint {
            text.styled(TextStyle::Code, &next);
            text.push(part);
        }
        Ok(text)
    }

    async fn search(&self, pattern: &str) -> Result<FormattedText> {
        let rows = match available::list(self.runtime.root(), &self.catalog, Some(pattern)).await {
            Ok(rows) => rows,
            Err(error) if error.is::<regex::Error>() => {
                return Ok(self
                    .text(
                        "apt_search_invalid_pattern",
                        "Invalid regular expression in the plugin search.",
                    )
                    .into());
            }
            Err(error) => return Err(error),
        };
        if rows.is_empty() {
            return Ok(self.not_found().into());
        }
        let mut text = FormattedText::from(self.text("apt_search_result_hint", "Search results"));
        text.push(":");
        for row in rows {
            text.push("\n\n");
            text.styled(TextStyle::Code, row.name());
            text.push(" / ");
            text.styled(TextStyle::Code, &row.version());
            text.push("\n  ");
            text.push(row.description());
        }
        Ok(text)
    }

    async fn show(&self, name: &str) -> Result<FormattedText> {
        let Some(p) = available::lookup(self.runtime.root(), &self.catalog, name).await? else {
            return Ok(self.not_found().into());
        };
        let mut text = FormattedText::from(self.text("apt_plugin_name", "Plugin name"));
        text.push(": ");
        text.styled(TextStyle::Code, p.name());
        text.push(&format!("\n{}: ", self.text("apt_plugin_ver", "Version")));
        text.styled(TextStyle::Code, &format!("Ver {}", p.version()));
        text.push(&format!("\n{}: ", self.text("apt_plugin_source", "Source")));
        let source = p.source(&self.catalog);
        if source.starts_with("https://") || source.starts_with("http://") {
            text.styled(TextStyle::TextLink(source.to_owned()), source);
        } else {
            text.push(source);
        }
        if let available::Offer::Python(legacy) = &p {
            for (label, value) in [
                (self.text("apt_plugin_section", "Section"), &legacy.section),
                (
                    self.text("apt_plugin_maintainer", "Maintainer"),
                    &legacy.maintainer,
                ),
                (self.text("apt_plugin_size", "Size"), &legacy.size),
            ] {
                text.push(&format!("\n{label}: "));
                text.styled(TextStyle::Code, value);
            }
            let support = if legacy.supported {
                self.text("apt_search_supporting", "supported")
            } else {
                self.text("apt_search_not_supporting", "unsupported")
            };
            text.push(&format!(
                "\n{}: {support}",
                self.text("apt_plugin_support", "Support")
            ));
        }
        text.push(&format!(
            "\n{}: ",
            self.text("apt_plugin_des_short", "Description")
        ));
        text.push(p.description());
        Ok(text)
    }

    async fn export(&self) -> Result<String> {
        let names = available::installed_names(self.runtime.root(), &self.catalog).await?;
        Ok(if names.is_empty() {
            self.no_versions()
        } else {
            let names: Vec<_> = names
                .into_iter()
                .map(|name| {
                    if name.contains(char::is_whitespace) {
                        format!(r#""{name}""#)
                    } else {
                        name
                    }
                })
                .collect();
            format!("{} install {}", self.example(), names.join(" "))
        })
    }

    async fn install_document(&self) -> Result<FormattedText> {
        let private_transport = crate::user_commands::CommandTransport::new(
            self.runtime.transport.as_ref(),
            self.runtime.builtins.services(),
            saved_attachment_owner(self.event),
        );
        let host = crate::user_commands::Managed(&private_transport);
        let Some((filename, bytes)) =
            pagermaid_user_commands::read_package_document(self.event, &host).await?
        else {
            return Ok(self.text("apt_no_py", "Select a plugin attachment.").into());
        };
        match self.install_snapshot(&filename, bytes).await {
            Err(error) if error.is::<crate::package_exchange::UnapprovedCatalogDocument>() => {
                self.runtime.record(format!("apt.install: {error:#}"));
                Ok(self.text(
                    "apt_attachment_unverified",
                    "No trusted package source verified this attachment. It was not installed. In Saved Messages, reply to the file for local approval instructions.",
                ).into())
            }
            result => result,
        }
    }

    fn can_preview_attachment(&self, name: &str) -> bool {
        saved_attachment_owner(self.event).is_some()
            && packages::valid_name(name).is_ok()
            && !name.ends_with("__init__")
            && matches!(
                packages::find(&self.runtime.root().join("plugins"), name),
                Err(error) if error.is::<packages::NotInstalled>()
            )
    }

    fn preview_attachment(&self, bytes: &[u8]) -> FormattedText {
        let mut reply = self.heading();
        reply.push("\n\n");
        reply.push(self.text(
            "apt_attachment_preview",
            "This attachment is not installed. Review it on the RustMaid host before approving it.",
        ));
        reply.push("\nSHA-256: ");
        reply.styled(TextStyle::Code, &format!("{:x}", Sha256::digest(bytes)));
        reply.push("\n\n");
        reply.push(self.text(
            "apt_attachment_approve",
            "If you trust the reviewed file, place that exact file in the instance's packages/ directory on the host, then reply to the original document with:",
        ));
        reply.push("\n");
        reply.styled(TextStyle::Code, &format!("{} install", self.example()));
        reply
    }

    async fn install_snapshot(&self, filename: &str, bytes: Vec<u8>) -> Result<FormattedText> {
        use crate::package_exchange::{self, ArchiveOffer};

        let root = self.runtime.root();
        let mut changes = Changes::default();
        let name = if let Some(name) = filename.strip_suffix(".py") {
            let directory = root.to_owned();
            let file = filename.to_owned();
            let (distribution, bytes) = tokio::task::spawn_blocking(move || {
                let offer = package_exchange::match_local_document(&directory, &file, &bytes);
                (offer, bytes)
            })
            .await?;
            let tracked = pagermaid_catalog::local_versions(root)?.contains_key(name);
            let managed = local_apt::managed_names(root)?.contains(name);
            ensure!(!(tracked && managed), "conflicting installed sources");
            // A recorded catalog installation can only be replaced by a document
            // from that origin, even if a new local source now has the same name.
            let distribution = if tracked { None } else { distribution? };
            ensure!(
                !managed || distribution.is_some(),
                "installed source unavailable"
            );
            if let Some(offer) = distribution {
                let offer = available::Offer::Distribution(offer);
                let name = offer.name().to_owned();
                offer
                    .stage(root, &self.catalog, false, &mut changes)
                    .await?;
                name
            } else {
                let applied = match package_exchange::install_catalog_document(
                    root,
                    &self.catalog,
                    filename,
                    &bytes,
                )
                .await
                {
                    // This is a preview only. No path, approval or executable
                    // file is created in response to an unmatched document.
                    Err(error)
                        if !tracked
                            && !managed
                            && error.is::<package_exchange::UnapprovedCatalogDocument>()
                            && self.can_preview_attachment(name) =>
                    {
                        self.runtime.record(format!("apt.install: {error:#}"));
                        return Ok(self.preview_attachment(&bytes));
                    }
                    result => result?,
                };
                let name = applied.plugin.name.clone();
                changes.push(applied);
                name
            }
        } else {
            let offer = match package_exchange::match_archive_document(
                root,
                &self.catalog,
                filename,
                &bytes,
            )
            .await?
            {
                ArchiveOffer::Native(p) => available::Offer::Native(p),
                ArchiveOffer::Python(p) => available::Offer::Distribution(p),
            };
            let name = offer.name().to_owned();
            offer
                .stage(root, &self.catalog, false, &mut changes)
                .await?;
            name
        };
        self.runtime.activate_packages(changes, false).await?;
        let mut text = self.heading();
        text.push(&format!(
            "\n\n{} {name} {}",
            self.text("apt_plugin", "Plugin"),
            self.text("apt_installed", "installed")
        ));
        Ok(text)
    }

    async fn update_all(&self) -> Result<FormattedText> {
        let names = available::update_candidates(self.runtime.root(), &self.catalog).await?;

        if names.is_empty() {
            return Ok(self.no_versions().into());
        }
        let refs = names.iter().map(String::as_str).collect::<Vec<_>>();
        self.install_locked(&refs, true).await
    }

    async fn install_locked(&self, names: &[&str], update: bool) -> Result<FormattedText> {
        if !update
            && names
                .iter()
                .any(|name| pagermaid_catalog::check_install_selector(name).is_err())
        {
            let mut text = self.heading();
            text.push("\n");
            text.push(self.text(
                "apt_install_name_only",
                "Install by plugin name without a source-type prefix:",
            ));
            text.push("\n");
            text.styled(
                TextStyle::Code,
                &format!("{} install <name>", self.example()),
            );
            return Ok(text);
        }
        let mut changes = Changes::default();
        let mut installed = Vec::new();
        let mut failed = Vec::new();
        let mut current = Vec::new();
        for &selector in names {
            let name = available::bare_name(selector);
            let name = if packages::valid_name(name).is_ok() {
                name
            } else {
                "?"
            };
            match available::stage(
                self.runtime.root(),
                &self.catalog,
                selector,
                update,
                &mut changes,
            )
            .await
            {
                Ok(true) => installed.push(name),
                Ok(false) => current.push(name),
                Err(error) => {
                    self.runtime.record(format!("apt: {selector}: {error:#}"));
                    let name = if !update {
                        name.to_owned()
                    } else if error.is::<packages::NotInstalled>() {
                        format!("{name} ({})", self.text("apt_not_exist", "not installed"))
                    } else if let Some(reason) = error.downcast_ref::<available::StageFailure>() {
                        format!("{name} ({reason})")
                    } else {
                        name.to_owned()
                    };
                    failed.push(name);
                }
            }
        }
        // Historical batch installs keep independent successes. An update batch
        // publishes one coherent generation or restores all its previous versions.
        let mut text = self.heading();
        if update && !failed.is_empty() {
            drop(changes);
            text.push(&format!(
                "\n{}: {}",
                self.text("apt_update_failed", "Update failed"),
                failed.join(", "),
            ));
            return Ok(text);
        }
        if update {
            self.runtime.activate_package_update(changes).await?;
        } else {
            self.runtime.activate_packages(changes, false).await?;
        }

        if !installed.is_empty() {
            let label = if update {
                self.text("apt_updated", "Updated")
            } else {
                self.text("apt_install_success", "Installed")
            };
            text.push(&format!("\n{label}: {}", installed.join(", ")));
        }
        if !failed.is_empty() {
            text.push(&format!(
                "\n{} {}",
                self.text("apt_not_found", "Unavailable:"),
                failed.join(", ")
            ));
        }
        if !current.is_empty() {
            if update && installed.is_empty() && failed.is_empty() {
                text.push("\n");
                self.push_no_updates(&mut text);
            } else {
                text.push(&format!(
                    "\n{} {}",
                    self.text("apt_no_update", "Already current:"),
                    current.join(", ")
                ));
            }
        }
        Ok(text)
    }

    fn push_no_updates(&self, text: &mut FormattedText) {
        // Only the localized notice contains Markdown emphasis. Package names
        // and catalog descriptions are appended literally at their call sites.
        let mut rest = self.text(
            "apt_loading_from_online_but_nothing_need_to_update",
            "**All plugins are current.**",
        );
        while let Some((prefix, marked)) = rest.split_once("**") {
            let Some((bold, suffix)) = marked.split_once("**") else {
                break;
            };
            text.push(prefix);
            text.styled(TextStyle::Bold, bold);
            rest = suffix;
        }
        text.push(rest);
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
        let name = &package.name;
        let managed = package.family == Family::Legacy
            && local_apt::managed_names(self.runtime.root())?.contains(name);
        ensure!(
            !managed || !pagermaid_catalog::local_versions(self.runtime.root())?.contains_key(name),
            "conflicting installed sources"
        );
        let historical = package.family == Family::Legacy && package.path.is_file() && !managed;
        if !historical && historical_selector(selector) {
            return Ok(self.not_installed());
        }
        if handler == "apt.remove" {
            let removal = if managed {
                Some(remove_distribution(
                    self.runtime.root(),
                    &package,
                    selector,
                )?)
            } else if historical {
                Some(Removal::Catalog(
                    self.catalog
                        .remove_local_reversible(&legacy_selector)
                        .await?,
                ))
            } else {
                None
            };
            if let Some(removal) = removal {
                self.runtime
                    .activate_packages(removal.into_changes().1, true)
                    .await?;
            } else {
                self.runtime.remove_locked(&lookup).await?;
            }
            return Ok(format!(
                "{} {name}",
                self.text("apt_remove_success", "Removed")
            ));
        }
        let enable = handler == "apt.enable";
        if historical {
            let change = self
                .catalog
                .set_enabled_reversible(&legacy_selector, enable)
                .await?;
            self.runtime
                .activate_packages(Changes::from(change), !enable)
                .await?;
        } else {
            self.runtime.toggle_locked(&lookup, enable).await?;
        }
        let label = if enable {
            self.text("apt_enable", "enabled")
        } else {
            self.text("apt_disable", "disabled")
        };
        Ok(format!(
            "{} {name} {label}",
            self.text("apt_plugin", "Plugin")
        ))
    }

    async fn upload(&self, filename: &str, bytes: &[u8]) -> Result<()> {
        pagermaid_user_commands::package_document_stem(filename)
            .context("invalid package document name")?;
        self.runtime
            .transport
            .invoke(
                self.event
                    .response(self.text("apt_uploading", "Uploading plugin…")),
            )
            .await?;
        pagermaid_user_commands::send_titled_package_document(
            self.event,
            &crate::user_commands::Managed(self.runtime.transport.as_ref()),
            filename,
            bytes,
            self.title(),
        )
        .await
    }

    async fn sources(&self, args: &[&str]) -> Result<FormattedText> {
        if args.is_empty() || args == ["list"] {
            let mut text = FormattedText::new();
            text.styled(
                TextStyle::Bold,
                self.text("apt_source_header", "Plugin sources"),
            );
            text.push("\n");
            for url in available::source_urls(&self.catalog) {
                text.push("\n");
                text.styled(TextStyle::TextLink(url.clone()), &url);
            }
            return Ok(text);
        }
        let (add, url, requested) = match args {
            ["add", url] => (true, *url, None),
            ["add", url, kind @ ("pyro" | "modify" | "native")] => (true, *url, Some(*kind)),
            ["del", url] => (false, *url, None),
            _ => return Ok(self.argument_error().into()),
        };
        let changed = if add {
            available::add_source(self.runtime.root(), &self.catalog, url, requested).await
        } else {
            available::remove_source(self.runtime.root(), &self.catalog, url).await
        };
        let changed = match changed {
            Ok(changed) => changed,
            Err(error) => {
                self.runtime.record(format!("apt source: {error:#}"));
                let message = if add {
                    self.text("apt_source_add_invalid", "Invalid or empty catalog.")
                } else {
                    self.text(
                        "apt_source_del_error",
                        "Could not remove the plugin source.",
                    )
                };
                return Ok(message.into());
            }
        };
        Ok(match (add, changed) {
            (true, true) => self.text("apt_source_add_success", "Added source."),
            (true, false) => self.text("apt_source_add_failed", "Source already exists."),
            (false, true) => self.text("apt_source_del_success", "Removed source."),
            (false, false) => self.text("apt_source_del_failed", "No such custom source."),
        }
        .into())
    }
}

fn historical_selector(selector: &str) -> bool {
    selector.starts_with("pyro:") || selector.starts_with("modify:")
}

fn remove_distribution(
    root: &std::path::Path,
    package: &packages::Package,
    selector: &str,
) -> Result<Removal> {
    ensure!(
        !historical_selector(selector)
            && !pagermaid_catalog::local_versions(root)?.contains_key(&package.name),
        "installed package belongs to a different or conflicting source"
    );
    let change =
        local_apt::stage_remove(root, &package.name)?.context("package ownership changed")?;
    Ok(Removal::Distribution(package.name.clone(), change))
}

fn local_selector(selector: &str) -> (String, String) {
    match selector.split_once(':') {
        Some(("pyro" | "modify", name)) => (format!("legacy:{name}"), selector.to_owned()),
        Some(("legacy", name)) => (selector.to_owned(), name.to_owned()),
        Some(("native", name)) => (format!("pm:{name}"), selector.to_owned()),
        _ => (selector.to_owned(), selector.to_owned()),
    }
}
