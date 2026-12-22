//! Local worker control of the already configured console for one account cycle.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};

use anyhow::{ensure, Context, Result};
use pagermaid_model::Action;
use pagermaid_web::{web_lifecycle::ConsoleListener, LegacyConsole};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Mutex, OnceCell};

use super::{framework::WorkerEndpoint, system, Login, Runtime};

#[cfg(test)]
mod tests;

struct Request {
    start: bool,
    worker: Arc<Mutex<()>>,
    packet: u64,
    reply: oneshot::Sender<Result<()>>,
}

struct Binding {
    requests: mpsc::Sender<Request>,
    relay: Option<Weak<LegacyConsole>>,
    accepting: AtomicBool,
}

#[derive(Default)]
pub(crate) struct WebConsole(OnceCell<Binding>);

impl WebConsole {
    pub(crate) fn get(&self) -> Option<&Weak<LegacyConsole>> {
        let binding = self.0.get()?;
        if binding.requests.is_closed() || !binding.accepting.load(Ordering::Acquire) {
            return None;
        }
        binding.relay.as_ref()
    }
}

impl WorkerEndpoint {
    pub(super) async fn web_lifecycle(&self, action: Action) -> Result<Value> {
        let start = match action.op.as_str() {
            "pagermaid.web_start" => true,
            "pagermaid.web_stop" => false,
            _ => anyhow::bail!("unknown Web lifecycle operation"),
        };
        ensure!(
            action.chat_id == 0 && action.message_id.is_none() && action.text.is_empty(),
            "Web lifecycle requests have no destination or arguments"
        );
        let packet = action
            .extra
            .as_u64()
            .context("Web lifecycle requires a parent callback")?;
        let runtime = self
            .runtime
            .upgrade()
            .context("instance is shutting down")?;
        let binding = runtime
            .web_console
            .0
            .get()
            .context("no managed Web listener for this instance")?;
        let (reply, receipt) = oneshot::channel();
        binding
            .requests
            .send(Request {
                start,
                worker: self.worker_updates.clone(),
                packet,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Web supervisor stopped"))?;
        receipt.await.context("Web supervisor stopped")??;
        Ok(Value::Null)
    }
}

impl Runtime {
    pub(crate) async fn serve_web(
        &self,
        start_listener: impl FnOnce() -> std::io::Result<ConsoleListener>,
        relay: Option<Arc<LegacyConsole>>,
        worker_may_start: bool,
        account: &dyn Login,
    ) -> Result<()> {
        let (requests, mut inbox) = mpsc::channel(16);
        let mut opened = None;
        let binding = self
            .web_console
            .0
            .get_or_try_init(|| async {
                opened = Some(start_listener()?);
                Ok::<_, std::io::Error>(Binding {
                    requests,
                    relay: relay.as_ref().map(Arc::downgrade),
                    accepting: AtomicBool::new(true),
                })
            })
            .await?;
        let mut listener = opened.context("Web console already has a supervisor")?;
        let stopping = self.stopping();
        tokio::pin!(stopping);
        loop {
            tokio::select! {
                biased;
                () = &mut stopping => break,
                done = listener.finished() => done?,
                request = inbox.recv() => {
                    let Some(request) = request else { break };
                    if !request.reply.is_closed() {
                        let result = self.apply_web_lifecycle(&request, &mut listener, binding, worker_may_start, account).await;
                        let _ = request.reply.send(result);
                    }
                }
            }
        }
        drop(inbox);
        listener.shutdown().await?;
        Ok(())
    }

    async fn apply_web_lifecycle(
        &self,
        request: &Request,
        listener: &mut ConsoleListener,
        binding: &Binding,
        worker_may_start: bool,
        account: &dyn Login,
    ) -> Result<()> {
        // Hold publication stable until the socket has actually been bound or
        // released. Draining an admitted HTTP update/reload never needs this lock.
        let slot = self.current.read().await;
        let current = slot.as_ref().context("no current managed worker")?;
        ensure!(
            !*self.stop_web.borrow() && !*self.closing.borrow(),
            "instance is shutting down"
        );
        let (event, generation) = self.deliveries.get(request.packet)?;
        ensure!(
            Arc::ptr_eq(&current.worker_updates, &request.worker)
                && Arc::ptr_eq(&generation.worker_updates, &request.worker)
                && current.extensions.has_live_worker(),
            "Web lifecycle requires the current managed worker"
        );
        ensure!(
            system::owner(&event)? == account.active_owner()?,
            "Web lifecycle callback belongs to a different account"
        );
        if request.start {
            ensure!(worker_may_start, "restarting a non-loopback Web listener requires a private key of at least 32 bytes");
            listener
                .start()
                .await
                .context("bind the configured Web listener")?;
            binding.accepting.store(true, Ordering::Release);
        } else {
            binding.accepting.store(false, Ordering::Release);
            listener.stop().await;
        }
        Ok(())
    }
}
