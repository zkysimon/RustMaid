//! The owner's apt commands share the account's package lock and activation
//! transaction. The worker supplies command arguments only, never a path to send,
//! a destination, a catalog index, or code to run.
pub(super) mod available;
#[cfg(test)]
use crate::packages::Family;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, bail, ensure, Context, Result};
use pagermaid_catalog::{Applied, Catalog};
use pagermaid_model::{Event, FormattedText, TextStyle};
use pagermaid_services::i18n::Catalog as Language;
use serde_json::{json, Value};

use super::Runtime;
use crate::{catalog_admin::Changes, contract::MANAGEMENT, local_apt, packages};

const CHILDREN: &[&str] = &[
    "install", "remove", "status", "enable", "disable", "upload", "update", "search", "show",
    "list", "export", "move", "setting",
];

const USAGE: &str =
    "[list|update|search|show|status|install|remove|enable|disable|upload|export|source|setting]";

pub(super) fn registrations(language: &Language) -> Vec<Value> {
    let row = |name: &str, handler: &str| {
        json!({
            "plugin": MANAGEMENT, "handler":handler, "dialect":"pm", "command":name,
            "kind":"messages", "sudo":false, "builtin":true, "need_admin":true,
        })
    };
    let child = |name: &str, handler: &str| {
        let mut reg = row(name, handler);
        reg["parent"] = "apt".into();
        let fallback = match name {
            "install" => "Install plugins by name, or reply to a plugin attachment to install it.",
            "remove" => "Uninstall the specified plugin.",
            "status" => "List running, disabled and failed plugins.",
            "enable" => "Enable an installed plugin.",
            "disable" => "Disable a plugin without uninstalling it.",
            "upload" => "Send a shareable copy of an installed plugin to this chat.",
            "update" => "Update one plugin or all eligible plugins from their original sources.",
            "search" => "Search plugin names using a case-insensitive regular expression.",
            "show" => "Show a plugin's version, source and description.",
            "list" => "Browse available plugins and their status by page.",
            "export" => "Generate an install command for plugins that can be reinstalled from their sources.",
            "move" => "Move a Python plugin file from the instance root or downloads directory into the plugin directory.",
            "setting" => "View or change a plugin setting, or clear it with --unset.",
            "source" => "List, add, remove or prioritize plugin sources.",
            _ => unreachable!("unregistered apt subcommand"),
        };
        reg["description"] = language.text(&format!("apt_{name}_des"), fallback).into();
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
    apt["description"] = language
        .text("apt_des", "Manage plugins and their sources.")
        .into();
    rows.extend([
        child("source", "apt_source"),
        {
            let mut reload = row("reload", "reload");
            reload["parameters"] = language.text("reload_parameters", "[name]").into();
            reload["description"] = language
                .text("reload_des", "Reload all enabled plugins.")
                .into();
            reload
        },
        apt,
    ]);
    rows
}

pub(super) fn handles(handler: &str) -> bool {
    matches!(handler, "apt" | "apt_source" | "reload")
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
        "apt.install" | "reload" => true,
        "apt.update" => args.len() <= 1,
        "apt.enable" | "apt.disable" | "apt.remove" | "apt.upload" | "apt.move" => args.len() == 1,
        "apt_source" => matches!(args.first(), Some(&"add" | &"del" | &"prefer")),
        "apt.setting" => true,
        _ => false,
    }
}

/// A synchronous file helper may have already staged the owner's choice when
/// the built-in chat handler arrives. Keep its undo token until activation.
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
                changes.push_local_for(change, name.clone());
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

/// Classify owner commands before catalog construction or media transfer.
/// A filename is only known after the checked Telegram reply is read; do not
/// imply that attachment validation has already completed.
fn command_notice(
    runtime: &Runtime,
    event: &Event,
    handler: &str,
    args: &[&str],
    has_child: bool,
) -> Option<super::progress::Notice> {
    use super::progress::Notice;
    match (handler, args) {
        ("apt.update", [] | [_]) => {
            Some(Notice::delayed("progress_apt_update", "Updating plugins…"))
        }
        ("apt.install", []) if has_child => {
            let host = crate::user_commands::Managed(runtime.transport.as_ref());
            pagermaid_user_commands::original_package_reply(event, &host)
                .ok()
                .filter(|v| *v)
                .map(|_| Notice::delayed("progress_apt_install", "Installing plugins…"))
        }
        ("apt.install", [_, ..]) => Some(Notice::delayed(
            "progress_apt_install",
            "Installing plugins…",
        )),
        ("apt.list", _)
        | ("apt.show" | "apt.search", [_])
        | ("apt.export", _)
        | ("apt.status", []) => Some(Notice::delayed(
            "progress_apt_read",
            "Reading plugin information…",
        )),
        ("apt_source", ["add", _] | ["add", _, "pyro" | "modify"] | ["del" | "prefer", _]) => Some(
            Notice::delayed("progress_apt_source", "Updating plugin sources…"),
        ),
        ("apt.enable" | "apt.disable" | "apt.remove", [_]) => Some(Notice::delayed(
            "progress_apt_change",
            "Applying plugin changes…",
        )),
        ("reload", [] | [_]) => Some(Notice::delayed("progress_reload", "Reloading plugins…")),
        _ => None,
    }
}

fn failure_notice<'a>(handler: &str, language: &'a Language) -> &'a str {
    let (key, fallback) = match handler {
        "reload" => ("reload_failed", "Could not reload the selected plugins."),
        "apt.update" => (
            "apt_update_source_failed",
            "Could not update the selected plugins from their installed sources.",
        ),
        "apt.install" | "apt.move" => (
            "apt_install_failed",
            "Could not install the selected plugin.",
        ),
        "apt.upload" => ("apt_upload_failed", "Could not share the selected plugin."),
        "apt.enable" | "apt.disable" => ("apt_state_failed", "Could not change the plugin state."),
        "apt.remove" => ("apt_remove_failed", "Could not remove the selected plugin."),
        "apt.setting" => (
            "apt_setting_failed",
            "Could not access the requested plugin setting.",
        ),
        "apt_source" => (
            "apt_source_failed",
            "Could not access the requested plugin source.",
        ),
        _ => ("apt_list_failed", "Could not read the plugin list."),
    };
    language.text(key, fallback)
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
    pub(super) async fn activate_packages(
        &self,
        changes: Changes,
        allow_repair: bool,
    ) -> Result<()> {
        self.activate_changes(
            changes,
            if allow_repair {
                super::Activation::Repair
            } else {
                super::Activation::Strict
            },
        )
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
                        .move_attachment(std::path::Path::new(selection), catalog.default_dialect())
                        .await?,
                ),
                "apt.remove" => {
                    let (lookup, legacy) = local_selector(selection);
                    let dir = self.root().join("plugins");
                    match packages::find(&dir, &lookup) {
                        Ok(package) => {
                            if historical_selector(selection) {
                                ensure!(
                                    !local_apt::is_managed(self.root(), &package.name)?,
                                    "installed package belongs to a different or conflicting source"
                                );
                            } else if let Some(change) =
                                remove_distribution(self.root(), &package, selection)?
                            {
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
            anyhow!(failure_notice(handler, &Language::default()).to_owned())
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
        let deliver = || async {
            let runtime = self.identity.upgrade().context("plugin runtime closed")?;
            let owned_event = event.clone();
            let owned_handler = handler.to_owned();
            let owned_args: Vec<String> = args.iter().map(|part| (*part).to_owned()).collect();
            let owned_prefix = prefix.to_owned();
            let owned_spelling = spelling.to_owned();
            let owned_state = state.clone();
            let prepare = async {
                if sensitive {
                    // Detach the mutation from the requesting packet's cancellation;
                    // keep its lock and undo token through the worker receipt.
                    tokio::spawn(async move {
                        let args = owned_args.iter().map(String::as_str).collect::<Vec<_>>();
                        runtime
                            .prepare_apt(
                                &owned_event,
                                &owned_handler,
                                &args,
                                has_child,
                                &owned_prefix,
                                &owned_spelling,
                                sensitive,
                                owned_state,
                            )
                            .await
                    })
                    .await
                    .context("plugin transaction task")?
                } else {
                    self.prepare_apt(
                        event,
                        handler,
                        args,
                        has_child,
                        prefix,
                        spelling,
                        sensitive,
                        state.clone(),
                    )
                    .await
                }
            };
            // The mutation lock has been released before delivering either a
            // bounded document snapshot or a reply to the pinned owner packet.
            let (prepared, _) = super::progress::run(
                self,
                event,
                attachment_owner,
                command_notice(self, event, handler, args, has_child),
                prepare,
            )
            .await;
            // A catalog or activation failure can occur before Apt is constructed.
            let failure_language = || async {
                let services = self.builtins.services().clone();
                tokio::task::spawn_blocking(move || services.language().unwrap_or_default())
                    .await
                    .unwrap_or_default()
            };
            let text = match prepared {
                Ok(None) => return Ok(()),
                Ok(Some(Reply::Text(text))) => text,
                Ok(Some(Reply::Document(file))) => {
                    match upload_document(self, event, &file.filename, &file.bytes).await {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            self.record(format!("apt upload: {error:#}"));
                            failure_notice(handler, &failure_language().await).into()
                        }
                    }
                }
                Err(error) => {
                    // Store diagnostic chains (potential paths or worker output)
                    // only in the local journal.
                    self.record(format!("{handler}: {error:#}"));
                    let language = failure_language().await;
                    match error.downcast_ref::<crate::package_exchange::PrivatePackageFile>() {
                        Some(refusal) => language.text("apt_private_file", &refusal.to_string()).into(),
                        None if error.is::<crate::catalog_admin::ActivationCommitted>() =>
                            language.text("apt_cleanup_failed", "Plugin change applied, but cleanup failed.").into(),
                        None if handler == "apt.update"
                            && error.is::<crate::catalog_admin::ActivationRestored>() =>
                        {
                            language.text("apt_update_rollback", "Plugin update rolled back after a load error. Previous plugin files were restored.").into()
                        }
                        None => failure_notice(handler, &language).into(),
                    }
                }
            };
            let action = event.formatted_response(text);
            let action = if handler == "apt_source" && matches!(args, [] | ["list"] | ["prefer", _])
            {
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
    async fn prepare_apt(
        &self,
        event: &Event,
        handler: &str,
        args: &[&str],
        has_child: bool,
        prefix: &str,
        spelling: &str,
        sensitive: bool,
        state: Option<std::sync::Arc<PacketState>>,
    ) -> Result<Option<Reply>> {
        let _lock = if sensitive {
            Some(self.reload_lock.lock().await)
        } else {
            None
        };
        let services = self.builtins.services().clone();
        if handler == "reload" {
            // Reload reads local plugins only. An invalid feed must not block it.
            let language = tokio::task::spawn_blocking(move || services.language()).await??;
            let reply = if args.len() > 1 {
                language.text("arg_error", "Invalid argument.").into()
            } else {
                self.publish_locked(super::Loading::HotReload).await?;
                reload_receipt(&language, &self.issues().await)
            };
            return Ok(Some(Reply::Text(reply)));
        }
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
            return Ok(Some(reply));
        }
        let staged = state
            .as_ref()
            .and_then(|s| s.file.lock().unwrap_or_else(|e| e.into_inner()).take());
        let text = match staged {
            Some(Staged::Removed(change)) => {
                let (name, changes) = change.into_changes();
                self.activate_packages(changes, true).await?;
                Some(apt.success("apt_remove_success", "Removed", &name))
            }
            Some(Staged::Moved(name)) => {
                Some(format!("{} {name}", apt.text("apt_installed", "Installed")).into())
            }
            None => apt.command(handler, args, has_child).await?,
        };
        Ok(text.map(Reply::Text))
    }
}

fn reload_receipt(language: &Language, issues: &[Value]) -> FormattedText {
    let failed = issues
        .iter()
        .filter_map(|issue| issue["plugin"].as_str())
        .collect::<Vec<_>>();
    if failed.is_empty() {
        language
            .text("reload_all_success", "Reloaded all plugins.")
            .into()
    } else {
        format!(
            "{}: {}",
            language.text("apt_plugin_failed", "Failed"),
            failed.join(", ")
        )
        .into()
    }
}

async fn upload_document(
    runtime: &Runtime,
    event: &Event,
    filename: &str,
    bytes: &[u8],
) -> Result<()> {
    pagermaid_user_commands::package_document_stem(filename)
        .context("invalid package document name")?;
    let language = runtime.builtins.services().language()?;
    runtime
        .transport
        .invoke(event.response(language.text("apt_uploading", "Uploading plugin…")))
        .await?;
    pagermaid_user_commands::send_titled_package_document(
        event,
        &crate::user_commands::Managed(runtime.transport.as_ref()),
        filename,
        bytes,
        language.text("apt_name", "RustMaid Plugins Manager"),
    )
    .await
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
    // All successful package mutations use the same title and result grammar.
    fn success(&self, key: &str, fallback: &str, names: &str) -> FormattedText {
        let mut text = self.heading();
        text.push(&format!("\n{}: {names}", self.text(key, fallback)));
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
                    .move_attachment(std::path::Path::new(file), self.catalog.default_dialect())
                    .await?;
                format!("{} {name}", self.text("apt_installed", "Installed")).into()
            }
            ("apt.update", []) => self.update_all().await?,
            ("apt.update", [name]) => self.install_locked(&[name], true).await?,
            ("apt.enable" | "apt.disable" | "apt.remove", [name]) => {
                self.change_local(name, handler).await?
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
                    "To install a standalone Python plugin, reply directly to its .py file with a new install command.",
                ).into())
            }
            result => result,
        }
    }

    async fn install_snapshot(&self, filename: &str, bytes: Vec<u8>) -> Result<FormattedText> {
        use crate::package_exchange;

        let root = self.runtime.root();
        let mut changes = Changes::default();
        let name = if let Some(name) = filename.strip_suffix(".py") {
            let host = crate::user_commands::Managed(self.runtime.transport.as_ref());
            if pagermaid_user_commands::original_package_reply(self.event, &host)? {
                // A direct owner reply selects the file itself, even when the
                // previous distribution is offline or has different contents.
                match packages::find(&root.join("plugins"), name) {
                    Ok(p) => ensure!(p.path.is_file(), "a different package kind owns this name"),
                    Err(error) if error.is::<packages::NotInstalled>() => (),
                    Err(error) => return Err(error),
                }
                if let Some(receipt) = local_apt::stage_detach_file(root, name)? {
                    changes.push_local_for(receipt, name.to_owned());
                }
                changes.push(self.catalog.install_attachment(name, bytes).await?);
            } else {
                // Captions and other selections still require an exact source match.
                let directory = root.to_owned();
                let file = filename.to_owned();
                let (offer, bytes) = tokio::task::spawn_blocking(move || {
                    let offer = package_exchange::match_local_document(&directory, &file, &bytes);
                    (offer, bytes)
                })
                .await?;
                if let Some(offer) = offer? {
                    available::Offer::Distribution(offer)
                        .stage(root, &self.catalog, false, &mut changes)
                        .await?;
                } else {
                    changes.push(
                        package_exchange::install_catalog_document(
                            root,
                            &self.catalog,
                            filename,
                            &bytes,
                        )
                        .await?,
                    );
                }
            }
            name.to_owned()
        } else {
            let offer = available::Offer::Distribution(
                package_exchange::match_archive_document(root, filename, &bytes).await?,
            );
            let name = offer.name().to_owned();
            offer
                .stage(root, &self.catalog, false, &mut changes)
                .await?;
            name
        };
        self.runtime.activate_package_update(changes).await?;
        Ok(self.success("apt_install_success", "Installed", &name))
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
            && names.len() == 1
            && pagermaid_catalog::check_install_selector(names[0]).is_err()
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
        let catalog = if update {
            let selectors = names
                .iter()
                .map(|name| local_selector(name).1)
                .collect::<Vec<_>>();
            let selectors = selectors.iter().map(String::as_str).collect::<Vec<_>>();
            let scoped = self.catalog.scope_updates(&selectors).await;
            if selectors.len() > 1 {
                scoped.prefetch_updates().await;
            }
            scoped
        } else {
            self.catalog.clone()
        };
        let mut changes = Changes::default();
        let mut installed = Vec::new();
        let mut failed = Vec::new();
        let mut current = Vec::new();
        for &selector in names {
            if !update && pagermaid_catalog::check_install_selector(selector).is_err() {
                failed.push(selector.to_owned());
                continue;
            }
            let name = available::bare_name(selector);
            let name = if packages::valid_name(name).is_ok() {
                name
            } else {
                "?"
            };
            match available::stage(
                self.runtime.root(),
                &catalog,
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
        let rejected = if !update && names.len() > 1 {
            let rejected = self.runtime.install_batch(changes).await?;
            installed.retain(|name| !rejected.iter().any(|item| item == *name));
            current.retain(|name| !rejected.iter().any(|item| item == *name));
            rejected
        } else {
            self.runtime.activate_package_update(changes).await?;
            Vec::new()
        };

        if !installed.is_empty() {
            let label = if update {
                self.text("apt_updated", "Updated")
            } else {
                self.text("apt_install_success", "Installed")
            };
            text.push(&format!("\n{label}: {}", installed.join(", ")));
        }
        if !rejected.is_empty() {
            text.push(&format!(
                "\n{}: {}",
                self.text("apt_plugin_failed", "Failed"),
                rejected.join(", ")
            ));
        }
        if !failed.is_empty() {
            text.push(&format!(
                "\n{} {}",
                self.text("apt_not_found", "Unavailable:"),
                failed.join(", ")
            ));
        }
        if update {
            // A successful update reports only the changes that were actually
            // activated. An entirely current batch has one short receipt.
            if installed.is_empty() && !current.is_empty() {
                text.push("\n");
                self.push_no_updates(&mut text);
            }
        } else if !current.is_empty() {
            // Keep the existing install receipt for already installed packages.
            text.push(&format!(
                "\n{} {}",
                self.text("apt_no_update", "Already current:"),
                current.join(", ")
            ));
        }
        Ok(text)
    }

    fn push_no_updates(&self, text: &mut FormattedText) {
        // Only the localized notice contains Markdown emphasis. Package names
        // and catalog descriptions are appended literally at their call sites.
        let mut rest = self.text(
            "apt_loading_from_online_but_nothing_need_to_update",
            "**No plugin updates available.**",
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

    async fn change_local(&self, selector: &str, handler: &str) -> Result<FormattedText> {
        let dir = self.runtime.root().join("plugins");
        let (lookup, legacy_selector) = local_selector(selector);
        let package = match packages::find(&dir, &lookup) {
            Ok(p) => p,
            Err(error) => {
                self.runtime.record(format!("apt: {selector}: {error:#}"));
                return Ok(self.not_installed().into());
            }
        };
        let name = &package.name;
        // A bare remove asks the publication transaction directly. It
        // validates the selected receipt, installed digest and conflicting
        // historical record once; no need to parse every other receipt first.
        let managed = (handler != "apt.remove" || historical_selector(selector))
            && local_apt::is_managed(self.runtime.root(), name)?;
        ensure!(
            !managed || !pagermaid_catalog::local_versions(self.runtime.root())?.contains_key(name),
            "conflicting installed sources"
        );
        let historical = package.path.is_file() && !managed;
        if !historical && historical_selector(selector) {
            return Ok(self.not_installed().into());
        }
        if handler == "apt.remove" {
            let distribution = if !historical_selector(selector) {
                remove_distribution(self.runtime.root(), &package, selector)?
            } else {
                None
            };
            let removal = if distribution.is_some() {
                distribution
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
            return Ok(self.success("apt_remove_success", "Removed", name));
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
        Ok(format!("{} {name} {label}", self.text("apt_plugin", "Plugin")).into())
    }

    async fn sources(&self, args: &[&str]) -> Result<FormattedText> {
        if args.is_empty() || args == ["list"] {
            let mut text = FormattedText::new();
            text.styled(
                TextStyle::Bold,
                self.text("apt_source_header", "Plugin sources"),
            );
            text.push("\n");
            for (index, url) in available::source_urls(&self.catalog)
                .into_iter()
                .enumerate()
            {
                let marker = if self.catalog.preferred_source() == Some(url.as_str()) {
                    "★ "
                } else {
                    ""
                };
                text.push(&format!("\n{}. {marker}", index + 1));
                text.styled(TextStyle::TextLink(url.clone()), &url);
            }
            text.push("\n\n");
            text.styled(
                TextStyle::Code,
                &format!(
                    "{} source prefer {}",
                    self.example(),
                    self.text("apt_source_prefer_usage", "<number | URL | default>")
                ),
            );
            return Ok(text);
        }
        if let ["prefer", selector] = args {
            let Ok(url) = available::preferred_url(&self.catalog, selector) else {
                return Ok(self
                    .text(
                        "apt_source_prefer_invalid",
                        "Select a source number or URL from the list.",
                    )
                    .into());
            };
            available::set_preferred_source(self.runtime.root(), url.as_deref()).await?;
            return Ok(match url {
                Some(url) => format!(
                    "{} {}",
                    self.text("apt_source_preferred", "Preferred source:"),
                    url
                )
                .into(),
                None => self
                    .text("apt_source_default", "Default source order restored.")
                    .into(),
            });
        }
        let (add, url, requested) = match args {
            ["add", url] => (true, *url, None),
            ["add", url, kind @ ("pyro" | "modify")] => (true, *url, Some(*kind)),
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
) -> Result<Option<Removal>> {
    ensure!(
        !historical_selector(selector),
        "installed package belongs to a different or conflicting source"
    );
    Ok(local_apt::stage_remove(root, &package.name)?
        .map(|change| Removal::Distribution(package.name.clone(), change)))
}

fn local_selector(selector: &str) -> (String, String) {
    match selector.split_once(':') {
        Some(("pyro" | "modify", name)) => (format!("legacy:{name}"), selector.to_owned()),
        Some(("legacy", name)) => (selector.to_owned(), name.to_owned()),
        _ => (selector.to_owned(), selector.to_owned()),
    }
}
