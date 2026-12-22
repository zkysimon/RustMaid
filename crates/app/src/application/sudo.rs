use std::sync::Arc;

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
        "sudo.add"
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
                            CallbackResult::handled(vec![
                                event.response(SudoReplyRequired.to_string())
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
