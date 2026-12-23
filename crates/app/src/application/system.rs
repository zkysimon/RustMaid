//! Owner commands tied to the triggering packet; workers never choose actions, paths or peers.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event, FormattedText, TextStyle};
use pagermaid_services::{
    diagnostics,
    restart::{Receipt, Target},
};
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify, OnceCell};

use super::Runtime;
use crate::{contract::MANAGEMENT, transport::Transport};

fn is_diagnostic(handler: &str) -> bool {
    matches!(handler, "sh" | "eval")
}

pub(super) fn handles(handler: &str) -> bool {
    matches!(handler, "restart" | "send_log") || is_diagnostic(handler)
}

pub(super) fn validate_worker_request(method: &str, action: &Action) -> Result<()> {
    ensure!(
        action.extra["params"] == json!({"arguments":""}),
        "system commands do not accept worker parameters"
    );
    if is_diagnostic(method) {
        ensure!(
            action.chat_id == 0
                && action.message_id.is_none()
                && action.text.is_empty()
                && action
                    .extra
                    .as_object()
                    .is_some_and(|fields| fields.len() == 3),
            "diagnostics only accept the active packet and command name"
        );
    }
    Ok(())
}

pub(super) fn registrations(language: &pagermaid_services::i18n::Catalog) -> [Value; 4] {
    [
        ("restart", "Restart RustMaid", None),
        ("send_log", "Send filtered runtime logs to your Saved Messages.", None),
        ("sh", "Show the version or echo literal text in Saved Messages.", Some("version | echo <text>")),
        ("eval", "Calculate a bounded literal or arithmetic expression in Saved Messages.", Some("<expression>")),
    ].map(|(name, fallback, usage)| {
        let mut row = json!({
            "plugin": MANAGEMENT, "handler": name, "dialect":"pm", "command":name,
            "kind": if is_diagnostic(name) { "message" } else { "messages" },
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
    diagnostic_edit: Mutex<Option<std::result::Result<(), &'static str>>>,
    restart: OnceLock<Arc<Notify>>,
}

impl PacketState {
    async fn edit_diagnostic(&self, owner: &Owner<'_>, edit: Action) -> Result<()> {
        let mut outcome = self.diagnostic_edit.lock().await;
        if let Some(result) = *outcome {
            return result.map_err(anyhow::Error::msg);
        }
        // A cancelled future or a lost acknowledgement may already have edited Telegram.
        // Remember that attempt before awaiting it so the same packet cannot issue it twice.
        *outcome = Some(Err("diagnostic edit was interrupted"));
        let result = owner
            .edit(edit)
            .await
            .map_err(|_| "diagnostic edit was not confirmed");
        *outcome = Some(result);
        result.map_err(anyhow::Error::msg)
    }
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

struct Owner<'a> {
    id: i64,
    transport: &'a dyn Transport,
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
    fn not_modified(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<pagermaid_telegram::TransportError>()
            .and_then(|e| e.rpc_error())
            .is_some_and(|r| r.name == "MESSAGE_NOT_MODIFIED")
    }

    async fn edit(&self, action: Action) -> Result<()> {
        match self.transport.invoke_as_owner(self.id, action).await {
            Err(error) if Self::not_modified(&error) => Ok(()),
            result => result.map(|_| ()),
        }
    }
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
        let diagnostic = is_diagnostic(method);
        if diagnostic {
            ensure!(
                pagermaid_user_commands::original_saved_diagnostic(&event, owner.id),
                "diagnostics require the owner's original message in Saved Messages"
            );
        }
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        let matched = if rules.ignored {
            None
        } else {
            generation.routes.plan(&event, &rules)?.find(|call| {
                call.registration.plugin == MANAGEMENT
                    && call.registration.handler == method
                    && (diagnostic || call.arguments.trim().is_empty())
            })
        };
        if diagnostic {
            let command = matched.context("diagnostics require their own enabled owner command")?;
            let output = if method == "sh" {
                diagnostics::shell(&command.arguments)?
            } else {
                diagnostics::calculate(&command.arguments)?
            };
            // Telegram cannot edit to empty text. Show an empty literal explicitly.
            let text = if output.trim().is_empty() {
                "''".to_owned()
            } else {
                output
            };
            let mut formatted = FormattedText::new();
            let style = if text.contains('\n') {
                TextStyle::Pre(String::new())
            } else {
                TextStyle::Code
            };
            formatted.styled(style, &text);
            return state
                .edit_diagnostic(&owner, event.formatted_response(formatted))
                .await;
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
                        let entries = pagermaid_web::instance_log_tail(self.root(), 0).await?;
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
