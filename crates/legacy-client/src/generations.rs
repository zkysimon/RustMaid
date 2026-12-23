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
            let timing = RequestTiming::Generation {
                deadline: Instant::now() + shutdown_timeout,
                opening: false,
            };
            let result = host
                .request(timing, |req| wire::Outgoing::CloseGeneration {
                    id: req,
                    target: id,
                })
                .await;
            let reap = {
                let mut endpoints = host.process.endpoints.lock().expect("generation endpoints");
                endpoints.remove(&id);
                let reap = endpoints.is_empty() || result.is_err();
                if reap {
                    host.process.stop.send_replace(true);
                }
                reap
            };
            let cleanup = if reap {
                host.exit().await.and_then(|exit| exit.cleanup)
            } else {
                Ok(())
            };
            finished.send_replace(Some(cleanup));
        });
        let timing = RequestTiming::Generation {
            deadline: Instant::now() + self.process.timeouts.startup,
            opening: true,
        };
        let response = self
            .request(timing, |req| wire::Outgoing::OpenGeneration {
                id: req,
                target: id,
                staged,
            })
            .await?;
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
