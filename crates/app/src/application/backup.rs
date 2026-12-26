//! Parent-owned chat backups. A receipt binds an archive to the owner and the
//! exact message edited on successful creation during this account cycle.
#[cfg(test)]
mod tests;

use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, bail, ensure, Context, Result};
#[cfg(test)]
use async_trait::async_trait;
use pagermaid_backup::command::{Receipt, Verified, FILENAME};
use pagermaid_model::{Action, Event};
use pagermaid_services::i18n::Catalog;
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify};

use super::{system::Owner, Runtime};
use crate::contract::MANAGEMENT;
#[cfg(test)]
use crate::transport::Transport;

const SUCCESS: &str = "Local backup saved as pagermaid_backup.tar.gz. Reply to this receipt with the recovery command during this service run to restore it.";
const OFFLINE: &str =
    "Reply to the local receipt or to your own pagermaid_backup.tar.gz in Saved Messages.";

pub(super) fn handles(name: &str) -> bool {
    matches!(name, "backup" | "recovery")
}

pub(super) fn registrations(language: &Catalog) -> [Value; 2] {
    [
        (
            "backup",
            "Save a local backup. Use backup file in Saved Messages to receive a copy.",
        ),
        (
            "recovery",
            "Reply to the latest local backup receipt or your own backup file in Saved Messages.",
        ),
    ]
    .map(|(name, description)| {
        json!({
            "plugin": MANAGEMENT, "handler":name, "dialect":"pm", "command":name, "kind":"message",
            "sudo":false, "builtin":true, "need_admin": name == "recovery",
            "description":language.text(&format!("{name}_des"), description)
        })
    })
}

#[derive(Default)]
pub(super) struct State {
    // Verify exactly what was sent, even after a language switch or a custom catalog edit.
    latest: Option<(Origin, Receipt, String)>,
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
        ensure!(event.kind == "message", "expected a new backup command");
        Ok(Self {
            owner: super::system::owner(event)?,
            chat: event.chat_id,
            topic: event.topic_id,
            message: event.id,
        })
    }

    fn same_conversation(&self, other: &Self) -> bool {
        self.owner == other.owner && self.chat == other.chat && self.topic == other.topic
    }
}

pub(crate) struct Restore {
    pub(crate) owner: i64,
    pub(crate) archive: Verified,
    pub(crate) notice: Action,
    pub(crate) failure: String,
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

impl Owner<'_> {
    async fn edit_receipt(&self, event: &Event, text: &str) -> Result<()> {
        self.edit(event.response(text)).await
    }

    async fn reject(&self, event: &Event, explanation: &str) -> Result<()> {
        self.edit_receipt(event, explanation).await?;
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
        let settings = self.builtins.services().clone();
        let language = tokio::task::spawn_blocking(move || settings.language()).await??;
        let owner = Owner {
            transport: self.transport.as_ref(),
            id: origin.owner,
        };
        let mut state = self.backup.lock().await;
        let latest = state
            .latest
            .as_ref()
            .filter(|(old, ..)| old.same_conversation(&origin));
        let receipt = latest
            .filter(|_| handler == "recovery")
            .map(|(old, _, text)| (old.message, text.as_str()));
        let confirmed =
            pagermaid_user_commands::confirm_backup_command(event, &owner, receipt).await?;
        let export = handler == "backup"
            && args.trim() == "file"
            && pagermaid_user_commands::original_saved_text(event, owner.id);
        if !args.trim().is_empty() && !export {
            return owner
                .reject(
                    event,
                    language.text(
                        "backup_no_args",
                        "Use backup or recovery. In Saved Messages, backup file also sends the archive.",
                    ),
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
                        language.text(
                            "backup_busy",
                            "The plugin manager is busy. Retry the backup when it finishes.",
                        ),
                    )
                    .await;
            };
            owner
                .edit_receipt(
                    event,
                    language.text("backup_process", "Creating a local backup."),
                )
                .await?;
            let instance = self.instance.clone();
            let result = tokio::task::spawn_blocking(move || {
                pagermaid_backup::command::create(&instance.root, &std::env::current_exe()?)
            })
            .await?;
            let receipt = match result {
                Ok(receipt) => receipt,
                Err(error) => {
                    owner
                        .edit_receipt(
                            event,
                            language.text(
                                "backup_failed",
                                "Could not create the local backup. Check the service log.",
                            ),
                        )
                        .await?;
                    return Err(error.context("create owner backup"));
                }
            };
            drop(_packages);
            state.latest = None;
            let mut text = language.text("backup_receipt", SUCCESS).to_owned();
            if export {
                let snapshot = receipt.clone();
                let upload = async {
                    let bytes = tokio::task::spawn_blocking(move || snapshot.document()).await??;
                    pagermaid_user_commands::send_backup_document(event, &owner, FILENAME, &bytes)
                        .await
                }
                .await;
                if let Err(error) = upload {
                    self.record(format!("backup upload: {error:#}"));
                    text.push(' ');
                    text.push_str(language.text(
                        "backup_upload_failed",
                        "Could not send the file. The local copy is available.",
                    ));
                }
            }
            owner.edit_receipt(event, &text).await?;
            state.latest = Some((origin, receipt, text));
            return Ok(());
        }
        ensure!(handler == "recovery", "unknown backup operation");
        if self.journal.is_none() {
            return owner.reject(event, language.text("recovery_supervisor", "Live recovery requires the running account supervisor. Stop the service and use rustmaid --root <instance> restore <archive>.")).await;
        }
        let archive =
            if pagermaid_user_commands::backup_file_reply(event, &owner, receipt.map(|r| r.0))? {
                let root = self.root().to_owned();
                verify_recovery(self, event, &owner, &language, async {
                    let bytes =
                        pagermaid_user_commands::read_backup_document(event, &owner, FILENAME)
                            .await?;
                    tokio::task::spawn_blocking(move || Verified::from_document(&root, &bytes))
                        .await?
                })
                .await?
            } else if let Some((_, receipt, _)) = latest.filter(|_| confirmed) {
                let receipt = receipt.clone();
                verify_recovery(self, event, &owner, &language, async {
                    tokio::task::spawn_blocking(move || receipt.verify()).await?
                })
                .await?
            } else {
                return owner
                    .reject(event, language.text("recovery_offline", OFFLINE))
                    .await;
            };
        state.pending = Some(Restore {
            owner: origin.owner,
            archive,
            notice: event.response(language.text(
                "recovery_complete",
                "Local backup restored. RustMaid restarted.",
            )),
            failure: language.text(
                "recovery_failed",
                "Local recovery failed. RustMaid restarted. Check the supervisor's error output before using offline restore.",
            ).to_owned(),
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
    language: &Catalog,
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
            owner.edit_receipt(event,
                language.text("recovery_verified", "Backup verified. Stopping the account, plugins and Web console before recovery.")
            ).await?;
            Ok(archive)
        }
        Err(error) => {
            owner
                .edit_receipt(event, language.text("recovery_offline", OFFLINE))
                .await?;
            Err(error.context("verify the original local backup"))
        }
    }
}
