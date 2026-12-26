//! Legacy framework functions call the same Rust services as native commands.
//! Authority and destination come from a live packet recorded by the parent.

mod registrations;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use pagermaid_router::Registration;
use serde_json::{json, Value};

use super::{ActiveCallbacks, Generation, Runtime};
use crate::{
    contract::{is_builtin, Invoke, MANAGEMENT},
    transport::Transport,
};

type Packet = (Arc<Event>, Arc<Generation>);
struct Entry {
    packet: Packet,
    retired_observer: bool,
    system: Option<Arc<super::system::PacketState>>,
    package: Option<Arc<super::apt::PacketState>>,
    backup: Option<Arc<super::backup::Packet>>,
    update: Option<Arc<super::update::Packet>>,
    sudo: Option<Arc<super::sudo::Packet>>,
}

#[derive(Default)]
pub(super) struct Deliveries {
    next: AtomicU64,
    active: Mutex<HashMap<u64, Entry>>,
}

impl Deliveries {
    pub(super) fn pin(
        &self,
        event: Arc<Event>,
        generation: Arc<Generation>,
    ) -> Result<Delivery<'_>> {
        self.pin_delivery(event, generation, None)
    }

    pub(super) fn pin_delivery(
        &self,
        event: Arc<Event>,
        generation: Arc<Generation>,
        observed_id: Option<u64>,
    ) -> Result<Delivery<'_>> {
        ensure!(
            generation.extensions.admitting()
                || generation
                    .registrations
                    .iter()
                    .all(|row| row["dialect"] == "pm"),
            "plugin generation retired"
        );
        self.pin_inner(event, generation, observed_id, false)
    }

    pub(super) fn pin_retired_observer(
        &self,
        event: Arc<Event>,
        generation: Arc<Generation>,
    ) -> Result<Delivery<'_>> {
        self.pin_inner(event, generation, None, true)
    }

    fn pin_inner(
        &self,
        event: Arc<Event>,
        generation: Arc<Generation>,
        observed_id: Option<u64>,
        retired_observer: bool,
    ) -> Result<Delivery<'_>> {
        let id = match observed_id {
            Some(id) => id,
            None => {
                self.next
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
                    .map_err(|_| anyhow!("packet identifier space exhausted"))?
                    + 1
            }
        };
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        if retired_observer {
            // Check under the same lock as Delivery::drop. Overlapping
            // notifications alone must never keep a retired generation alive.
            ensure!(
                !generation.extensions.admitting()
                    && active.values().any(|entry| {
                        !entry.retired_observer
                            && Arc::ptr_eq(
                                &entry.packet.1.worker_updates,
                                &generation.worker_updates,
                            )
                    }),
                "no retained callback waiting for observation"
            );
        }
        generation.active_packets.send_modify(|count| *count += 1);
        active.insert(
            id,
            Entry {
                packet: (event, generation),
                retired_observer,
                system: None,
                package: None,
                backup: None,
                update: None,
                sudo: None,
            },
        );
        Ok(Delivery { book: self, id })
    }

    pub(super) fn package(&self, id: u64) -> Result<Arc<super::apt::PacketState>> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        let entry = active.get_mut(&id).context("package command has expired")?;
        Ok(entry.package.get_or_insert_with(Default::default).clone())
    }

    pub(super) fn update(&self, id: u64) -> Result<(Packet, Arc<super::update::Packet>)> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        let entry = active.get_mut(&id).context("update command has expired")?;
        Ok((
            entry.packet.clone(),
            entry.update.get_or_insert_with(Default::default).clone(),
        ))
    }

    pub(super) fn backup(&self, id: u64) -> Result<(Packet, Arc<super::backup::Packet>)> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        let entry = active.get_mut(&id).context("backup command has expired")?;
        Ok((
            entry.packet.clone(),
            entry.backup.get_or_insert_with(Default::default).clone(),
        ))
    }

    pub(super) fn system(&self, id: u64) -> Result<(Packet, Arc<super::system::PacketState>)> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        let entry = active.get_mut(&id).context("system command has expired")?;
        Ok((
            entry.packet.clone(),
            entry.system.get_or_insert_with(Default::default).clone(),
        ))
    }

    pub(super) fn sudo(&self, id: u64) -> Result<(Packet, Arc<super::sudo::Packet>)> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?;
        let entry = active.get_mut(&id).context("sudo command has expired")?;
        Ok((
            entry.packet.clone(),
            entry.sudo.get_or_insert_with(Default::default).clone(),
        ))
    }

    pub(super) fn get(&self, id: u64) -> Result<Packet> {
        self.active
            .lock()
            .map_err(|_| anyhow!("packet registry poisoned"))?
            .get(&id)
            .map(|entry| entry.packet.clone())
            .context("this plugin callback no longer owns an active update")
    }
}

pub(super) struct Delivery<'a> {
    book: &'a Deliveries,
    pub id: u64,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        let mut active = self.book.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = active.remove(&self.id) {
            entry
                .packet
                .1
                .active_packets
                .send_modify(|count| *count -= 1);
        }
    }
}

pub(super) struct WorkerEndpoint {
    pub worker_updates: Arc<tokio::sync::Mutex<()>>,
    pub runtime: Weak<Runtime>,
    pub effects: Arc<tokio::sync::RwLock<bool>>,
    pub account: Arc<dyn Transport>,
}

#[async_trait]
impl Transport for WorkerEndpoint {
    async fn invoke(&self, mut action: Action) -> Result<Value> {
        if !matches!(
            action.op.as_str(),
            "pagermaid.query" | "pagermaid.command" | "pagermaid.registrations"
        ) {
            let lifecycle = action.op.starts_with("account.");
            // Wire synthesizes this field from its live callback scope. It is
            // never caller-supplied or forwarded to Telegram.
            let packet = action
                .extra
                .as_object_mut()
                .and_then(|extra| extra.remove("_generation_packet"))
                .and_then(|value| value.as_u64());
            let _admission = self.effects.read().await;
            if !*_admission {
                let retained_callback = packet.is_some_and(|id| {
                    self.runtime
                        .upgrade()
                        .and_then(|runtime| runtime.deliveries.get(id).ok())
                        .is_some_and(|(_, generation)| {
                            Arc::ptr_eq(&self.worker_updates, &generation.worker_updates)
                        })
                });
                ensure!(retained_callback, "plugin generation retired");
            }
            let response = self.account.invoke(action).await?;
            if lifecycle {
                if let (Some(runtime), Some(connected)) =
                    (self.runtime.upgrade(), response["connected"].as_bool())
                {
                    runtime.health.set_connected(connected);
                }
            }
            return Ok(response);
        }
        let runtime = self
            .runtime
            .upgrade()
            .context("instance is shutting down")?;
        if action.op == "pagermaid.registrations" {
            return self.publish_registrations(&runtime, action.extra).await;
        }
        let method = action.extra["method"]
            .as_str()
            .context("missing framework method")?;
        let params = &action.extra["params"];
        if action.op == "pagermaid.query" {
            ensure!(
                matches!(
                    method,
                    "health" | "status" | "help" | "plugins" | "aliases" | "groups" | "prefixes"
                ),
                "unknown framework query {method:?}"
            );
            return runtime.admin(method, Value::Null).await;
        }
        let packet_id = action.extra["packet_id"]
            .as_u64()
            .context("framework commands require an active plugin callback")?;
        if super::sudo::targets_peer(method) {
            let args = params["arguments"]
                .as_str()
                .context("missing sudo arguments")?;
            ensure!(
                params == &json!({"arguments":args}),
                "unexpected sudo parameters"
            );
            let outcome = runtime
                .run_sudo(packet_id, method, args, Some(&self.worker_updates))
                .await?;
            ensure!(
                outcome.handled,
                "sudo requires its own authorized command and arguments"
            );
            return Ok(json!({"handled":true,"stop":outcome.stop}));
        }
        if method == "update" {
            let force = params["force"]
                .as_bool()
                .context("update requires a boolean force flag")?;
            ensure!(
                params == &json!({"force":force})
                    && action
                        .extra
                        .as_object()
                        .is_some_and(|fields| fields.len() == 3),
                "unexpected update parameters"
            );
            runtime
                .run_update(packet_id, Some((&self.worker_updates, force)))
                .await?;
            return Ok(json!({"handled":true,"stop":false}));
        }
        if super::backup::handles(method) {
            ensure!(
                params == &json!({"arguments":""}),
                "backup commands do not accept worker parameters"
            );
            runtime
                .run_backup(packet_id, method, Some(&self.worker_updates))
                .await?;
            return Ok(json!({"handled":true,"stop":false}));
        }
        if super::system::handles(method) {
            super::system::validate_worker_request(method, &action)?;
            runtime
                .run_system(packet_id, method, Some(&self.worker_updates))
                .await?;
            return Ok(json!({"handled":true,"stop":false}));
        }
        let (original, generation) = runtime.deliveries.get(packet_id)?;
        let reg = generation
            .registrations
            .iter()
            .find(|r| {
                r["plugin"].as_str().is_some_and(is_builtin)
                    && r["command"].is_string()
                    && (r["handler"] == method || (r["parent"].is_null() && r["command"] == method))
            })
            .context("unknown framework command")?;
        let args = params
            .get("arguments")
            .map(Value::as_str)
            .unwrap_or(Some(""))
            .context("invalid command arguments")?;
        let row: Registration = serde_json::from_value(reg.clone())?;
        let rules = runtime
            .builtins
            .rules(&original, &generation.commands)
            .await?;
        let command = row.command.as_deref().unwrap();
        ensure!(
            !rules.ignored
                && !rules.disabled.contains(command)
                && row
                    .parent
                    .as_ref()
                    .is_none_or(|p| !rules.disabled.contains(p))
                && (row.plugin != MANAGEMENT || !rules.disabled.contains(&row.handler)),
            "command is disabled for this update"
        );
        if !original.outgoing {
            ensure!(row.sudo && rules.grants(&row), "command permission denied");
        }
        if row.plugin == MANAGEMENT && command == "reload" && params["notify"] == false {
            // The historical SDK library helper used the apt permission gate.
            // Removing the public apt subcommand must not broaden that existing
            // internal capability; standalone reload has its own command rules.
            ensure!(
                !rules.disabled.contains("apt"),
                "command is disabled for this update"
            );
            // The historical library coroutine returns None; the chat command owns its reply.
            ensure!(
                original.outgoing,
                "only the account owner can reload the instance"
            );
            runtime.reload().await?;
            return Ok(Value::Null);
        }
        if row.plugin == MANAGEMENT && super::apt::handles(&row.handler) {
            ensure!(
                Arc::ptr_eq(&self.worker_updates, &generation.worker_updates),
                "this packet belongs to another worker"
            );
            // Only a receipt is returned. Destination, owner identity and mutation
            // authority all come from the pinned packet, including for an SDK object
            // retained or edited by the importing plugin.
            let supplied: Option<Vec<String>> = params
                .get("parameters")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?;
            let parts: Vec<_> = match &supplied {
                Some(values) => values.iter().map(String::as_str).collect(),
                None => super::apt::arguments(&row.handler, args),
            };
            let sensitive = super::apt::sensitive(&row.handler, &parts);
            let matched = generation.routes.plan(&original, &rules)?.find(|c| {
                c.registration.plugin == MANAGEMENT
                    && c.registration.handler == row.handler
                    && (super::apt::arguments(&row.handler, &c.arguments) == parts
                        // The SDK's root plugin() callback always forwards an empty tail.
                        || (row.handler == "apt" && parts.is_empty() && c.arguments.trim() == "help"))
            });
            ensure!(
                !sensitive || matched.is_some(),
                "this management action requires its own owner command and arguments"
            );
            let prefix = matched
                .as_ref()
                .map(|c| c.prefix.as_str())
                .or_else(|| {
                    rules
                        .prefixes
                        .iter()
                        .filter(|p| original.text.starts_with(p.as_str()))
                        .max_by_key(|p| p.len())
                        .map(String::as_str)
                })
                .or_else(|| rules.prefixes.first().map(String::as_str))
                .unwrap_or(",");
            if params["stage_file"] == true {
                let [selection] = parts.as_slice() else {
                    bail!("expected a single plugin file selection");
                };
                ensure!(
                    matches!(row.handler.as_str(), "apt.move" | "apt.remove"),
                    "unknown plugin file helper"
                );
                runtime
                    .stage_plugin_file(packet_id, &original, &row.handler, selection)
                    .await?;
                return Ok(Value::Null);
            }
            let configured = rules
                .aliases
                .get("apt")
                .map(String::as_str)
                .unwrap_or("apt");
            let spelling = matched.as_ref().map_or(configured, |call| {
                super::apt_spelling(&call.matched_command, call.registration.parent.is_some())
            });
            runtime
                .run_apt(
                    packet_id,
                    &original,
                    &row.handler,
                    &parts,
                    params["has_child"] != false,
                    prefix,
                    spelling,
                )
                .await?;
            return Ok(json!({"handled":true,"stop":false}));
        }
        if row.plugin == MANAGEMENT
            && !(command == "apt" && matches!(args.trim(), "" | "list" | "status")
                || command == "reload")
        {
            bail!("this management action requires its own owner command");
        }
        let parent = row.parent.as_deref().unwrap_or(command);
        let spelling = if row.disallow_alias {
            parent
        } else {
            rules
                .aliases
                .get(parent)
                .map(String::as_str)
                .unwrap_or(parent)
        };
        let matched = match &row.parent {
            Some(_) => format!("{spelling} {command}"),
            None => spelling.to_owned(),
        };
        let preferred = if original.outgoing {
            rules
                .prefixes
                .iter()
                .filter(|p| original.text.starts_with(p.as_str()))
                .max_by_key(|p| p.len())
                .or_else(|| rules.prefixes.first())
                .context("missing command prefix")?
                .as_str()
        } else {
            "/"
        };
        let prefix =
            pagermaid_services::command_example_prefix(preferred, &matched, &rules.prefixes);
        let mut text = format!("{prefix}{matched}");
        if !args.is_empty() {
            text.push(' ');
            text.push_str(args);
        }
        let event = Event {
            text,
            ..(*original).clone()
        };
        let invoker = ActiveCallbacks {
            runtime: &runtime,
            generation: &generation,
            packet_id,
            observed: false,
        };
        let mut bound = reg.clone();
        bound["matched_prefix"] = prefix.into();
        bound["matched_command"] = matched.into();
        let outcome = invoker.invoke(&bound, &event, args).await?;
        ensure!(outcome.handled, "framework command was not accepted");
        Ok(json!({"handled":true,"stop":outcome.stop}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::Instance;

    #[derive(Default)]
    struct Accounts(Mutex<Vec<Action>>);

    #[async_trait]
    impl Transport for Accounts {
        async fn invoke(&self, action: Action) -> Result<Value> {
            self.0.lock().unwrap().push(action);
            Ok(Value::Null)
        }
    }

    fn command(packet_id: u64) -> Action {
        Action {
            op: "pagermaid.command".into(),
            chat_id: 9999,
            message_id: Some(777),
            text: "ignored".into(),
            extra: json!({"packet_id":packet_id,"method":"prefix","params":{"arguments":""},"outgoing":true}),
        }
    }

    #[tokio::test]
    async fn legacy_commands_use_only_the_live_packets_permission_and_destination() -> Result<()> {
        let root = tempfile::tempdir()?;
        let accounts = Arc::new(Accounts::default());
        let runtime = Runtime::open(Instance::open(root.path())?, None, accounts.clone())?;
        runtime.reload().await?;
        let generation = runtime.generation().await?;
        let endpoint = WorkerEndpoint {
            effects: Arc::new(tokio::sync::RwLock::new(true)),
            worker_updates: generation.worker_updates.clone(),
            runtime: Arc::downgrade(&runtime),
            account: accounts.clone(),
        };
        let mut event: Event = serde_json::from_value(
            json!({"id":42,"chat_id":101,"sender_id":707,"text":"external plugin command","topic_id":13}),
        )?;
        let incoming = runtime
            .deliveries
            .pin(Arc::new(event.clone()), generation.clone())?;
        assert!(endpoint.invoke(command(incoming.id)).await.is_err());
        assert!(accounts.0.lock().unwrap().is_empty());
        runtime
            .builtins
            .services()
            .update_prefixes("set", &["!".into(), "!p".into()])?;
        event.outgoing = true;
        event.text = "!legacy_plugin".into();
        let outgoing = runtime.deliveries.pin(Arc::new(event), generation)?;
        assert_eq!(
            endpoint.invoke(command(outgoing.id)).await?["handled"],
            true
        );
        let delivered = accounts.0.lock().unwrap()[0].clone();
        assert_eq!((delivered.chat_id, delivered.message_id), (101, Some(42)));
        assert_eq!(delivered.extra["topic_id"], 13);
        assert!(delivered.text.contains("!pprefix"));

        runtime
            .builtins
            .services()
            .set_config("disabled_cmd", &json!(["apt"]))?;
        let mut reload = command(outgoing.id);
        reload.extra["method"] = "reload".into();
        reload.extra["params"]["notify"] = false.into();
        let error = endpoint.invoke(reload).await.unwrap_err();
        assert!(format!("{error:#}").contains("disabled"));
        let expired = outgoing.id;
        drop(outgoing);
        assert!(endpoint.invoke(command(expired)).await.is_err());
        assert_eq!(accounts.0.lock().unwrap().len(), 1);
        Ok(())
    }
}
