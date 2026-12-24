use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{anyhow, ensure, Context, Result};
use pagermaid_model::Event;
use pagermaid_services::SudoReplyRequired;
use serde_json::Value;
use tokio::sync::Mutex;

use super::Runtime;
use crate::{
    builtins::Commands,
    contract::{CallbackResult, BUILTINS},
    transport::Transport,
    user_commands::{CommandTransport, Managed},
};

pub(super) fn targets_peer(handler: &str) -> bool {
    matches!(
        handler,
        "sudo.list"
            | "sudo.add"
            | "sudo.remove"
            | "sudo.gaddu"
            | "sudo.gdelu"
            | "sudo.uaddp"
            | "sudo.udelp"
            | "sudo.gaddp"
            | "sudo.gdelp"
            | "sudo.grename"
    )
}

#[derive(Default)]
pub(super) struct Packet {
    result: Mutex<Option<std::result::Result<bool, String>>>,
}

impl Runtime {
    pub(super) async fn run_sudo(
        &self,
        packet_id: u64,
        handler: &str,
        arguments: &str,
        worker: Option<&Arc<Mutex<()>>>,
    ) -> Result<CallbackResult> {
        let ((event, generation), packet) = self.deliveries.sudo(packet_id)?;
        ensure!(
            worker.is_none_or(|w| Arc::ptr_eq(w, &generation.worker_updates)),
            "sudo command belongs to another worker"
        );
        let rules = self.builtins.rules(&event, &generation.commands).await?;
        if rules.ignored || rules.disabled.contains("sudo") {
            return Ok(CallbackResult::default());
        }
        let Some(call) = generation.routes.plan(&event, &rules)?.find(|call| {
            call.registration.plugin == BUILTINS
                && call.registration.handler == handler
                && call
                    .arguments
                    .split_whitespace()
                    .eq(arguments.split_whitespace())
        }) else {
            return Ok(CallbackResult::default());
        };

        // A native listener and its legacy SDK adapter can observe one packet.
        // An interrupted edit can already have committed the permission change.
        let mut receipt = packet.result.lock().await;
        let handled = if let Some(previous) = receipt.as_ref() {
            previous.clone().map_err(|reason| anyhow!(reason))?
        } else {
            *receipt = Some(Err("previous sudo command was interrupted".into()));
            let result = self
                .apply_sudo(
                    &event,
                    &generation.registrations[call.slot],
                    handler,
                    &call.arguments,
                    &generation.commands,
                )
                .await;
            *receipt = Some(result.as_ref().copied().map_err(ToString::to_string));
            result?
        };
        Ok(CallbackResult {
            handled,
            ..Default::default()
        })
    }

    async fn apply_sudo(
        &self,
        event: &Event,
        registration: &Value,
        handler: &str,
        arguments: &str,
        commands: &Commands,
    ) -> Result<bool> {
        let owner = event
            .raw
            .as_ref()
            .filter(|raw| raw["tl"].is_string())
            .and_then(|raw| raw["self_id"].as_i64())
            .filter(|&id| id > 0);
        let transport =
            CommandTransport::new(self.transport.as_ref(), self.builtins.services(), owner);
        // Services checks the child permission, arity and explicit ID in its
        // transaction. Only an admitted implicit target can request a lookup.
        let result = self
            .builtins
            .invoke(registration, event, arguments, commands)
            .await;
        let (result, delivery): (_, &dyn Transport) = match result {
            Ok(result)
                if handler == "sudo.list"
                    && arguments.trim().is_empty()
                    && result.handled
                    && owner.is_some() =>
            {
                let (answer, attempted) = super::progress::run(
                    self,
                    event,
                    owner,
                    Some(super::progress::Notice::delayed(
                        "account_progress_read",
                        "Getting Telegram information…",
                    )),
                    async {
                        let db = self.builtins.services().clone();
                        let members =
                            tokio::task::spawn_blocking(move || db.sudo_members()).await??;
                        let mut labels = BTreeMap::new();
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                        for id in members.into_iter().take(32) {
                            let managed = Managed(&transport);
                            let lookup =
                                pagermaid_user_commands::sudo_peer_label(event, &managed, id);
                            // Limit latency and retain IDs for missing/slow peers.
                            match tokio::time::timeout_at(deadline, lookup).await {
                                Ok(Some(label)) => {
                                    labels.insert(id, label);
                                }
                                Ok(None) => (),
                                Err(_) => break,
                            }
                        }
                        // Re-run routing and authorization with the current membership after I/O.
                        self.builtins
                            .sudo_list_with_labels(event, arguments, commands, labels)
                            .await
                    },
                )
                .await;
                let answer = match answer {
                    Ok(answer) if answer.handled || !attempted => answer,
                    Err(error) if !attempted => return Err(error),
                    // If fresh authorization fails or the lookup cannot produce a
                    // result, close our own progress edit without exposing any data.
                    outcome => {
                        if let Err(error) = outcome {
                            self.record(format!("sudo.list: {error:#}"));
                        }
                        let db = self.builtins.services().clone();
                        let message = tokio::task::spawn_blocking(move || {
                            db.language().ok().map(|language| {
                                language
                                    .text("progress_failed", "Could not complete this command.")
                                    .to_owned()
                            })
                        })
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| "Could not complete this command.".to_owned());
                        CallbackResult::handled(vec![event.response(message)])
                    }
                };
                (answer, &transport)
            }
            Err(error) if error.is::<SudoReplyRequired>() => {
                let answer =
                    match pagermaid_user_commands::sudo_reply_target(event, &Managed(&transport))
                        .await
                    {
                        Ok(peer) => {
                            self.builtins
                                .sudo_with_target(handler, event, arguments, commands, peer)
                                .await?
                        }
                        Err(reason) => {
                            self.record(format!("resolve sudo reply: {reason:#}"));
                            let db = self.builtins.services().clone();
                            let language =
                                tokio::task::spawn_blocking(move || db.language()).await??;
                            CallbackResult::handled(vec![
                                event.response(SudoReplyRequired.message(&language))
                            ])
                        }
                    };
                (answer, &transport)
            }
            other => (other?, self.transport.as_ref()),
        };
        for action in result.actions {
            delivery
                .invoke(action)
                .await
                .context("deliver sudo result")?;
        }
        Ok(result.handled)
    }
}

#[cfg(test)]
mod tests;
