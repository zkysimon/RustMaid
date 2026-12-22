//! Owner commands tied to the triggering packet; workers never choose actions, paths or peers.
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use pagermaid_services::{
    restart::{Receipt, Target},
    Services,
};
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify, OnceCell};

use super::Runtime;
use crate::{contract::MANAGEMENT, transport::Transport};

pub(super) fn handles(handler: &str) -> bool {
    matches!(handler, "restart" | "send_log")
}

pub(super) async fn registrations(db: Services) -> Result<[Value; 2]> {
    let language = tokio::task::spawn_blocking(move || db.language()).await??;
    Ok([("restart", "Restart RustMaid"), ("send_log", "Send the log file to the specified user.")].map(|(name, fallback)| json!({
        "plugin": MANAGEMENT, "handler": name, "dialect":"pm", "command":name,
        "kind":"messages", "sudo":false, "need_admin":true, "builtin":true,
        "permission":format!("system.{name}"), "description":language.text(&format!("{name}_des"), fallback)
    })))
}

#[derive(Default)]
pub(super) struct PacketState {
    accepted: OnceCell<()>,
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
    async fn edit(&self, action: Action) -> Result<()> {
        match self.transport.invoke_as_owner(self.id, action).await {
            Err(e)
                if e.downcast_ref::<pagermaid_telegram::TransportError>()
                    .and_then(|e| e.rpc_error())
                    .is_some_and(|r| r.name == "MESSAGE_NOT_MODIFIED") =>
            {
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }
}

fn owner(event: &Event) -> Result<i64> {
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
        let ((event, generation), state) = self.deliveries.system(packet_id)?;
        ensure!(
            worker.is_none_or(|w| Arc::ptr_eq(w, &generation.worker_updates)),
            "system command belongs to another worker"
        );
        let owner = Owner {
            id: owner(&event)?,
            transport: self.transport.as_ref(),
        };
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        ensure!(
            !rules.ignored
                && generation
                    .routes
                    .plan(&event, &rules)?
                    .any(|call| call.registration.plugin == MANAGEMENT
                        && call.registration.handler == method
                        && call.arguments.trim().is_empty()),
            "this system action requires its own owner command with no arguments"
        );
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
                    let notice = language
                        .text("restart_log", "RustMaid restarts.")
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
                let setting = tokio::task::spawn_blocking(move || {
                    pagermaid_user_commands::local_operation(
                        &db,
                        &Action {
                            op: "account.log_settings".into(),
                            chat_id: 0,
                            message_id: None,
                            text: String::new(),
                            extra: Value::Null,
                        },
                    )
                })
                .await??;
                let chat = pagermaid_user_commands::LogChat::from_command(
                    &event,
                    &owner,
                    setting.as_str(),
                )
                .await?;
                let entries = pagermaid_web::instance_log_tail(self.root(), 0).await?;
                chat.send(&entries, &language).await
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
        if let Some(notice) = &row.notice {
            let text = row
                .completed_body(notice, false)
                .unwrap_or_else(|| notice.clone());
            owner
                .edit(Action {
                    op: "edit".into(),
                    chat_id: target.cid,
                    message_id: Some(target.mid.into()),
                    text,
                    extra: Value::Null,
                })
                .await?;
        } else {
            pagermaid_user_commands::complete_saved_restart(account, row, &owner).await?;
        }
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
