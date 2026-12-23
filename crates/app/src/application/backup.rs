//! Parent-owned chat backups. A receipt binds an archive to the owner and the
//! exact message edited on successful creation during this account cycle.
#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_backup::command::{Receipt, Verified};
use pagermaid_model::{Action, Event};
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify};

use super::Runtime;
use crate::{contract::MANAGEMENT, transport::Transport};

const SUCCESS: &str = "Local backup saved as pagermaid_backup.tar.gz. Reply to this receipt with the recovery command during this service run to restore it.";
const OFFLINE: &str = "Recovery requires this instance's latest verified local backup and its original receipt in this conversation. For another archive, stop the service and use rustmaid --root <instance> restore <archive>.";

pub(super) fn handles(name: &str) -> bool {
    matches!(name, "backup" | "recovery")
}

pub(super) fn registrations() -> [Value; 2] {
    [
        ("backup", "Save this instance's data and plugins to a private local archive."),
        ("recovery", "Reply to this instance's local backup receipt to restore and restart."),
    ].map(|(name, description)| json!({
        "plugin": MANAGEMENT, "handler":name, "dialect":"pm", "command":name, "kind":"message",
        "sudo":false, "builtin":true, "need_admin": name == "recovery", "description":description
    }))
}

#[derive(Default)]
pub(super) struct State {
    latest: Option<(Origin, Receipt)>,
    pending: Option<Restore>,
}

#[derive(PartialEq, Eq)]
struct Origin {
    owner: i64,
    chat: i64,
    topic: Option<i64>,
    message: i64,
}

impl Origin {
    fn from_event(event: &Event) -> Result<Self> {
        let origin = Self {
            owner: event.sender_id,
            chat: event.chat_id,
            topic: event.topic_id,
            message: event.id,
        };
        ensure!(
            event.outgoing
                && origin.owner > 0
                && origin.chat != 0
                && origin.message > 0
                && event.kind == "message"
                && pagermaid_services::accepts_builtin_event(event)
                && event.raw.as_ref().and_then(|r| r["self_id"].as_i64()) == Some(origin.owner),
            "only an original account owner command can manage backups"
        );
        Ok(origin)
    }

    fn same_conversation(&self, other: &Self) -> bool {
        self.owner == other.owner && self.chat == other.chat && self.topic == other.topic
    }
}

pub(crate) struct Restore {
    pub(crate) owner: i64,
    pub(crate) archive: Verified,
    pub(crate) notice: Action,
}

// Both the imported coroutine and the ordinary route await this one result.
// Mark cancellation before the first await that can produce side effects.
#[derive(Default)]
pub(super) struct Packet {
    outcome: Mutex<Option<std::result::Result<(), String>>>,
    restart: OnceLock<Arc<Notify>>,
}

impl Drop for Packet {
    fn drop(&mut self) {
        // The delivery and its worker RPCs have released the packet. An SDK
        // coroutine can receive its acknowledgement before its worker stops.
        if let Some(signal) = self.restart.get() {
            signal.notify_one();
        }
    }
}

struct Owner<'a> {
    transport: &'a dyn Transport,
    id: i64,
}

#[async_trait]
impl pagermaid_user_commands::Host for Owner<'_> {
    async fn invoke(&self, action: Action) -> Result<Value> {
        self.transport.invoke_as_owner(self.id, action).await
    }
}

impl Owner<'_> {
    async fn edit(&self, event: &Event, text: &str) -> Result<()> {
        self.transport
            .invoke_as_owner(self.id, event.response(text))
            .await?;
        Ok(())
    }

    async fn reject(&self, event: &Event, explanation: &str) -> Result<()> {
        self.edit(event, explanation).await?;
        bail!("{explanation}")
    }
}

impl Runtime {
    pub(crate) async fn take_restore(&self) -> Option<Restore> {
        self.backup.lock().await.pending.take()
    }

    pub(super) async fn run_backup(
        &self,
        id: u64,
        handler: &str,
        worker: Option<&Arc<Mutex<()>>>,
    ) -> Result<()> {
        let ((event, generation), packet) = self.deliveries.backup(id)?;
        ensure!(
            worker.is_none_or(|w| Arc::ptr_eq(w, &generation.worker_updates)),
            "backup command belongs to another worker"
        );
        let origin = Origin::from_event(&event)?;
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        ensure!(!rules.ignored, "backup command ignored in this chat");
        let call = generation
            .routes
            .plan(&event, &rules)?
            .find(|c| c.registration.plugin == MANAGEMENT && c.registration.handler == handler)
            .context("this backup operation requires its own owner command")?;

        let mut outcome = packet.outcome.lock().await;
        if let Some(previous) = &*outcome {
            return previous.clone().map_err(|e| anyhow!(e));
        }
        *outcome = Some(Err("the previous backup command was interrupted".into()));
        let result = self
            .archive_command(&event, origin, handler, &call.arguments)
            .await;
        if result.is_ok() && handler == "recovery" {
            let _ = packet.restart.set(self.restart_request.clone());
        }
        *outcome = Some(result.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
        result
    }

    async fn archive_command(
        &self,
        event: &Event,
        origin: Origin,
        handler: &str,
        args: &str,
    ) -> Result<()> {
        let owner = Owner {
            transport: self.transport.as_ref(),
            id: origin.owner,
        };
        let mut state = self.backup.lock().await;
        let latest = state
            .latest
            .as_ref()
            .filter(|(old, _)| old.same_conversation(&origin));
        let receipt = latest
            .filter(|_| handler == "recovery")
            .map(|(old, _)| (old.message, SUCCESS));
        let confirmed =
            pagermaid_user_commands::confirm_backup_command(event, &owner, receipt).await?;
        if !args.trim().is_empty() {
            return owner
                .reject(
                    event,
                    "Backup commands take no path, destination or arguments.",
                )
                .await;
        }
        ensure!(
            !*self.stop_web.borrow() && state.pending.is_none(),
            "instance is stopping for recovery"
        );
        if handler == "backup" {
            let Ok(_packages) = self.reload_lock.try_lock() else {
                return owner
                    .reject(
                        event,
                        "The plugin manager is busy. Retry the backup when it finishes.",
                    )
                    .await;
            };
            owner.edit(event, "Creating a local backup.").await?;
            let instance = self.instance.clone();
            let result = tokio::task::spawn_blocking(move || {
                pagermaid_backup::command::create(&instance.root, &std::env::current_exe()?)
            })
            .await?;
            let receipt = match result {
                Ok(receipt) => receipt,
                Err(error) => {
                    owner
                        .edit(
                            event,
                            "Could not create the local backup. Check the service log.",
                        )
                        .await?;
                    return Err(error.context("create owner backup"));
                }
            };
            state.latest = None;
            owner.edit(event, SUCCESS).await?;
            state.latest = Some((origin, receipt));
            return Ok(());
        }
        ensure!(handler == "recovery", "unknown backup operation");
        if self.journal.is_none() {
            return owner.reject(event, "Live recovery requires the running account supervisor. Stop the service and use rustmaid --root <instance> restore <archive>.").await;
        }
        let Some((_, receipt)) = latest.filter(|_| confirmed) else {
            return owner.reject(event, OFFLINE).await;
        };
        let receipt = receipt.clone();
        // The original receipt and owner checks have already succeeded.
        let archive = verify_recovery(self, event, &owner, async {
            tokio::task::spawn_blocking(move || receipt.verify()).await?
        })
        .await?;
        state.pending = Some(Restore {
            owner: origin.owner,
            archive,
            notice: event.response("Local backup restored. RustMaid restarted."),
        });
        Ok(())
    }
}

// The operation verifies the private archive without producing any Telegram
// effects. Wait for any delayed progress edit before the final receipt.
async fn verify_recovery(
    runtime: &Runtime,
    event: &Event,
    owner: &Owner<'_>,
    operation: impl std::future::Future<Output = Result<Verified>>,
) -> Result<Verified> {
    let (verified, _) = super::progress::run(
        runtime,
        event,
        Some(owner.id),
        Some(super::progress::Notice::delayed(
            "recovery_verify_progress",
            "Verifying the local backup…",
        )),
        operation,
    )
    .await;
    match verified {
        Ok(archive) => {
            owner.edit(event,
                "Backup verified. Stopping the account, plugins and Web console before recovery."
            ).await?;
            Ok(archive)
        }
        Err(error) => {
            owner.edit(event, OFFLINE).await?;
            Err(error.context("verify the original local backup"))
        }
    }
}
