//! Installation controls stay in the parent. A worker supplies only its active
//! packet and a compatibility flag that must equal the original command's tail.
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::Action;
use pagermaid_services::update_receipt::UpdateReceipt;
use serde_json::{json, Value};
use tokio::sync::{Mutex, Notify};

use super::{system, Runtime};
use crate::{
    contract::MANAGEMENT,
    self_update::{self, Plan, Update},
    transport::Transport,
};

pub(super) fn registration(language: &pagermaid_services::i18n::Catalog) -> Value {
    json!({"plugin":MANAGEMENT,"handler":"update","dialect":"pm","command":"update",
        "kind":"message","sudo":false,"need_admin":true,"builtin":true,
        "permission":"system.update","parameters":"[true|debug]",
        "description":language.text("update_des", "Update RustMaid and restart with the verified release.")})
}

#[derive(Default)]
pub(super) struct State {
    pending: Option<(Plan, Option<i64>)>,
}

#[derive(Default)]
pub(super) struct Packet {
    result: Mutex<Option<std::result::Result<(), String>>>,
    restart: OnceLock<Arc<Notify>>,
}

impl Drop for Packet {
    fn drop(&mut self) {
        // The native dispatch and the SDK acknowledgement have both finished.
        if let Some(notify) = self.restart.get() {
            notify.notify_one();
        }
    }
}

struct Owner<'a> {
    id: i64,
    account: &'a dyn Transport,
}

#[async_trait]
impl pagermaid_user_commands::Host for Owner<'_> {
    async fn invoke(&self, action: Action) -> Result<Value> {
        self.account.invoke_as_owner(self.id, action).await
    }
}

impl Runtime {
    pub(crate) async fn updating(&self) -> (Plan, Option<i64>) {
        loop {
            self.update_request.notified().await;
            if let Some(request) = self.update.lock().await.pending.take() {
                return request;
            }
        }
    }

    pub(crate) async fn confirm_release_ready(&self) -> Result<()> {
        if !self_update::awaiting_confirmation() {
            return Ok(());
        }
        let mut ready = self.web_ready.subscribe();
        ready
            .wait_for(|v| *v)
            .await
            .context("Web startup interrupted")?;
        if self.instance.has_legacy_plugins()? && self_update::needs_legacy_worker().await? {
            ensure!(
                self.generation().await?.extensions.has_live_worker(),
                "updated legacy worker did not start"
            );
        }
        self_update::ready().await
    }

    pub(super) async fn run_update(
        &self,
        packet_id: u64,
        worker: Option<(&Arc<Mutex<()>>, bool)>,
    ) -> Result<()> {
        let result = if let Some((generation, force)) = worker {
            let runtime = self.identity.upgrade().context("instance is stopping")?;
            let source = generation.clone();
            let (accepted, receipt) = tokio::sync::oneshot::channel();
            let mut job = tokio::spawn(async move {
                runtime
                    .update_packet_ack(
                        packet_id,
                        Some((&source, force)),
                        Some(accepted),
                        self_update::prepare_live,
                    )
                    .await
            });
            // Legacy IPC has a 60 s RPC deadline. Short operations return their
            // final result. A verified longer operation returns an acceptance
            // receipt and continues under its original owner and packet lease.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
            let acknowledgement = async {
                if receipt.await.is_err() {
                    return std::future::pending::<()>().await;
                }
                tokio::time::sleep_until(deadline).await;
            };
            tokio::select! { result = &mut job => result?, () = acknowledgement => Ok(()) }
        } else {
            self.update_packet(packet_id, None, self_update::prepare_live)
                .await
        };
        result.map_err(|error| {
            self.record(format!(
                "RustMaid update command: {}",
                self_update::public_error(&error)
            ));
            anyhow!(self_update::public_error(&error))
        })
    }

    async fn update_packet<F>(
        &self,
        id: u64,
        worker: Option<(&Arc<Mutex<()>>, bool)>,
        prepare: F,
    ) -> Result<()>
    where
        F: FnOnce(Option<&std::path::Path>, bool) -> Result<Update> + Send + 'static,
    {
        self.update_packet_ack(id, worker, None, prepare).await
    }

    async fn update_packet_ack<F>(
        &self,
        id: u64,
        worker: Option<(&Arc<Mutex<()>>, bool)>,
        accepted: Option<tokio::sync::oneshot::Sender<()>>,
        prepare: F,
    ) -> Result<()>
    where
        F: FnOnce(Option<&std::path::Path>, bool) -> Result<Update> + Send + 'static,
    {
        let ((original, generation), packet) = self.deliveries.update(id)?;
        let owner = Owner {
            id: system::owner(&original)?,
            account: self.transport.as_ref(),
        };
        ensure!(
            original.kind == "message",
            "update requires a new owner message"
        );
        let rules = self.builtins.rules(&original, &generation.commands).await?;
        ensure!(!rules.ignored, "update ignored in this chat");
        let matched = generation
            .routes
            .plan(&original, &rules)?
            .find(|call| {
                call.registration.plugin == MANAGEMENT && call.registration.handler == "update"
            })
            .context("update requires its own enabled owner command")?;
        let force = !matched.parameter.is_empty();
        if let Some((source, supplied)) = worker {
            ensure!(
                Arc::ptr_eq(source, &generation.worker_updates)
                    && Arc::ptr_eq(source, &self.generation().await?.worker_updates),
                "update belongs to another worker"
            );
            ensure!(
                supplied == force,
                "update flag does not match the original command"
            );
        }
        ensure!(
            self.journal.is_some(),
            "update requires a running account; replay is offline"
        );
        let mut result = packet.result.lock().await;
        if let Some(previous) = &*result {
            return previous.clone().map_err(|msg| anyhow!(msg));
        }
        *result = Some(Err("RustMaid update was interrupted.".to_owned()));
        // Re-read the actual Telegram message through the active owner's lease.
        // This also rejects forwarded, delegated, edited or superseded commands.
        pagermaid_user_commands::confirm_update_command(&original, &owner).await?;
        let services = self.builtins.services().clone();
        let db = services.clone();
        let language = tokio::task::spawn_blocking(move || db.language()).await??;
        let notice = language.text("app_update_working", "Updating…");
        let success = language.text("app_update_complete", "Update complete.");
        let failure = language.text("app_update_failed", "Update failed.");
        let current = language.text("app_update_current", "Already up to date.");
        let busy = language.text("app_update_busy", "An update is already in progress.");
        let mut shown = false;
        let outcome: Result<()> = async {
            let state = self.update.try_lock();
            let mut state = match state {
                Ok(state) if state.pending.is_none() => state,
                _ => {
                    self.transport
                        .invoke_as_owner(owner.id, original.response(busy))
                        .await?;
                    return Ok(());
                }
            };
            ensure!(!*self.stop_web.borrow(), "RustMaid is stopping");
            self.transport
                .invoke_as_owner(owner.id, original.response(notice))
                .await?;
            shown = true;
            if let Some(accepted) = accepted {
                let _ = accepted.send(());
            }
            let explicit = self.explicit_worker.clone();
            let update =
                tokio::task::spawn_blocking(move || prepare(explicit.as_deref(), force)).await??;
            ensure!(
                !*self.stop_web.borrow(),
                "RustMaid stopped during update preparation"
            );
            // Re-authorize after downloading without editing the command a second
            // time or overwriting text the owner has since changed.
            pagermaid_user_commands::verify_update_notice(owner.id, &original, notice, &owner)
                .await?;
            match update {
                Update::Current(_) | Update::InProgress => {
                    let text = if matches!(update, Update::Current(_)) {
                        current
                    } else {
                        busy
                    };
                    self.transport
                        .invoke_as_owner(owner.id, original.response(text))
                        .await?;
                }
                Update::Ready(plan) => {
                    let row = UpdateReceipt {
                        owner: owner.id,
                        chat_id: original.chat_id,
                        message_id: original.id.try_into()?,
                        topic_id: original.topic_id.map(i32::try_from).transpose()?,
                        expected_commit: plan.target_commit.clone(),
                        notice: notice.into(),
                        success: success.into(),
                        failure: failure.into(),
                    };
                    let db = services.clone();
                    ensure!(
                        tokio::task::spawn_blocking(move || db.remember_update_receipt(&row))
                            .await??,
                        "conflicting release update receipt"
                    );
                    // Nothing changes until the receipt and original owner are confirmed.
                    state.pending = Some((plan, Some(owner.id)));
                    let _ = packet.restart.set(self.update_request.clone());
                }
            }
            Ok(())
        }
        .await;
        match outcome {
            Ok(()) => {
                *result = Some(Ok(()));
                Ok(())
            }
            Err(error) => {
                self.record(format!(
                    "RustMaid release update: {}",
                    self_update::public_error(&error)
                ));
                *result = Some(Err(failure.to_owned()));
                // Never overwrite a message that changed during a failed fetch, or
                // retry an unacknowledged initial edit blindly.
                if shown
                    && pagermaid_user_commands::verify_update_notice(
                        owner.id, &original, notice, &owner,
                    )
                    .await
                    .is_ok()
                    && self
                        .transport
                        .invoke_as_owner(owner.id, original.response(failure))
                        .await
                        .is_err()
                {
                    self.record("Could not deliver the update failure receipt");
                }
                Err(anyhow!(failure.to_owned()))
            }
        }
    }

    /// Use only the snapshot from before dispatch and a supervisor-confirmed
    /// running commit. A rolled-back child reports failure, never success.
    pub(crate) async fn pending_updates(&self, owner: i64) -> Result<Vec<UpdateReceipt>> {
        let db = self.builtins.services().clone();
        tokio::task::spawn_blocking(move || db.pending_update_receipts(owner)).await?
    }

    pub(super) async fn finish_update_receipt(
        &self,
        owner: i64,
        row: &UpdateReceipt,
        running_commit: &str,
    ) -> Result<()> {
        let host = Owner {
            id: owner,
            account: self.transport.as_ref(),
        };
        pagermaid_user_commands::complete_update_receipt(
            owner,
            row,
            running_commit,
            &host,
            |error| {
                error
                    .downcast_ref::<pagermaid_telegram::TransportError>()
                    .and_then(|e| e.rpc_error())
                    .is_some_and(|r| r.name == "MESSAGE_NOT_MODIFIED")
            },
        )
        .await?;
        // Both Delivered and Superseded are terminal; errors retain the exact row.
        let db = self.builtins.services().clone();
        let row = row.clone();
        tokio::task::spawn_blocking(move || db.confirm_update_receipt(&row)).await??;
        Ok(())
    }

    pub(crate) async fn decide_updates(
        &self,
        owner: i64,
        pending: &[UpdateReceipt],
    ) -> Result<Vec<(UpdateReceipt, String)>> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let running = self_update::confirmed_running_commit()
            .await
            .unwrap_or_else(|_| {
                self.record("Could not verify the running release for update receipts");
                None
            });
        let db = self.builtins.services().clone();
        tokio::task::spawn_blocking(move || db.settle_update_receipts(owner, running.as_deref()))
            .await?
    }

    pub(crate) async fn complete_updates(
        &self,
        owner: i64,
        mut rows: Vec<(UpdateReceipt, String)>,
    ) -> Result<()> {
        let mut delay = std::time::Duration::from_secs(5);
        while !rows.is_empty() {
            let mut retry = Vec::new();
            for (row, commit) in rows {
                if self
                    .finish_update_receipt(owner, &row, &commit)
                    .await
                    .is_err()
                {
                    retry.push((row, commit));
                }
            }
            rows = retry;
            if !rows.is_empty() {
                self.record("Release update confirmation is pending");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(300));
            }
        }
        Ok(())
    }

    pub(super) async fn admin_update(&self, params: Value) -> Result<Value> {
        ensure!(
            params == json!({}),
            "the release updater does not accept Web parameters"
        );
        ensure!(
            self.journal.is_some(),
            "updates require the running service"
        );
        let mut state = self.update.lock().await;
        ensure!(!*self.stop_web.borrow(), "RustMaid is stopping");
        if let Some((plan, _)) = &state.pending {
            return Ok(json!({"version":self_update::display_tag(&plan.tag),"restart":true}));
        }
        let worker = self.explicit_worker.clone();
        let update = tokio::task::spawn_blocking(move || {
            self_update::prepare_live(worker.as_deref(), false)
        })
        .await??;
        ensure!(
            !*self.stop_web.borrow(),
            "RustMaid stopped during update preparation"
        );
        match update {
            Update::InProgress => Ok(json!({"updating":true})),
            Update::Current(tag) => {
                Ok(json!({"version":self_update::display_tag(&tag),"restart":false}))
            }
            Update::Ready(plan) => {
                let receipt = json!({"version":self_update::display_tag(&plan.tag),"restart":true});
                state.pending = Some((plan, None));
                self.update_request.notify_one();
                Ok(receipt)
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/support/backup.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::framework::WorkerEndpoint, instance::Instance, journal::Journal};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use grammers_tl_types::{enums as e, functions as f, types as t, Deserializable, Serializable};
    use std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex as StdMutex,
        },
    };

    #[derive(Default)]
    struct Account {
        reads: StdMutex<VecDeque<Value>>,
        edits: StdMutex<Vec<String>>,
    }

    impl Account {
        fn expect_read(&self, message: t::Message) {
            self.reads.lock().unwrap().push_back(fixture::read(message));
        }

        fn expect_text(&self, text: &str, mut message: t::Message) {
            message.message = text.into();
            self.expect_read(message);
        }

        fn expect_command_and_notice(&self, message: t::Message, notice: &str) {
            self.expect_read(message.clone());
            self.expect_text(notice, message);
        }
    }

    #[async_trait]
    impl Transport for Account {
        async fn invoke(&self, _: Action) -> Result<Value> {
            anyhow::bail!("unbound update action")
        }
        async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
            ensure!(owner == 42, "account changed");
            if action.op == "raw" {
                let encoded = action.extra["tl"].as_str().context("missing fixture RPC")?;
                let bytes = STANDARD.decode(encoded)?;
                if let Ok(edit) = f::messages::EditMessage::from_boxed_bytes(&bytes) {
                    assert_eq!(edit.peer, e::InputPeer::PeerSelf);
                    assert!(edit.id > 0 && edit.media.is_none());
                    self.edits
                        .lock()
                        .unwrap()
                        .push(edit.message.context("missing final update text")?);
                    return Ok(json!({"tl": STANDARD.encode(e::Updates::TooLong.to_bytes())}));
                }
                let expected = self
                    .reads
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("unexpected command re-read")?;
                assert_eq!(action.extra["tl"], expected["expect"]["extra"]["tl"]);
                return Ok(expected["value"].clone());
            }
            assert_eq!(action.op, "edit");
            assert_eq!(action.chat_id, 42);
            self.edits.lock().unwrap().push(action.text);
            Ok(Value::Null)
        }
    }

    #[async_trait]
    impl crate::application::Login for Account {
        async fn login(&self, _: &str, _: Value) -> Result<Value> {
            anyhow::bail!("offline release fixture")
        }
    }

    #[tokio::test]
    async fn native_update_post_requires_an_authenticated_console() -> Result<()> {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
        };
        async fn post(addr: std::net::SocketAddr, token: &str) -> Result<Value> {
            let mut socket = TcpStream::connect(addr).await?;
            socket.write_all(format!("POST /pagermaid/api/bot_update HTTP/1.1\r\nHost: localhost\r\ntoken: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
            let mut reply = String::new();
            socket.read_to_string(&mut reply).await?;
            Ok(serde_json::from_str(
                reply.split_once("\r\n\r\n").context("missing HTTP body")?.1,
            )?)
        }
        let (_install, plan) =
            tokio::task::spawn_blocking(crate::self_update::tests::plan_for_delivery).await??;
        let mut plan = Some(plan);
        for key in ["", "fixture-authenticated-release-update-credential"] {
            let dir = tempfile::tempdir()?;
            let instance = Arc::new(Instance::open(dir.path())?);
            let journal = Arc::new(Journal::open(&instance.root)?);
            let account = Arc::new(Account::default());
            let app = Runtime::open_with_journal(instance, None, account.clone(), Some(journal))?;
            // The real HTTP management adapter observes an already staged
            // transaction. No fixture request can fetch or publish a release.
            app.update.lock().await.pending = Some((plan.take().unwrap(), None));
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let addr = listener.local_addr()?;
            let serving = tokio::spawn(crate::admin_http::serve_bound(
                listener,
                app.clone(),
                account,
                key.into(),
                vec![],
                false,
                true,
            ));
            let result = post(addr, "wrong").await?;
            if key.is_empty() {
                assert!(result["status"] == -100 || result["detail"].is_string());
            } else {
                assert!(result.get("detail").is_some());
                assert_eq!(post(addr, key).await?["status"], 0);
            }
            app.stop_web();
            serving.await??;
            plan = app.update.lock().await.pending.take().map(|(plan, _)| plan);
        }
        Ok(())
    }

    fn worker_request(id: u64, force: bool) -> Action {
        Action {
            op: "pagermaid.command".into(),
            chat_id: 99,
            message_id: Some(93),
            text: String::new(),
            extra: json!({"method":"update","packet_id":id,"params":{"force":force}}),
        }
    }

    #[tokio::test]
    async fn direct_saved_update_accepts_the_owners_saved_peer_and_empty_media() -> Result<()> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use grammers_tl_types::{enums as e, types as t, Serializable};

        let dir = tempfile::tempdir()?;
        let instance = Arc::new(Instance::open(dir.path())?);
        let log = Arc::new(Journal::open(&instance.root)?);
        let account = Arc::new(Account::default());
        let app = Runtime::open_with_journal(instance, None, account.clone(), Some(log))?;
        app.start_plugins().await?;
        let generation = app.generation().await?;
        let (mut event, mut message) = fixture::packet(13, ",update", None);
        message.out = false;
        message.saved_peer_id = Some(message.peer_id.clone());
        message.media = Some(e::MessageMedia::Empty);
        let update = e::Update::from(t::UpdateNewMessage {
            message: message.clone().into(),
            pts: 1,
            pts_count: 1,
        });
        event.raw.as_mut().unwrap()["tl"] = STANDARD.encode(update.to_bytes()).into();
        let language = app.builtins.services().language()?;
        let notice = language.text("app_update_working", "Updating…");
        account.expect_command_and_notice(message, notice);
        let packet = app.deliveries.pin(Arc::new(event), generation)?;
        app.update_packet(packet.id, None, |_, force| {
            assert!(!force);
            Ok(Update::Current("build-fixture".into()))
        })
        .await?;
        assert!(account.reads.lock().unwrap().is_empty());
        assert_eq!(account.edits.lock().unwrap().len(), 2);
        assert_eq!(
            account.edits.lock().unwrap().as_slice(),
            [
                notice,
                language.text("app_update_current", "Already up to date.")
            ]
        );
        drop(packet);
        app.close_plugins().await
    }

    #[tokio::test]
    async fn worker_and_native_share_only_the_verified_original_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let instance = Arc::new(Instance::open(dir.path())?);
        let log = Arc::new(Journal::open(&instance.root)?);
        let account = Arc::new(Account::default());
        let app = Runtime::open_with_journal(instance, None, account.clone(), Some(log))?;
        app.start_plugins().await?;
        app.builtins
            .admin("prefixes.set", json!({"values":["!!"]}))
            .await?;
        let generation = app.generation().await?;
        let endpoint = WorkerEndpoint {
            effects: Arc::new(tokio::sync::RwLock::new(true)),
            worker_updates: generation.worker_updates.clone(),
            runtime: Arc::downgrade(&app),
            account: account.clone(),
        };
        let (owner, _) = fixture::packet(12, "!!update", None);
        for bad in [
            fixture::packet(12, "!!help", None).0,
            fixture::packet(12, "-update", None).0,
            pagermaid_model::Event {
                outgoing: false,
                ..owner.clone()
            },
            pagermaid_model::Event {
                sender_id: 51,
                ..owner.clone()
            },
            pagermaid_model::Event {
                kind: "edited".into(),
                ..owner.clone()
            },
            pagermaid_model::Event {
                raw: Some(json!({"self_id":99})),
                ..owner.clone()
            },
        ] {
            let delivery = app.deliveries.pin(Arc::new(bad), generation.clone())?;
            assert!(endpoint
                .invoke(worker_request(delivery.id, false))
                .await
                .is_err());
        }
        let foreign = Arc::new(Mutex::new(()));
        let delivery = app.deliveries.pin(Arc::new(owner), generation.clone())?;
        assert!(app
            .run_update(delivery.id, Some((&foreign, false)))
            .await
            .is_err());
        let mut bad = worker_request(delivery.id, false);
        bad.extra["source"] = "elsewhere".into();
        assert!(endpoint.invoke(bad).await.is_err());
        let mut bad = worker_request(delivery.id, false);
        bad.extra["params"]["path"] = "other".into();
        assert!(endpoint.invoke(bad).await.is_err());
        assert!(endpoint
            .invoke(worker_request(delivery.id, true))
            .await
            .is_err());
        app.builtins
            .services()
            .set_config("disabled_cmd", &json!(["update"]))?;
        assert!(endpoint
            .invoke(worker_request(delivery.id, false))
            .await
            .is_err());
        app.builtins
            .services()
            .set_config("disabled_cmd", &json!([]))?;
        drop(delivery);
        assert!(account.edits.lock().unwrap().is_empty());

        let language = app.builtins.services().language()?;
        let notice = language.text("app_update_working", "Updating…");
        let current = language.text("app_update_current", "Already up to date.");
        let checks = Arc::new(AtomicUsize::new(0));
        for (id, text, force) in [
            (14, "!!update", false),
            (15, "!!update ", false),
            (16, "!!update  ", true),
            (17, "!!update force", true),
            (18, "!!update \t", true),
        ] {
            let (event, message) = fixture::packet(id, text, None);
            let delivery = app.deliveries.pin(Arc::new(event), generation.clone())?;
            account.expect_command_and_notice(message, notice);
            let checks = checks.clone();
            app.update_packet(
                delivery.id,
                Some((&generation.worker_updates, force)),
                move |_, actual| {
                    assert_eq!(actual, force);
                    checks.fetch_add(1, Ordering::Relaxed);
                    Ok(Update::Current("build-fixture".into()))
                },
            )
            .await?;
            app.run_update(delivery.id, None).await?;
            assert_eq!(
                endpoint.invoke(worker_request(delivery.id, force)).await?["handled"],
                true
            );
            let expired = delivery.id;
            drop(delivery);
            assert!(endpoint
                .invoke(worker_request(expired, force))
                .await
                .is_err());
        }
        assert_eq!(checks.load(Ordering::Relaxed), 5);
        assert_eq!(
            account.edits.lock().unwrap().as_slice(),
            [notice, current].repeat(5)
        );
        assert!(account.reads.lock().unwrap().is_empty());
        assert!(!dir.path().join(".rustmaid-updates").exists());
        app.close_plugins().await
    }

    #[tokio::test]
    async fn an_accepted_plan_drains_once_after_the_last_packet_reference() -> Result<()> {
        use std::time::Duration;
        let dir = tempfile::tempdir()?;
        let instance = Arc::new(Instance::open(dir.path())?);
        let journal = Arc::new(Journal::open(&instance.root)?);
        let account = Arc::new(Account::default());
        let app = Runtime::open_with_journal(instance, None, account.clone(), Some(journal))?;
        app.builtins
            .services()
            .set_config("application_language", &json!("zh-cn"))?;
        app.start_plugins().await?;
        let language = app.builtins.services().language()?;
        assert_eq!(language.text("app_update_working", ""), "正在更新…");
        let generation = app.generation().await?;
        let (event, message) = fixture::packet(22, "-update", None);
        let delivery = app.deliveries.pin(Arc::new(event), generation.clone())?;
        let (_install, plan) =
            tokio::task::spawn_blocking(crate::self_update::tests::plan_for_delivery).await??;
        account.expect_command_and_notice(message.clone(), "正在更新…");
        app.update_packet(delivery.id, None, |_, _| Ok(Update::Ready(plan)))
            .await?;
        app.run_update(delivery.id, Some((&generation.worker_updates, false)))
            .await?;
        assert_eq!(account.edits.lock().unwrap().as_slice(), ["正在更新…"]);
        let rows = app.pending_updates(42).await?;
        assert_eq!(rows.len(), 1);
        let row = rows[0].clone();
        assert_eq!(
            (row.owner, row.chat_id, row.message_id, row.topic_id),
            (42, 42, 22, None)
        );
        assert_eq!(
            (&*row.notice, &*row.success, &*row.failure),
            ("正在更新…", "更新完成", "更新失败")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), app.updating())
                .await
                .is_err()
        );
        let web_receipt = app.admin("update", json!({})).await?;
        assert_eq!(web_receipt["restart"], true);
        // The concurrent web call cannot interrupt the original SDK receipt.
        assert!(
            tokio::time::timeout(Duration::from_millis(10), app.updating())
                .await
                .is_err()
        );
        drop(delivery);
        let (selected, owner) =
            tokio::time::timeout(Duration::from_secs(1), app.updating()).await?;
        assert_eq!(owner, Some(42));
        assert_eq!(selected.tag, web_receipt["version"]);
        assert_eq!(selected.target_commit, row.expected_commit);
        drop(selected);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), app.updating())
                .await
                .is_err()
        );
        // Model a second persisted receipt from a deployment that later rolls
        // back, while the first is the actual staged plan above.
        let unfulfilled = UpdateReceipt {
            message_id: 23,
            expected_commit: "f".repeat(40),
            ..row.clone()
        };
        assert!(app
            .builtins
            .services()
            .remember_update_receipt(&unfulfilled)?);
        app.close_plugins().await?;
        drop(app);
        let instance = Arc::new(Instance::open(dir.path())?);
        let journal = Arc::new(Journal::open(&instance.root)?);
        let restarted = Runtime::open_with_journal(instance, None, account.clone(), Some(journal))?;
        assert_eq!(
            restarted.pending_updates(42).await?,
            vec![row.clone(), unfulfilled.clone()]
        );
        account.expect_text(&row.notice, message.clone());
        restarted
            .finish_update_receipt(42, &row, &row.expected_commit)
            .await?;
        // Already delivered final text is acknowledged without another edit.
        account.expect_text(&row.success, message.clone());
        restarted
            .finish_update_receipt(42, &row, &row.expected_commit)
            .await?;
        let (_, failed_message) = fixture::packet(23, "-update", None);
        account.expect_text(&unfulfilled.notice, failed_message);
        restarted
            .finish_update_receipt(42, &unfulfilled, &row.expected_commit)
            .await?;
        assert_eq!(
            account.edits.lock().unwrap().as_slice(),
            ["正在更新…", "更新完成", "更新失败"]
        );
        assert!(account.reads.lock().unwrap().is_empty());
        assert!(restarted.pending_updates(42).await?.is_empty());
        restarted.close_plugins().await
    }

    #[tokio::test]
    async fn changed_notice_during_preparation_does_not_schedule_restart_or_overwrite() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let instance = Arc::new(Instance::open(dir.path())?);
        let journal = Arc::new(Journal::open(&instance.root)?);
        let account = Arc::new(Account::default());
        let app = Runtime::open_with_journal(instance, None, account.clone(), Some(journal))?;
        app.start_plugins().await?;
        let generation = app.generation().await?;
        let (event, message) = fixture::packet(30, "-update", None);
        let pin = app.deliveries.pin(Arc::new(event), generation)?;
        account.expect_read(message.clone());
        account.expect_text("user changed this", message.clone());
        // Both the pre-handoff verification and failure cleanup re-read the
        // edited message. Neither may overwrite the owner's newer text.
        account.expect_text("user changed this", message);
        let (_install, plan) =
            tokio::task::spawn_blocking(crate::self_update::tests::plan_for_delivery).await??;
        assert!(app
            .update_packet(pin.id, None, |_, _| Ok(Update::Ready(plan)))
            .await
            .is_err());
        assert_eq!(account.edits.lock().unwrap().len(), 1);
        assert!(account.reads.lock().unwrap().is_empty());
        assert!(app.pending_updates(42).await?.is_empty());
        assert!(app.update.lock().await.pending.is_none());
        drop(pin);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), app.updating())
                .await
                .is_err()
        );
        app.close_plugins().await
    }

    #[tokio::test]
    async fn replay_cannot_prepare_and_failed_downloads_only_reveal_a_safe_receipt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let account = Arc::new(Account::default());
        let (event, message) = fixture::packet(20, "-update", None);
        {
            let app = Runtime::open(Instance::open(dir.path())?, None, account.clone())?;
            app.start_plugins().await?;
            let generation = app.generation().await?;
            let pin = app.deliveries.pin(Arc::new(event.clone()), generation)?;
            assert!(app
                .update_packet(pin.id, None, |_, _| panic!("real update during replay"))
                .await
                .is_err());
            assert!(app.admin("update", json!({})).await.is_err());
            assert!(account.edits.lock().unwrap().is_empty());
            drop(pin);
            app.close_plugins().await?;
        }
        let instance = Arc::new(Instance::open(dir.path())?);
        let journal = Arc::new(Journal::open(&instance.root)?);
        let app = Runtime::open_with_journal(instance, None, account.clone(), Some(journal))?;
        app.builtins
            .services()
            .set_config("application_language", &json!("zh-cn"))?;
        app.start_plugins().await?;
        let generation = app.generation().await?;
        let pin = app.deliveries.pin(Arc::new(event), generation.clone())?;
        account.expect_command_and_notice(message, "正在更新…");
        let error = app
            .update_packet(pin.id, None, |_, _| {
                anyhow::bail!("fixture-private-path?redirect=secret")
            })
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("fixture-private"));
        assert!(!account
            .edits
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("fixture-private")));
        assert!(app.run_update(pin.id, None).await.is_err());
        assert_eq!(
            account.edits.lock().unwrap().as_slice(),
            ["正在更新…", "更新失败"]
        );
        let (retry, message) = fixture::packet(21, "-update", None);
        let retry = app.deliveries.pin(Arc::new(retry), generation)?;
        account.expect_command_and_notice(message, "正在更新…");
        app.update_packet(retry.id, None, |_, _| Ok(Update::Current("fixture".into())))
            .await?;
        assert_eq!(
            account.edits.lock().unwrap().as_slice(),
            ["正在更新…", "更新失败", "正在更新…", "已是最新版本"]
        );
        assert!(app.pending_updates(42).await?.is_empty());
        assert!(account.reads.lock().unwrap().is_empty());
        drop(retry);
        drop(pin);
        app.close_plugins().await
    }
}
