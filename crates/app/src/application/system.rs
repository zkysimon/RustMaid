//! Owner commands tied to the triggering packet; workers never choose actions, paths or peers.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event, FormattedText, TextStyle};
use pagermaid_services::restart::{Receipt, Target};
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify, OnceCell};

use super::Runtime;
use crate::{contract::MANAGEMENT, transport::Transport};

fn is_execution(handler: &str) -> bool {
    matches!(handler, "sh" | "eval")
}

pub(super) fn handles(handler: &str) -> bool {
    matches!(handler, "restart" | "send_log") || is_execution(handler)
}

pub(super) fn validate_worker_request(method: &str, action: &Action) -> Result<()> {
    ensure!(
        action.extra["params"] == json!({"arguments":""}),
        "system commands do not accept worker parameters"
    );
    if is_execution(method) {
        ensure!(
            action.chat_id == 0
                && action.message_id.is_none()
                && action.text.is_empty()
                && action
                    .extra
                    .as_object()
                    .is_some_and(|fields| fields.len() == 3),
            "commands only accept the active packet and command name"
        );
    }
    Ok(())
}

pub(super) fn registrations(language: &pagermaid_services::i18n::Catalog) -> [Value; 4] {
    [
        ("restart", "Restart RustMaid", None),
        ("send_log", "Send filtered runtime logs to your Saved Messages.", None),
        ("sh", "Run a shell command in Saved Messages.", Some("<command>")),
        ("eval", "Run Python in Saved Messages.", Some("<code>")),
    ].map(|(name, fallback, usage)| {
        let mut row = json!({
            "plugin": MANAGEMENT, "handler": name, "dialect":"pm", "command":name,
            "kind": if is_execution(name) { "message" } else { "messages" },
            "sudo":false, "need_admin":true, "builtin":true,
            "permission":format!("system.{name}"), "description":language.text(&format!("{name}_des"), fallback)
        });
        if let Some(usage) = usage {
            row["parameters"] = language.text(&format!("{name}_parameters"), usage).into();
        }
        row
    })
}

#[derive(Default)]
pub(super) struct PacketState {
    accepted: OnceCell<()>,
    send_log_outcome: Mutex<Option<std::result::Result<(), &'static str>>>,
    execution: Mutex<Option<std::result::Result<(), &'static str>>>,
    restart: OnceLock<Arc<Notify>>,
}

impl Drop for PacketState {
    fn drop(&mut self) {
        // The delivery and each in-flight system RPC hold an Arc. Both have
        // released the packet before an accepted restart can close the worker.
        if let Some(notify) = self.restart.get() {
            notify.notify_one();
        }
    }
}

pub(super) struct Owner<'a> {
    pub(super) id: i64,
    pub(super) transport: &'a dyn Transport,
}

#[async_trait]
impl pagermaid_user_commands::Host for Owner<'_> {
    async fn invoke(&self, action: Action) -> Result<Value> {
        if action.op == "edit" {
            self.edit(action).await?;
            return Ok(Value::Null);
        }
        self.transport.invoke_as_owner(self.id, action).await
    }
}

impl Owner<'_> {
    async fn output(&self, event: &Event, text: &str) -> Result<()> {
        let text = text.trim_end();
        if text.encode_utf16().count() > 4096 {
            return pagermaid_user_commands::send_command_output(event, self, text).await;
        }
        let mut formatted = FormattedText::new();
        let style = if text.contains('\n') {
            TextStyle::Pre(String::new())
        } else {
            TextStyle::Code
        };
        formatted.styled(style, if text.is_empty() { "''" } else { text });
        self.edit(event.formatted_response(formatted).no_link_preview())
            .await
    }

    fn not_modified(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<pagermaid_telegram::TransportError>()
            .and_then(|e| e.rpc_error())
            .is_some_and(|r| r.name == "MESSAGE_NOT_MODIFIED")
    }

    pub(super) async fn edit(&self, action: Action) -> Result<()> {
        match self.transport.invoke_as_owner(self.id, action).await {
            Err(error) if Self::not_modified(&error) => Ok(()),
            result => result.map(|_| ()),
        }
    }
}

// Combine stdout and stderr in command order. Keep draining after the
// Telegram document limit so a verbose child can still finish.
async fn shell(root: &std::path::Path, code: &str) -> Result<String> {
    use std::io::Read;
    use tokio::process::Command;
    if matches!(
        code.trim_end(),
        "version" | "rustmaid --version" | "pagermaid --version"
    ) {
        return Ok(format!("RustMaid {}", pagermaid_model::VERSION));
    }
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd.exe");
        command.raw_arg(format!(r#"/D /S /C "{code}""#));
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let shell = std::env::var_os("SHELL")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                if std::path::Path::new("/bin/bash").is_file() {
                    "/bin/bash".into()
                } else {
                    "/bin/sh".into()
                }
            });
        let mut command = Command::new(shell);
        command.arg("-c").arg(code);
        command
    };
    let (mut reader, writer) = std::io::pipe()?;
    let mut child = command
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .kill_on_drop(true)
        .spawn()?;
    drop(command);
    let output = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        const LIMIT: usize = 16 * 1024 * 1024;
        const TRUNCATED: &str = "\n[output truncated]";
        let mut bytes = Vec::new();
        reader.by_ref().take(LIMIT as u64).read_to_end(&mut bytes)?;
        let discarded = std::io::copy(&mut reader, &mut std::io::sink())?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if discarded != 0 || text.len() > LIMIT {
            text.truncate(text.floor_char_boundary(LIMIT - TRUNCATED.len()));
            text.push_str(TRUNCATED);
        }
        Ok(text)
    });
    let status = child.wait().await?;
    let text = output.await??;
    Ok(if text.trim().is_empty() {
        status.to_string()
    } else {
        text
    })
}

pub(super) fn owner(event: &Event) -> Result<i64> {
    let account = event.raw.as_ref().and_then(|r| r["self_id"].as_i64());
    ensure!(
        pagermaid_services::accepts_builtin_event(event)
            && event.outgoing
            && event.sender_id > 0
            && Some(event.sender_id) == account
            && !event.raw.as_ref().is_some_and(|r| r["post"] == true)
            && event.chat_id != 0
            && event.id > 0,
        "system commands require the current account owner's message"
    );
    Ok(event.sender_id)
}

impl Runtime {
    async fn evaluate(
        &self,
        extensions: &crate::extensions::Extensions,
        event: &Event,
        packet_id: u64,
        code: &str,
        owner: i64,
    ) -> Result<String> {
        if let Some(worker) = extensions.python() {
            return Ok(worker.evaluate(event, packet_id, code).await?);
        }
        // No plugins installed: start the bundled SDK on demand for this command.
        let program = self.instance.worker(self.explicit_worker.as_deref())?;
        let account = self.transport.clone();
        let worker =
            pagermaid_legacy_client::LegacyClient::start(program, self.root(), move |action| {
                let account = account.clone();
                async move {
                    account
                        .invoke_as_owner(owner, action)
                        .await
                        .map_err(|err| err.to_string())
                }
            })
            .await?;
        let result = worker.evaluate(event, packet_id, code).await;
        worker.shutdown().await?;
        Ok(result?)
    }

    pub(super) async fn run_system(
        &self,
        packet_id: u64,
        method: &str,
        worker: Option<&Arc<Mutex<()>>>,
    ) -> Result<()> {
        ensure!(handles(method), "unknown system command");
        let ((event, generation), state) = self.deliveries.system(packet_id)?;
        ensure!(
            worker.is_none_or(|w| Arc::ptr_eq(w, &generation.worker_updates)),
            "system command belongs to another worker"
        );
        let owner = Owner {
            id: owner(&event)?,
            transport: self.transport.as_ref(),
        };
        let execution = is_execution(method);
        if execution {
            ensure!(
                pagermaid_user_commands::original_saved_execution(&event, owner.id),
                "commands require the owner's original message in Saved Messages"
            );
        }
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        let matched = if rules.ignored {
            None
        } else {
            generation.routes.plan(&event, &rules)?.find(|call| {
                call.registration.plugin == MANAGEMENT
                    && call.registration.handler == method
                    && (execution || call.arguments.trim().is_empty())
            })
        };
        if execution {
            let command = matched.context("commands require their own enabled owner command")?;
            self.transport.verify_command_owner(owner.id)?;
            let mut outcome = state.execution.lock().await;
            if let Some(previous) = *outcome {
                return previous.map_err(anyhow::Error::msg);
            }
            // Reserve before starting a process. A cancelled callback or lost reply
            // must not repeat the command through the other dispatch path.
            *outcome = Some(Err("command interrupted"));
            let code = command.arguments.trim_start();
            let output = if code.is_empty() {
                Ok(self
                    .builtins
                    .services()
                    .language()?
                    .text("arg_error", "Invalid argument.")
                    .to_owned())
            } else if method == "sh" {
                shell(self.root(), code).await
            } else {
                self.evaluate(&generation.extensions, &event, packet_id, code, owner.id)
                    .await
            };
            let text = output.unwrap_or_else(|err| format!("{err:#}"));
            let result = owner.output(&event, &text).await;
            *outcome = Some(
                result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|_| "command reply failed"),
            );
            return result;
        }
        ensure!(
            matched.is_some(),
            "this system action requires its own owner command with no arguments"
        );
        // Log export uses the original verified Saved Messages command and
        // owner-bound transport. Reserve it before any edit or upload so a
        // dropped acknowledgement cannot duplicate progress or the export.
        if method == "send_log" {
            let chat = pagermaid_user_commands::LogChat::from_command(&event, &owner)?;
            let mut outcome = state.send_log_outcome.lock().await;
            if let Some(previous) = *outcome {
                return previous.map_err(anyhow::Error::msg);
            }
            *outcome = Some(Err("log export was interrupted"));
            let settings = self.builtins.services().clone();
            let result = async {
                let language = tokio::task::spawn_blocking(move || settings.language()).await??;
                let (result, attempted) = super::progress::run(
                    self,
                    &event,
                    Some(owner.id),
                    (!event
                        .raw
                        .as_ref()
                        .is_some_and(|raw| raw["rich_editable"] == false))
                    .then_some(super::progress::Notice::delayed(
                        "send_log_progress",
                        "Preparing the filtered log file…",
                    )),
                    async {
                        let entries = pagermaid_web::instance_log_export(self.root()).await?;
                        chat.prepare(&entries, &language).await
                    },
                )
                .await;
                // Preparation cannot edit, send or delete the command while
                // the delayed edit is still pending. A failed preparation
                // cannot have published a visible file, so its failure
                // notice is safe. A lost final-send acknowledgement is
                // different: do not overwrite a possible no-log edit or
                // issue a second upload when the first outcome is uncertain.
                match result {
                    Ok(prepared) => prepared.finish().await,
                    Err(error) => {
                        if attempted {
                            let _ = owner
                                .edit(event.response(language.text(
                                    "send_log_failed",
                                    "Could not prepare the filtered log file.",
                                )))
                                .await;
                        }
                        Err(error)
                    }
                }
            }
            .await;
            *outcome = Some(result.as_ref().map(|_| ()).map_err(|_| "log export failed"));
            return result;
        }
        state
            .accepted
            .get_or_try_init(|| async {
                let db = self.builtins.services().clone();
                let settings = db.clone();
                let language = tokio::task::spawn_blocking(move || settings.language()).await??;
                if method == "restart" {
                    ensure!(
                        self.journal.is_some(),
                        "restart requires a running account service"
                    );
                    let _serial = self.restart_notice.lock().await;
                    let target = Target::new(Some(owner.id), event.chat_id, event.id.try_into()?)?;
                    let caption = event
                        .raw
                        .as_ref()
                        .is_some_and(|raw| raw["rich_editable"] == false);
                    let notice = pagermaid_services::restart::fit_notice(
                        language.text("restart_log", "RustMaid restarts."),
                        caption,
                    )
                    .to_owned();
                    let complete = language
                        .text("restart_complete_native", "RustMaid has been restarted.")
                        .to_owned();
                    let saved = tokio::task::spawn_blocking(move || {
                        db.remember_restart(&target, Some(&notice), &complete)
                    })
                    .await??;
                    if let Some(saved) = saved {
                        owner
                            .edit(event.response(saved.notice.context("missing restart notice")?))
                            .await?;
                        // Once Telegram acknowledged the notice, schedule the restart
                        // even if cancellation interrupts the durable replay bookkeeping.
                        let _ = state.restart.set(self.restart_request.clone());
                        let db = self.builtins.services().clone();
                        tokio::task::spawn_blocking(move || db.accept_restart(&saved.target))
                            .await??;
                    }
                    return Ok(());
                }
                unreachable!("validated system command")
            })
            .await
            .map(|_| ())
    }

    pub(crate) async fn pending_restarts(&self, account: i64) -> Result<Vec<Receipt>> {
        let has_worker = self.generation().await?.extensions.has_live_worker();
        let db = self.builtins.services().clone();
        tokio::task::spawn_blocking(move || {
            let mut rows = db.startup_restart_receipts(account)?;
            if !has_worker && db.has_sdk_restart_receipts()? {
                let language = db.language()?;
                // Match the SDK's suffix when recovering its old exit_msg marker.
                rows.extend(db.sdk_restart_receipts(
                    account,
                    language.text("restart_complete", "PagerMaid has been restarted."),
                )?);
            }
            Ok(rows)
        })
        .await?
    }

    async fn complete_restart(&self, account: i64, row: &Receipt) -> Result<()> {
        let target = &row.target;
        ensure!(
            target.account.is_none_or(|id| id == account),
            "restart receipt belongs to another account"
        );
        let owner = Owner {
            id: account,
            transport: self.transport.as_ref(),
        };
        pagermaid_user_commands::complete_restart_receipt(
            account,
            row,
            &owner,
            Owner::not_modified,
        )
        .await?;
        let db = self.builtins.services().clone();
        let target = target.clone();
        let native = row.notice.is_some();
        tokio::task::spawn_blocking(move || db.confirm_restart(&target, native)).await?
    }

    pub(crate) async fn complete_restarts(
        &self,
        account: i64,
        mut pending: Vec<Receipt>,
    ) -> Result<()> {
        // Only the snapshot from before dispatch belongs to this startup. A newly
        // accepted command must receive its completion in the next account cycle.
        let mut delay = Duration::from_secs(5);
        while !pending.is_empty() {
            let mut retry = Vec::new();
            for receipt in pending {
                if self.complete_restart(account, &receipt).await.is_err() {
                    retry.push(receipt);
                }
            }
            pending = retry;
            if !pending.is_empty() {
                self.record("Restart confirmation is pending");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(300));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
