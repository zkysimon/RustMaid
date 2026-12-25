use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::startup::Startup;
use crate::wire::{Frame, Incoming, Reader};
use crate::{
    ClientError, DispatchResult, Endpoints, Invoker, ReconcileReceipt, RequestTiming, Timeouts,
    MAX_DISPATCHES, MAX_RPCS, QUEUED_BYTES,
};

type Response = oneshot::Sender<Result<DispatchResult, ClientError>>;
type Ready = oneshot::Sender<Result<Startup, ClientError>>;
const MAX_WRITES: usize = MAX_DISPATCHES + 2 * MAX_RPCS;
const RPC_ID_WINDOW: usize = 1024;

pub(crate) struct Request {
    pub generation: Option<u64>,
    pub id: u64,
    pub frame: Frame,
    pub reply: Response,
    pub timing: RequestTiming,
    pub slot: OwnedSemaphorePermit,
}

struct Pending {
    generation: Option<u64>,
    generation_control: Option<bool>,
    reply: Response,
    deadline: Option<Instant>,
    heartbeat_timeout: Option<Duration>,
    sent: bool,
    unload: bool,
    reconcile: Option<bool>,
    // Keep capacity charged until the child answers even if the caller goes away.
    slot: OwnedSemaphorePermit,
}

#[derive(Clone, Copy)]
enum WriteKind {
    Callback(u64),
    Ping(u64),
    RpcReply,
}

impl WriteKind {
    fn request_id(self) -> Option<u64> {
        match self {
            Self::Callback(id) | Self::Ping(id) => Some(id),
            Self::RpcReply => None,
        }
    }
}

struct Write {
    frame: Frame,
    offset: usize,
    kind: WriteKind,
    deadline: Option<Instant>,
}

#[derive(Clone)]
pub(crate) struct Exit {
    pub cause: ClientError,
    pub cleanup: Result<(), ClientError>,
}

pub(crate) struct Worker {
    requests: mpsc::Receiver<Request>,
    pending: HashMap<u64, Pending>,
    writes: VecDeque<Write>,
    reply_bytes: Arc<Semaphore>,
    invoke: Invoker,
    endpoints: Endpoints,
    hosted: bool,
    rpcs: JoinSet<Result<Frame, ClientError>>,
    // The host allocates increasing IDs. Allow reordering while retaining
    // bounded replay protection, including after an RPC is already complete.
    rpc_ids: BTreeSet<u64>,
    retired_through: Option<u64>,
    timeouts: Timeouts,
}

impl Worker {
    pub fn new(
        requests: mpsc::Receiver<Request>,
        invoke: Invoker,
        endpoints: Endpoints,
        timeouts: Timeouts,
    ) -> Self {
        Self {
            requests,
            pending: HashMap::new(),
            writes: VecDeque::new(),
            // Dispatch backpressure must leave room for replies to side effects
            // that the invoker has already performed.
            reply_bytes: Arc::new(Semaphore::new(QUEUED_BYTES)),
            invoke,
            endpoints,
            hosted: false,
            rpcs: JoinSet::new(),
            rpc_ids: BTreeSet::new(),
            retired_through: None,
            timeouts,
        }
    }

    pub async fn supervise(
        mut self,
        mut child: Child,
        ready: Ready,
        mut stop: watch::Receiver<bool>,
        finished: watch::Sender<Option<Exit>>,
    ) {
        let mut ready = Some(ready);
        let input = child.stdin.take().expect("piped stdin");
        let output = Reader::new(child.stdout.take().expect("piped stdout"));
        let cause = tokio::select! {
            biased;
            _ = stop.changed() => ClientError::Closed,
            result = self.run(input, output, &mut ready) => result.err().unwrap_or(ClientError::Closed),
            error = exited_with_open_pipe(&mut child) => error,
        };
        // Both pipe handles have been dropped. Stop all work for this generation.
        self.requests.close();
        self.rpcs.abort_all();
        self.writes.clear();
        for (_, pending) in self.pending.drain() {
            let _ = pending.reply.send(Err(cause.clone()));
        }
        while let Some(request) = self.requests.recv().await {
            let _ = request.reply.send(Err(cause.clone()));
        }

        let (cleanup, joined) = tokio::join!(
            reap(child, cause == ClientError::Closed, self.timeouts.shutdown),
            timeout(Duration::from_secs(5), self.rpcs.shutdown()),
        );
        let cleanup =
            cleanup.and(joined.map_err(|_| ClientError::Timeout("stopping RPC invocations")));
        drop(self);
        if let Some(ready) = ready {
            let _ = ready.send(Err(cause.clone()));
        }
        finished.send_replace(Some(Exit { cause, cleanup }));
    }

    async fn run(
        &mut self,
        mut input: ChildStdin,
        mut output: Reader<ChildStdout>,
        ready: &mut Option<Ready>,
    ) -> Result<(), ClientError> {
        let startup = timeout(self.timeouts.startup, output.read::<Startup>())
            .await
            .map_err(|_| ClientError::Timeout("startup"))??;
        self.hosted = startup.generation_host_v1;
        ready
            .take()
            .expect("single handshake")
            .send(Ok(startup))
            .map_err(|_| ClientError::Closed)?;

        loop {
            let now = Instant::now();
            self.discard_unsent(now);
            let response_deadline = self
                .pending
                .values()
                .filter_map(|entry| {
                    let stage = if entry.heartbeat_timeout.is_some() {
                        "heartbeat"
                    } else {
                        "dispatch"
                    };
                    entry.deadline.map(|deadline| (deadline, stage))
                })
                .min();
            if let Some((_, stage)) = response_deadline.filter(|(deadline, _)| *deadline <= now) {
                return Err(ClientError::Timeout(stage));
            }
            let write_deadline = self.writes.iter().filter_map(|write| write.deadline).min();
            if write_deadline.is_some_and(|deadline| deadline <= now) {
                return Err(ClientError::Timeout("pipe write"));
            }
            let deadline = response_deadline
                .map(|(deadline, _)| deadline)
                .into_iter()
                .chain(write_deadline)
                .min();
            let chunk = self
                .writes
                .front()
                .map(|w| &w.frame.bytes[w.offset..])
                .unwrap_or_default();
            // read_until keeps its prefix and write reports each committed slice.
            // RPC/dispatch completions can interrupt either without losing bytes.
            tokio::select! {
                message = output.read() => self.receive(message?)?,
                request = self.requests.recv() => match request {
                    Some(request) => self.accept(request),
                    None => return Ok(()),
                },
                progress = write_step(&mut input, chunk), if !self.writes.is_empty() => {
                    match progress? {
                        WriteProgress::Bytes(count) => self.advance(count),
                        WriteProgress::Flushed => { self.writes.pop_front(); }
                    }
                }
                completed = self.rpcs.join_next(), if !self.rpcs.is_empty() => {
                    let frame = completed.expect("nonempty RPC set")
                        .map_err(|error| ClientError::Transport(format!("RPC invoker task: {error}")))??;
                    self.enqueue_rpc(frame)?;
                }
                _ = wait_until(deadline) => {}
            }
        }
    }

    fn accept(&mut self, request: Request) {
        if request.reply.is_closed() {
            return;
        }
        let (kind, deadline, heartbeat_timeout) = match request.timing {
            RequestTiming::Callback(deadline)
            | RequestTiming::PluginUnload(deadline)
            | RequestTiming::PluginReconcile(deadline, _) => {
                (WriteKind::Callback(request.id), deadline, None)
            }
            // Hosted generations have independent deadlines. A timed-out
            // old generation must not terminate an otherwise live interpreter.
            // The generation owner handles its deadline; a sent control frame
            // retains its bounded pending slot until its eventual receipt.
            RequestTiming::Generation { .. } => (WriteKind::Callback(request.id), None, None),
            RequestTiming::Lifecycle => (WriteKind::Callback(request.id), None, None),
            RequestTiming::Heartbeat(timeout) => (WriteKind::Ping(request.id), None, Some(timeout)),
        };
        if matches!(kind, WriteKind::Callback(_))
            && !matches!(request.timing, RequestTiming::Generation { .. })
            && self.regular_queue_full()
        {
            let _ = request.reply.send(Err(ClientError::Busy));
            return;
        }
        self.pending.insert(
            request.id,
            Pending {
                generation: request.generation,
                generation_control: match request.timing {
                    RequestTiming::Generation { opening, .. } => Some(opening),
                    _ => None,
                },
                reply: request.reply,
                deadline,
                heartbeat_timeout,
                sent: false,
                unload: matches!(request.timing, RequestTiming::PluginUnload(_)),
                reconcile: match request.timing {
                    RequestTiming::PluginReconcile(_, commit) => Some(commit),
                    _ => None,
                },
                slot: request.slot,
            },
        );
        self.enqueue(request.frame, kind);
    }

    fn regular_queue_full(&self) -> bool {
        self.writes
            .iter()
            .filter(|write| !matches!(write.kind, WriteKind::Ping(_)))
            .count()
            >= MAX_WRITES
    }

    fn enqueue(&mut self, frame: Frame, kind: WriteKind) {
        let write = Write {
            frame,
            offset: 0,
            kind,
            deadline: Instant::now().checked_add(self.timeouts.write),
        };
        if matches!(kind, WriteKind::Ping(_)) {
            // A probe may pass queued frames. A partially written frame or a
            // pending flush still owns the pipe until its bytes are committed.
            let index = usize::from(self.writes.front().is_some_and(|front| front.offset > 0));
            self.writes.insert(index, write);
        } else {
            self.writes.push_back(write);
        }
    }

    fn discard_unsent(&mut self, now: Instant) {
        self.writes.retain(|write| {
            let Some(id) = write.kind.request_id().filter(|_| write.offset == 0) else {
                return true;
            };
            let entry = &self.pending[&id];
            let expired = entry.deadline.is_some_and(|deadline| deadline <= now);
            if entry.reply.is_closed() || expired {
                let entry = self.pending.remove(&id).expect("queued dispatch");
                let _ = entry
                    .reply
                    .send(Err(ClientError::Timeout("dispatch queue")));
                return false;
            }
            true
        });
    }

    fn advance(&mut self, count: usize) {
        let write = self.writes.front_mut().expect("writing queued frame");
        write.offset += count;
        if write.offset == write.frame.bytes.len() {
            if let Some(id) = write.kind.request_id() {
                let entry = self.pending.get_mut(&id).expect("queued request");
                entry.sent = true;
                if let Some(timeout) = entry.heartbeat_timeout {
                    entry.deadline = Instant::now().checked_add(timeout);
                }
            }
        }
    }

    fn receive(&mut self, message: Incoming) -> Result<(), ClientError> {
        match message {
            Incoming::GenerationExited { generation } => Err(ClientError::Transport(format!(
                "plugin generation {generation} exited unexpectedly"
            ))),
            Incoming::Ready => Err(ClientError::Protocol("duplicate ready frame".into())),
            Incoming::Result {
                id,
                generation,
                output,
            } => self.complete(id, generation, Ok(output)),
            Incoming::Error {
                id,
                generation,
                error,
            } => self.complete(id, generation, Err(ClientError::Remote(error))),
            Incoming::Rpc {
                id,
                generation,
                action,
            } => {
                if self.retired_through.is_some_and(|last| id <= last) || !self.rpc_ids.insert(id) {
                    return Err(ClientError::Protocol(format!(
                        "duplicate or stale RPC ID {id}"
                    )));
                }
                if self.rpc_ids.len() > RPC_ID_WINDOW {
                    self.retired_through = self.rpc_ids.pop_first();
                }
                if self.rpcs.len() >= MAX_RPCS {
                    let result = Err("too many concurrent worker RPCs".into());
                    let frame = Frame::rpc_reply(id, generation, result, &self.reply_bytes)?;
                    return self.enqueue_rpc(frame);
                }
                let invoke = match (self.hosted, generation) {
                    (false, None) => self.invoke.clone(),
                    (true, Some(generation)) => self
                        .endpoints
                        .lock()
                        .expect("generation endpoints")
                        .get(&generation)
                        .cloned()
                        .ok_or_else(|| {
                            ClientError::Protocol("RPC from unknown generation".into())
                        })?,
                    _ => return Err(ClientError::Protocol("unexpected RPC generation".into())),
                };
                let limit = self.timeouts.rpc;
                let budget = self.reply_bytes.clone();
                self.rpcs.spawn(async move {
                    let result = timeout(limit, invoke(action))
                        .await
                        .unwrap_or_else(|_| Err("worker RPC timed out; outcome unknown".into()));
                    Frame::rpc_reply(id, generation, result, &budget)
                });
                Ok(())
            }
        }
    }

    fn complete(
        &mut self,
        id: u64,
        generation: Option<u64>,
        result: Result<DispatchResult, ClientError>,
    ) -> Result<(), ClientError> {
        let Some(entry) = self
            .pending
            .get(&id)
            .filter(|entry| entry.sent && entry.generation == generation)
        else {
            return Err(ClientError::Protocol(format!(
                "unexpected request result ID {id}"
            )));
        };
        if result.as_ref().is_ok_and(|out| {
            out.generation_ready.is_some() != (entry.generation_control == Some(true))
                || (entry.generation_control.is_some()
                    && (!out.actions.is_empty() || out.stop || out.propagation.is_some()))
        }) {
            return Err(ClientError::Protocol(
                "unexpected generation receipt".into(),
            ));
        }
        if result
            .as_ref()
            .is_ok_and(|output| output.unload.is_some() != entry.unload)
        {
            return Err(ClientError::Protocol(
                "unexpected plugin unload receipt".into(),
            ));
        }
        if result
            .as_ref()
            .is_ok_and(|output| match (&output.reconcile, entry.reconcile) {
                (None, None) => false,
                (Some(ReconcileReceipt::Unsupported), Some(false)) => false,
                (Some(ReconcileReceipt::Planned { token, .. }), Some(false)) => *token != id,
                (Some(ReconcileReceipt::Committed { .. }), Some(true)) => false,
                _ => true,
            })
        {
            return Err(ClientError::Protocol(
                "unexpected plugin reconcile receipt".into(),
            ));
        }
        if entry.reconcile.is_some()
            && result.as_ref().is_ok_and(|output| {
                !output.actions.is_empty() || output.stop || output.propagation.is_some()
            })
        {
            return Err(ClientError::Protocol(
                "invalid plugin reconcile receipt".into(),
            ));
        }
        if entry.heartbeat_timeout.is_some()
            && result.as_ref().is_ok_and(|output| {
                !output.actions.is_empty() || output.stop || output.propagation.is_some()
            })
        {
            return Err(ClientError::Protocol(
                "expected an empty heartbeat result".into(),
            ));
        }
        let pending = self.pending.remove(&id).expect("matched request");
        // The next probe can be issued as soon as this reply wakes its caller.
        drop(pending.slot);
        let _ = pending.reply.send(result);
        Ok(())
    }

    fn enqueue_rpc(&mut self, frame: Frame) -> Result<(), ClientError> {
        if self.regular_queue_full() {
            return Err(ClientError::Transport(
                "worker is not draining RPC replies".into(),
            ));
        }
        self.enqueue(frame, WriteKind::RpcReply);
        Ok(())
    }
}

enum WriteProgress {
    Bytes(usize),
    Flushed,
}

async fn write_step(input: &mut ChildStdin, chunk: &[u8]) -> Result<WriteProgress, ClientError> {
    let transport = |error: std::io::Error| ClientError::Transport(error.to_string());
    if chunk.is_empty() {
        // Windows ChildStdin can report bytes accepted before its background
        // pipe write finishes. Keep the frame deadline active through flush.
        input.flush().await.map_err(transport)?;
        return Ok(WriteProgress::Flushed);
    }
    match input.write(chunk).await.map_err(transport)? {
        0 => Err(ClientError::Transport("worker closed stdin".into())),
        count => Ok(WriteProgress::Bytes(count)),
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn exited_with_open_pipe(child: &mut Child) -> ClientError {
    match child.wait().await {
        Ok(status) => {
            // Normally stdout now delivers any final frames followed by EOF.
            // A descendant may retain stdout after the actual worker has exited.
            sleep(Duration::from_millis(250)).await;
            ClientError::Transport(format!("worker exited with {status}"))
        }
        Err(error) => ClientError::Transport(error.to_string()),
    }
}

async fn reap(mut child: Child, graceful: bool, grace: Duration) -> Result<(), ClientError> {
    let io_error = |error: std::io::Error| ClientError::Transport(error.to_string());
    if graceful {
        if let Ok(status) = timeout(grace, child.wait()).await {
            return status.map(|_| ()).map_err(io_error);
        }
    }
    if child.try_wait().map_err(io_error)?.is_none() {
        if let Err(error) = child.start_kill() {
            // The process can exit between try_wait and the kill syscall.
            if child.try_wait().map_err(io_error)?.is_none() {
                return Err(io_error(error));
            }
        }
    }
    timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| ClientError::Timeout("reaping worker"))?
        .map(|_| ())
        .map_err(io_error)
}
