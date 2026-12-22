//! A request served by an embedded ASGI app need not own a Telegram dispatch.
//! Keep its worker alive through a self-reload until its request scope closes.
use super::{framework::WorkerEndpoint, Generation, Runtime};
use crate::transport::Transport;
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::Action;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex};

type Worker = Arc<AsyncMutex<()>>;

pub(super) struct Endpoint(pub(super) WorkerEndpoint);

#[async_trait]
impl Transport for Endpoint {
    async fn invoke(&self, action: Action) -> Result<Value> {
        if matches!(
            action.op.as_str(),
            "pagermaid.web_start" | "pagermaid.web_stop"
        ) {
            return self.0.web_lifecycle(action).await;
        }
        if !matches!(
            action.op.as_str(),
            "pagermaid.web_view" | "pagermaid.web_view_done"
        ) {
            return self.0.invoke(action).await;
        }
        let runtime = self
            .0
            .runtime
            .upgrade()
            .context("instance is shutting down")?;
        if action.op == "pagermaid.web_view_done" {
            runtime.web_replies.release(
                &self.0.worker_updates,
                serde_json::from_value(action.extra)?,
            )?;
            return Ok(Value::Null);
        }
        runtime
            .worker_web_view(&self.0.worker_updates, action.extra)
            .await
    }
}

#[derive(Default)]
pub(super) struct Replies(Mutex<Pending>);

#[derive(Default)]
struct Pending {
    next: u64,
    calls: HashMap<u64, (Worker, oneshot::Sender<()>)>,
}

struct Active(watch::Sender<usize>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

struct Reservation {
    id: u64,
    cancel: Option<Arc<Replies>>,
}

impl Reservation {
    fn sent(mut self, reply: Value) -> Value {
        self.cancel.take();
        json!({"receipt":self.id,"value":reply})
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Errors and cancellation before a reply release the worker immediately.
        if let Some(book) = &self.cancel {
            book.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .calls
                .remove(&self.id);
        }
    }
}

impl Replies {
    fn reserve(self: &Arc<Self>, generation: &Generation) -> Result<Reservation> {
        let (done, finished) = oneshot::channel();
        let id = {
            let mut pending = self.0.lock().unwrap_or_else(|e| e.into_inner());
            // Use the worker's existing bound of 16 outstanding RPCs. A missing
            // acknowledgment cannot grow the registry or retain a retired worker forever.
            ensure!(
                pending.calls.len() < 16,
                "Too many outstanding Web requests"
            );
            pending.next = pending
                .next
                .checked_add(1)
                .context("Web request ID space exhausted")?;
            let id = pending.next;
            pending
                .calls
                .insert(id, (generation.worker_updates.clone(), done));
            id
        };
        let active = Active(generation.active_packets.clone());
        active.0.send_modify(|count| *count += 1);
        let book = self.clone();
        tokio::spawn(async move {
            let _ =
                tokio::time::timeout(pagermaid_legacy_client::Timeouts::default().rpc, finished)
                    .await;
            book.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .calls
                .remove(&id);
            drop(active);
        });
        Ok(Reservation {
            id,
            cancel: Some(self.clone()),
        })
    }

    pub(super) fn release(&self, worker: &Worker, ids: Vec<u64>) -> Result<()> {
        ensure!(ids.len() <= 16, "Too many Web receipts");
        let mut pending = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for id in ids {
            if pending
                .calls
                .get(&id)
                .is_some_and(|(origin, _)| Arc::ptr_eq(origin, worker))
            {
                pending.calls.remove(&id);
            }
        }
        Ok(())
    }
}

impl Runtime {
    pub(super) async fn worker_web_view(&self, worker: &Worker, request: Value) -> Result<Value> {
        let reservation = {
            let slot = self.current.read().await;
            let current = slot.as_ref().context("No current legacy worker")?;
            ensure!(
                Arc::ptr_eq(worker, &current.worker_updates),
                "Retired Web request worker"
            );
            self.web_replies.reserve(current)?
        };
        // The reservation protects delivery only. The native HTTP guard must
        // authorize the forwarded request before any management operation runs.
        Ok(reservation.sent(self.web_view(request).await?))
    }
}
