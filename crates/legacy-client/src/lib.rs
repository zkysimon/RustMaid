//! App-side JSON-lines connection to the on-demand Python plugin worker process.
//!
//! Clones share one logical generation. Negotiated generations can share an
//! interpreter process while retaining independent registries and RPC endpoints.
//! A submitted handler can finish and make RPCs after its caller drops the
//! dispatch future. Each connection writes a request at most
//! once and never replays work. A timeout on a submitted dispatch retires the
//! worker because the protocol cannot cancel or confirm its effects.

mod generations;
mod session;
mod startup;
mod wire;

pub use startup::{RegistrationSnapshot, StartupIssue};

use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pagermaid_model::{Action, Event};
pub use pagermaid_router::{Propagation, Registration};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::time::Instant;

const MAX_DISPATCHES: usize = 32;
const MAX_HEARTBEATS: usize = 1;
const MAX_LIFECYCLES: usize = 1;
const MAX_RPCS: usize = 16;
// The host includes the terminating newline in its 16 MiB limit.
const MAX_FRAME: usize = 16 * 1024 * 1024;
const QUEUED_BYTES: usize = 32 * 1024 * 1024;

type RpcFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
type Endpoints = Arc<Mutex<std::collections::HashMap<u64, Invoker>>>;
type Invoker = Arc<dyn Fn(Action) -> RpcFuture + Send + Sync>;

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ClientError {
    #[error("could not start the legacy worker: {0}")]
    Launch(String),
    #[error("legacy worker transport: {0}")]
    Transport(String),
    #[error("invalid legacy worker protocol: {0}")]
    Protocol(String),
    #[error("legacy worker timed out during {0}")]
    Timeout(&'static str),
    #[error("legacy worker is shutting down")]
    Closed,
    #[error("legacy worker is at capacity")]
    Busy,
    #[error("legacy protocol frame exceeds 16 MiB")]
    FrameTooLarge,
    #[error("legacy handler failed: {0}")]
    Remote(String),
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct DispatchResult {
    pub actions: Vec<Action>,
    pub stop: bool,
    #[serde(default)]
    evaluation: Option<String>,
    /// Supplied when the worker distinguishes an SDK filter miss or an explicit continue.
    #[serde(default)]
    pub propagation: Option<Propagation>,
    /// Present only in a negotiated owner-specific unload response.
    #[serde(default)]
    unload: Option<bool>,
    #[serde(default)]
    generation_ready: Option<startup::Startup>,
    #[serde(default)]
    reconcile: Option<ReconcileReceipt>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum ReconcileReceipt {
    Unsupported,
    Planned {
        token: u64,
        snapshot: RegistrationSnapshot,
    },
    Committed {
        applied: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub startup: Duration,
    pub dispatch: Duration,
    pub rpc: Duration,
    pub write: Duration,
    /// Time to exit after EOF before forcefully stopping the process.
    pub shutdown: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            startup: Duration::from_secs(30),
            dispatch: Duration::from_secs(120),
            rpc: Duration::from_secs(60),
            write: Duration::from_secs(15),
            shutdown: Duration::from_secs(2),
        }
    }
}

#[derive(Clone, Copy)]
pub enum WorkerStartup {
    /// Run the facade's startup lifecycle after reporting ready.
    Initial,
    /// Import plugins and report ready, then await a Reloaded lifecycle request.
    StagedReload,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadPhase {
    Startup,
    ReloadPre,
    ReloadRetire,
    Reloaded,
}

#[derive(Clone)]
pub struct LegacyClient {
    process: Arc<Client>,
    generation: Option<Arc<generations::Generation>>,
}

struct Capacity {
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Capacity {
    fn new(slots: usize, bytes: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            bytes: Arc::new(Semaphore::new(bytes)),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RequestTiming {
    Callback(Option<Instant>),
    Heartbeat(Duration),
    Lifecycle,
    Generation { deadline: Instant, opening: bool },
    PluginUnload(Option<Instant>),
    PluginReconcile(Option<Instant>, bool),
}

impl RequestTiming {
    fn callback(budget: Option<Duration>) -> Self {
        Self::Callback(budget.and_then(|duration| Instant::now().checked_add(duration)))
    }
}

struct Lifecycle {
    capacity: Capacity,
    plan: tokio::sync::Mutex<Option<(Option<String>, u64)>>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            capacity: Capacity::new(MAX_LIFECYCLES, 4096),
            plan: Default::default(),
        }
    }
}

struct Client {
    startup: startup::Startup,
    endpoints: Endpoints,
    control: Capacity,
    requests: mpsc::Sender<session::Request>,
    stop: watch::Sender<bool>,
    exit: watch::Receiver<Option<session::Exit>>,
    callbacks: Capacity,
    heartbeats: Capacity,
    lifecycle: Lifecycle,
    next_id: Mutex<u64>,
    retirements_pending: std::sync::atomic::AtomicUsize,
    timeouts: Timeouts,
}

struct UncertainUnload<'a> {
    stop: &'a watch::Sender<bool>,
    armed: bool,
}

impl Drop for UncertainUnload<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.stop.send_replace(true);
        }
    }
}

impl LegacyClient {
    /// Launch PROGRAM --root ROOT and wait for its registration snapshot.
    /// The asynchronous invoker handles each worker RPC on a separate Tokio task.
    pub async fn start<F, Fut>(
        program: impl AsRef<OsStr>,
        root: impl AsRef<Path>,
        invoke: F,
    ) -> Result<Self, ClientError>
    where
        F: Fn(Action) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::start_with_timeouts(program, root, Timeouts::default(), invoke).await
    }

    pub async fn start_with_timeouts<F, Fut>(
        program: impl AsRef<OsStr>,
        root: impl AsRef<Path>,
        timeouts: Timeouts,
        invoke: F,
    ) -> Result<Self, ClientError>
    where
        F: Fn(Action) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::start_generation(program, root, timeouts, WorkerStartup::Initial, invoke).await
    }

    pub async fn start_generation<F, Fut>(
        program: impl AsRef<OsStr>,
        root: impl AsRef<Path>,
        timeouts: Timeouts,
        startup: WorkerStartup,
        invoke: F,
    ) -> Result<Self, ClientError>
    where
        F: Fn(Action) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let mut command = Command::new(program);
        // Keep PROGRAM --root ROOT compatible with workers using the original handshake.
        const STAGED: &str = "PAGERMAID_LEGACY_STAGED_RELOAD";
        match startup {
            WorkerStartup::Initial => command.env_remove(STAGED),
            WorkerStartup::StagedReload => command.env(STAGED, "1"),
        };
        // Operators of main-thread-only Python plugins can select the original
        // single-generation worker. Older workers ignore this negotiation.
        if std::env::var_os("PAGERMAID_LEGACY_GENERATIONS").is_none() {
            command.env("PAGERMAID_LEGACY_GENERATIONS", "1");
        }
        let child = command
            .arg("--root")
            .arg(root.as_ref())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| ClientError::Launch(error.to_string()))?;

        let (requests, receiver) = mpsc::channel(MAX_DISPATCHES + MAX_HEARTBEATS + MAX_LIFECYCLES);
        let (stop, stopping) = watch::channel(false);
        let (finished, exit) = watch::channel(None);
        let staged = matches!(startup, WorkerStartup::StagedReload);
        let (ready, startup) = oneshot::channel();
        let invoke: Invoker = Arc::new(move |action| Box::pin(invoke(action)));
        let endpoints = Endpoints::default();
        let worker = session::Worker::new(receiver, invoke.clone(), endpoints.clone(), timeouts);

        // Dropping the startup future also drops the last stop sender. The
        // supervisor owns the process until it has been stopped and reaped.
        tokio::spawn(worker.supervise(child, ready, stopping, finished));
        let hello = startup.await.map_err(|_| ClientError::Closed)??;
        let hosted = hello.generation_host_v1;
        let client = Self {
            process: Arc::new(Client {
                startup: hello,
                endpoints,
                control: Capacity::new(generations::LIMIT * 2, 65536),
                requests,
                stop,
                exit,
                callbacks: Capacity::new(MAX_DISPATCHES, QUEUED_BYTES),
                // Keep room for two generation-tagged pings during a flush.
                heartbeats: Capacity::new(MAX_HEARTBEATS, 256),
                lifecycle: Lifecycle::default(),
                next_id: Mutex::new(1),
                retirements_pending: std::sync::atomic::AtomicUsize::new(0),
                timeouts,
            }),
            generation: None,
        };
        if hosted {
            client
                .open_generation(staged, timeouts.shutdown, invoke)
                .await
        } else {
            Ok(client)
        }
    }

    fn lifecycle(&self) -> &Lifecycle {
        self.generation
            .as_ref()
            .map_or(&self.process.lifecycle, |g| &g.lifecycle)
    }

    fn startup(&self) -> &startup::Startup {
        self.generation
            .as_ref()
            .map_or(&self.process.startup, |g| &g.startup)
    }

    pub fn resident(&self) -> bool {
        self.generation.is_some()
    }

    pub fn pending_retirements(&self) -> bool {
        self.process
            .retirements_pending
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
    }

    /// True when two logical generations are hosted by the same interpreter.
    pub fn shares_process(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.process, &other.process)
    }

    pub fn registrations(&self) -> &[Registration] {
        &self.startup().registrations
    }

    /// Per-plugin startup failures in wire order. An omitted issues list is
    /// empty. Strict loaders can check this slice before publishing the routes.
    /// The client accepts up to 4,096 issues, with 1 KiB per plugin ID and
    /// 16 KiB per error message, within the overall ready-frame limit.
    pub fn issues(&self) -> &[StartupIssue] {
        &self.startup().issues
    }

    /// True once this generation stops accepting work, including during cleanup.
    pub fn is_closed(&self) -> bool {
        *self.process.stop.borrow()
            || self.process.requests.is_closed()
            || self.generation.as_ref().is_some_and(|g| *g.stop.borrow())
    }

    /// Queue one invocation. Busy means the frame was never submitted.
    /// A transport failure or timeout can leave its remote outcome unknown.
    pub async fn dispatch(
        &self,
        plugin: &str,
        handler: &str,
        event: &Event,
    ) -> Result<DispatchResult, ClientError> {
        self.dispatch_matched(plugin, handler, event, None, None)
            .await
    }

    /// Pass the router's matched prefix and command spelling alongside the
    /// original event. Supply both for a command match, or neither for a listener.
    pub async fn dispatch_matched(
        &self,
        plugin: &str,
        handler: &str,
        event: &Event,
        matched_prefix: Option<&str>,
        matched_command: Option<&str>,
    ) -> Result<DispatchResult, ClientError> {
        self.dispatch_with_packet(
            plugin,
            handler,
            event,
            (matched_prefix, matched_command),
            None,
            Some(self.process.timeouts.dispatch),
        )
        .await
    }

    /// Invoke one handler for a delivery previously identified by the caller.
    /// Reuse its packet ID for observation and all handlers of this input.
    pub async fn dispatch_packet(
        &self,
        plugin: &str,
        handler: &str,
        event: &Event,
        matched_prefix: Option<&str>,
        matched_command: Option<&str>,
        packet_id: u64,
    ) -> Result<DispatchResult, ClientError> {
        self.dispatch_packet_with_timeout(
            plugin,
            handler,
            event,
            matched_prefix,
            matched_command,
            packet_id,
            Some(self.process.timeouts.dispatch),
        )
        .await
    }

    /// Apply the caller's callback budget to this invocation, including queue
    /// time. None lets it await future events until completion or worker exit.
    /// Pipe writes and RPC invocations retain their independent deadlines.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_packet_with_timeout(
        &self,
        plugin: &str,
        handler: &str,
        event: &Event,
        matched_prefix: Option<&str>,
        matched_command: Option<&str>,
        packet_id: u64,
        budget: Option<Duration>,
    ) -> Result<DispatchResult, ClientError> {
        self.dispatch_with_packet(
            plugin,
            handler,
            event,
            (matched_prefix, matched_command),
            Some(packet_id),
            budget,
        )
        .await
    }

    async fn dispatch_with_packet(
        &self,
        plugin: &str,
        handler: &str,
        event: &Event,
        matched: (Option<&str>, Option<&str>),
        packet_id: Option<u64>,
        budget: Option<Duration>,
    ) -> Result<DispatchResult, ClientError> {
        let (matched_prefix, matched_command) = matched;
        if matched_prefix.is_some() != matched_command.is_some() {
            return Err(ClientError::Protocol(
                "matched_prefix and matched_command must be paired".into(),
            ));
        }
        self.request(RequestTiming::callback(budget), |id| {
            wire::Outgoing::Dispatch {
                id,
                packet_id,
                plugin,
                handler,
                event,
                matched_prefix,
                matched_command,
            }
        })
        .await
    }

    pub async fn set_language(&self, name: &str) -> Result<(), ClientError> {
        let call = self.request(RequestTiming::Lifecycle, |id| wire::Outgoing::Language {
            id,
            name,
        });
        tokio::time::timeout(self.process.timeouts.startup, call)
            .await
            .map_err(|_| ClientError::Timeout("language change"))??;
        Ok(())
    }

    /// Only the parent can issue this request after matching the owner's original command.
    pub async fn evaluate(
        &self,
        event: &Event,
        packet_id: u64,
        code: &str,
    ) -> Result<String, ClientError> {
        self.request(RequestTiming::callback(None), |id| {
            wire::Outgoing::Evaluate {
                id,
                packet_id,
                event,
                code,
            }
        })
        .await?
        .evaluation
        .ok_or_else(|| ClientError::Protocol("missing evaluation result".into()))
    }

    /// Deliver an update to the worker's conversation waiters.
    pub async fn observe(&self, event: &Event) -> Result<DispatchResult, ClientError> {
        self.observe_with_packet(event, None).await
    }

    /// Observe one delivery. The caller supplies a fresh packet ID for each
    /// input, even when consecutive events have identical contents.
    pub async fn observe_packet(
        &self,
        event: &Event,
        packet_id: u64,
    ) -> Result<DispatchResult, ClientError> {
        self.observe_with_packet(event, Some(packet_id)).await
    }

    async fn observe_with_packet(
        &self,
        event: &Event,
        packet_id: Option<u64>,
    ) -> Result<DispatchResult, ClientError> {
        self.request(
            RequestTiming::callback(Some(self.process.timeouts.dispatch)),
            |id| wire::Outgoing::Observe {
                id,
                packet_id,
                event,
            },
        )
        .await
    }

    /// Await a lifecycle hook on the worker loop alongside pending callbacks and RPCs.
    pub async fn reload_phase(&self, phase: ReloadPhase) -> Result<(), ClientError> {
        if !self.startup().reload_hooks {
            return Ok(());
        }
        // Keep the predecessor serving if its pre-hook takes too long. Its one
        // dedicated slot stays charged until the hook answers or the worker exits.
        let hook = self.request(RequestTiming::Lifecycle, |id| wire::Outgoing::Lifecycle {
            id,
            phase,
        });
        let response = tokio::time::timeout(self.process.timeouts.startup, hook)
            .await
            .map_err(|_| ClientError::Timeout("lifecycle hook"))??;
        if !response.actions.is_empty()
            || response.stop
            || response.propagation.is_some()
            || response.unload.is_some()
        {
            return Err(ClientError::Protocol(
                "expected an empty lifecycle result".into(),
            ));
        }
        Ok(())
    }

    /// Ask whether this worker can conservatively retire this owner. Older
    /// workers and temporarily busy workers may decline without mutation.
    pub async fn plan_unload(&self, owner: &str) -> Result<bool, ClientError> {
        self.plugin_unload(owner, false).await
    }

    /// Commit the immediately preceding unload plan for this owner. A false
    /// receipt means no mutation occurred. A lost/invalid commit receipt is
    /// uncertain, so close admission to this worker and let the app restore
    /// the authoritative disk state before building a fresh generation.
    pub async fn commit_unload(&self, owner: &str) -> Result<bool, ClientError> {
        self.plugin_unload(owner, true).await
    }

    async fn plugin_unload(&self, owner: &str, commit: bool) -> Result<bool, ClientError> {
        if !self.startup().plugin_unload_v1 {
            return Ok(false);
        }
        if owner.is_empty()
            || owner.len() > 1024
            || owner.contains(['.', '/', '\\', ':'])
            || owner.chars().any(char::is_control)
        {
            return Err(ClientError::Protocol("invalid legacy unload owner".into()));
        }
        // Unlike a normal pre-hook, a control operation has a hard deadline:
        // a submitted commit must never be retried against an uncertain worker.
        let mut uncertain = UncertainUnload {
            stop: &self.process.stop,
            armed: commit,
        };
        let response = self
            .request(
                RequestTiming::PluginUnload(
                    Instant::now().checked_add(self.process.timeouts.startup),
                ),
                |id| wire::Outgoing::PluginUnload { id, owner, commit },
            )
            .await
            .and_then(|response| {
                if !response.actions.is_empty() || response.stop || response.propagation.is_some() {
                    Err(ClientError::Protocol(
                        "invalid plugin unload receipt".into(),
                    ))
                } else {
                    response.unload.ok_or_else(|| {
                        ClientError::Protocol("missing plugin unload receipt".into())
                    })
                }
            });
        if response.is_ok() {
            uncertain.armed = false;
        }
        response
    }

    /// Prepare one source replacement, installation, or retirement without
    /// changing the live worker's registrations. Hold the app's mutation lock
    /// through the matching commit. An older or ineligible worker returns None.
    pub async fn plan_reconcile(
        &self,
        owner: &str,
    ) -> Result<Option<RegistrationSnapshot>, ClientError> {
        if !self.startup().plugin_reconcile_v1 {
            return Ok(None);
        }
        check_reconcile_owner(owner)?;
        let mut pending = self.lifecycle().plan.lock().await;
        *pending = None;
        let response = self
            .request(
                RequestTiming::PluginReconcile(
                    Instant::now().checked_add(self.process.timeouts.startup),
                    false,
                ),
                |id| wire::Outgoing::PluginReconcile {
                    id,
                    owner,
                    token: None,
                },
            )
            .await?;
        let receipt = reconcile_receipt(response)?;
        match receipt {
            ReconcileReceipt::Unsupported => Ok(None),
            ReconcileReceipt::Planned { token, snapshot } => {
                *pending = Some((Some(owner.to_owned()), token));
                Ok(Some(snapshot))
            }
            _ => Err(ClientError::Protocol(
                "invalid plugin reconcile plan receipt".into(),
            )),
        }
    }

    /// Commit solely the plan returned to this client. A false receipt
    /// promises no live change; an uncertain response closes the worker.
    pub async fn commit_reconcile(&self, owner: &str) -> Result<bool, ClientError> {
        if !self.startup().plugin_reconcile_v1 {
            return Ok(false);
        }
        check_reconcile_owner(owner)?;
        let mut pending = self.lifecycle().plan.lock().await;
        let Some((planned_owner, token)) = pending.take() else {
            return Ok(false);
        };
        if planned_owner.as_deref() != Some(owner) {
            return Ok(false);
        }
        let mut uncertain = UncertainUnload {
            stop: &self.process.stop,
            armed: true,
        };
        let response = self
            .request(
                RequestTiming::PluginReconcile(
                    Instant::now().checked_add(self.process.timeouts.startup),
                    true,
                ),
                |id| wire::Outgoing::PluginReconcile {
                    id,
                    owner,
                    token: Some(token),
                },
            )
            .await
            .and_then(reconcile_receipt)
            .and_then(|receipt| match receipt {
                ReconcileReceipt::Committed { applied } => Ok(applied),
                _ => Err(ClientError::Protocol(
                    "invalid plugin reconcile commit receipt".into(),
                )),
            });
        if response.is_ok() {
            uncertain.armed = false;
        }
        response
    }

    /// Prepare a pure, whole-table same-worker reconciliation. The caller
    /// must hold the app mutation lock until its matching commit completes.
    pub async fn plan_reconcile_all(&self) -> Result<Option<RegistrationSnapshot>, ClientError> {
        if !self.startup().plugin_reconcile_all_v1 {
            return Ok(None);
        }
        let mut pending = self.lifecycle().plan.lock().await;
        *pending = None;
        let response = self
            .request(
                RequestTiming::PluginReconcile(
                    Instant::now().checked_add(self.process.timeouts.startup),
                    false,
                ),
                |id| wire::Outgoing::PluginReconcileAll { id, token: None },
            )
            .await?;
        match reconcile_receipt(response)? {
            ReconcileReceipt::Unsupported => Ok(None),
            ReconcileReceipt::Planned { token, snapshot } => {
                *pending = Some((None, token));
                Ok(Some(snapshot))
            }
            _ => Err(ClientError::Protocol(
                "invalid global reconcile plan receipt".into(),
            )),
        }
    }

    /// A global token cannot be used for an owner-specific commit (or vice
    /// versa). False guarantees no mutation; an uncertain commit closes the
    /// worker and is never retried against that process.
    pub async fn commit_reconcile_all(&self) -> Result<bool, ClientError> {
        if !self.startup().plugin_reconcile_all_v1 {
            return Ok(false);
        }
        let mut pending = self.lifecycle().plan.lock().await;
        let Some((None, token)) = pending.take() else {
            return Ok(false);
        };
        let mut uncertain = UncertainUnload {
            stop: &self.process.stop,
            armed: true,
        };
        let response = self
            .request(
                RequestTiming::PluginReconcile(
                    Instant::now().checked_add(self.process.timeouts.startup),
                    true,
                ),
                |id| wire::Outgoing::PluginReconcileAll {
                    id,
                    token: Some(token),
                },
            )
            .await
            .and_then(reconcile_receipt)
            .and_then(|receipt| match receipt {
                ReconcileReceipt::Committed { applied } => Ok(applied),
                _ => Err(ClientError::Protocol(
                    "invalid global reconcile commit receipt".into(),
                )),
            });
        if response.is_ok() {
            uncertain.armed = false;
        }
        response
    }

    /// Probe the worker's event loop on one reserved slot. A concurrent probe
    /// can return Busy. The reply deadline starts when the ping has been written.
    /// A missed reply retires the generation even if the caller stops waiting.
    pub async fn heartbeat(&self, timeout: Duration) -> Result<(), ClientError> {
        let result = self
            .request(RequestTiming::Heartbeat(timeout), |id| {
                wire::Outgoing::Ping { id }
            })
            .await;
        if result.is_err() && self.process.requests.is_closed() {
            let exit = self.exit().await?;
            exit.cleanup?;
            return Err(exit.cause);
        }
        result.map(|_| ())
    }

    fn next_id(&self) -> Result<u64, ClientError> {
        let mut next = self.process.next_id.lock().expect("dispatch ID lock");
        let id = *next;
        *next = id
            .checked_add(1)
            .ok_or_else(|| ClientError::Protocol("dispatch ID space exhausted".into()))?;
        Ok(id)
    }

    async fn request<'a>(
        &self,
        timing: RequestTiming,
        message: impl FnOnce(u64) -> wire::Outgoing<'a>,
    ) -> Result<DispatchResult, ClientError> {
        let client = &self.process;
        // Preserve the supervisor's transport/protocol error on an unexpected exit.
        if *client.stop.borrow() || self.generation.as_ref().is_some_and(|g| *g.stop.borrow()) {
            return Err(ClientError::Closed);
        }
        if let Some(exit) = &*client.exit.borrow() {
            return Err(exit.cause.clone());
        }
        let capacity = match timing {
            RequestTiming::Callback(_) => &client.callbacks,
            RequestTiming::Heartbeat(_) => &client.heartbeats,
            RequestTiming::Generation { .. } => &client.control,
            RequestTiming::Lifecycle
            | RequestTiming::PluginUnload(_)
            | RequestTiming::PluginReconcile(_, _) => &self.lifecycle().capacity,
        };
        let slot = capacity
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ClientError::Busy)?;
        let id = self.next_id()?;
        let generation = self.generation.as_ref().map(|g| g.id);
        let frame = wire::Frame::encode(&message(id), generation, &capacity.bytes)?;
        let (reply, result) = oneshot::channel();
        let request = session::Request {
            generation,
            id,
            frame,
            reply,
            timing,
            slot,
        };
        if let RequestTiming::Generation { deadline, .. } = timing {
            tokio::time::timeout_at(deadline, client.requests.send(request))
                .await
                .map_err(|_| ClientError::Timeout("generation control queue"))?
                .map_err(|_| ClientError::Closed)?;
        } else if let Err(error) = client.requests.try_send(request) {
            return match error {
                mpsc::error::TrySendError::Full(_) => Err(ClientError::Busy),
                mpsc::error::TrySendError::Closed(_) => Err(self.exit().await?.cause),
            };
        }
        match result.await {
            Ok(result) => result,
            Err(_) => Err(self.exit().await?.cause),
        }
    }

    /// Stop this generation. Retirement of the last generation also reaps
    /// the process. All clones observe the same cleanup.
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        if let Some(generation) = &self.generation {
            return generation.shutdown().await;
        }
        self.process.stop.send_replace(true);
        self.exit().await?.cleanup
    }

    async fn exit(&self) -> Result<session::Exit, ClientError> {
        let mut exit = self.process.exit.clone();
        let status = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| ClientError::Closed)?;
        Ok(status.as_ref().expect("waited for worker exit").clone())
    }
}

fn check_reconcile_owner(owner: &str) -> Result<(), ClientError> {
    if owner.is_empty()
        || owner.len() > 1024
        || owner.contains(['.', '/', '\\', ':'])
        || owner.chars().any(char::is_control)
    {
        return Err(ClientError::Protocol(
            "invalid legacy reconcile owner".into(),
        ));
    }
    Ok(())
}

fn reconcile_receipt(response: DispatchResult) -> Result<ReconcileReceipt, ClientError> {
    if !response.actions.is_empty()
        || response.stop
        || response.propagation.is_some()
        || response.unload.is_some()
    {
        return Err(ClientError::Protocol(
            "invalid plugin reconcile receipt".into(),
        ));
    }
    response
        .reconcile
        .ok_or_else(|| ClientError::Protocol("missing plugin reconcile receipt".into()))
}
