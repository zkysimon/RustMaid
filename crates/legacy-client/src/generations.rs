//! A logical plugin generation leases the interpreter process until retirement.
//! RPC authority stays with the endpoint installed for that generation.
use super::{startup, wire, ClientError, Invoker, LegacyClient, Lifecycle, RequestTiming};
use pagermaid_model::Action;
use serde_json::Value;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

pub(super) const LIMIT: usize = 32;

pub(super) struct Generation {
    pub id: u64,
    pub startup: startup::Startup,
    pub(super) lifecycle: Lifecycle,
    shutdown_timeout: Duration,
    pub stop: watch::Sender<bool>,
    finished: watch::Receiver<Option<Result<(), ClientError>>>,
}

impl Generation {
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.stop.send_replace(true);
        let mut finished = self.finished.clone();
        let result = finished
            .wait_for(Option::is_some)
            .await
            .map_err(|_| ClientError::Closed)?;
        result.as_ref().expect("generation retired").clone()
    }
}

impl LegacyClient {
    /// Open a staged generation in this interpreter if the negotiated host supports it.
    pub async fn stage_generation<F, Fut>(
        &self,
        shutdown_timeout: Duration,
        invoke: F,
    ) -> Result<Option<Self>, ClientError>
    where
        F: Fn(Action) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        // A zero grace period asks for process-level forced retirement.
        if self.pending_retirements() {
            return Err(ClientError::Remote(
                "a previous generation is still retiring; wait or use restart".into(),
            ));
        }
        if shutdown_timeout.is_zero()
            || self
                .generation
                .as_ref()
                .is_none_or(|old| old.shutdown_timeout.is_zero())
            || self.is_closed()
        {
            return Ok(None);
        }
        let host = Self {
            process: self.process.clone(),
            generation: None,
        };
        host.open_generation(
            true,
            shutdown_timeout,
            Arc::new(move |action| Box::pin(invoke(action))),
        )
        .await
        .map(Some)
    }

    pub(super) async fn open_generation(
        &self,
        staged: bool,
        shutdown_timeout: Duration,
        invoke: Invoker,
    ) -> Result<Self, ClientError> {
        let (stop, mut stopping) = watch::channel(false);
        let (finished, retired) = watch::channel(None);
        let id = {
            let mut endpoints = self.process.endpoints.lock().expect("generation endpoints");
            if self.is_closed() {
                return Err(ClientError::Closed);
            }
            if endpoints.len() >= LIMIT {
                return Err(ClientError::Busy);
            }
            let id = self.next_id()?;
            let shutdown = stopping.clone();
            endpoints.insert(id, Arc::new(move |action| {
                let mut shutdown = shutdown.clone();
                let invoke = invoke.clone();
                Box::pin(async move {
                    tokio::select! {
                        biased;
                        _ = shutdown.wait_for(|s| *s) => Err("plugin generation retired".into()),
                        result = invoke(action) => result,
                    }
                })
            }));
            id
        };
        // Dropping even an unfinished open releases its lease. The host closes
        // a generation's inbox before acknowledging that its SDK loop has exited.
        let host = self.clone();
        tokio::spawn(async move {
            let _ = stopping.wait_for(|s| *s).await;
            let deadline = Instant::now() + shutdown_timeout;
            let timing = RequestTiming::Generation {
                deadline,
                opening: false,
            };
            let closing = host.request(timing, |req| wire::Outgoing::CloseGeneration {
                id: req,
                target: id,
            });
            tokio::pin!(closing);
            let pending = &host.process.retirements_pending;
            let mut timed_out = false;
            let result = tokio::select! {
                result = &mut closing => result,
                _ = tokio::time::sleep_until(deadline) => {
                    // Keep the retired endpoint as a tombstone whose invoke
                    // refuses all RPCs. A non-framework thread may still be
                    // exiting; late control receipts remain valid.
                    timed_out = true;
                    pending.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    let last = host.process.endpoints.lock().expect("generation endpoints").len() == 1;
                    if last {
                        host.process.stop.send_replace(true);
                    } else {
                        finished.send_replace(Some(Err(ClientError::Timeout("retiring previous generation"))));
                    }
                    closing.await
                }
            };
            let reap = {
                let mut endpoints = host.process.endpoints.lock().expect("generation endpoints");
                if result.is_ok() || host.is_closed() || endpoints.len() == 1 {
                    endpoints.remove(&id);
                } else if !timed_out {
                    // A refused close can leave live Python work. Do not
                    // forget its (disabled) endpoint or stage another reload.
                    pending.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                }
                let reap = endpoints.is_empty();
                if reap {
                    host.process.stop.send_replace(true);
                }
                reap
            };
            if timed_out && (result.is_ok() || reap || host.is_closed()) {
                pending.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
            let cleanup = if reap {
                host.exit().await.and_then(|exit| exit.cleanup)
            } else {
                result.map(|_| ())
            };
            if !timed_out || reap {
                finished.send_replace(Some(cleanup));
            }
        });
        let deadline = Instant::now() + self.process.timeouts.startup;
        let timing = RequestTiming::Generation {
            deadline,
            opening: true,
        };
        let response = tokio::time::timeout_at(
            deadline,
            self.request(timing, |req| wire::Outgoing::OpenGeneration {
                id: req,
                target: id,
                staged,
            }),
        )
        .await
        .map_err(|_| ClientError::Timeout("generation startup"))??;
        let startup = response
            .generation_ready
            .ok_or_else(|| ClientError::Protocol("missing generation ready".into()))?;
        Ok(Self {
            process: self.process.clone(),
            generation: Some(Arc::new(Generation {
                id,
                startup,
                lifecycle: Default::default(),
                shutdown_timeout,
                stop,
                finished: retired,
            })),
        })
    }
}
