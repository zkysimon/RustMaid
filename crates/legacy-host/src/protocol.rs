use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use base64::{engine::general_purpose::STANDARD, Engine};
use pagermaid_model::{Action, Event};
use pyo3::exceptions::{PyKeyError, PyPermissionError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyList};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::packet_key::PacketKey;
use crate::tl::{self, Dialect};

pub(crate) mod generations;
mod web_lifecycle;

const MAX_FRAME: u64 = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct Output {
    next_rpc: Arc<Mutex<u64>>,
    generation: Option<u64>,
    sender: mpsc::Sender<Option<Vec<u8>>>,
    thread: Arc<Mutex<Option<thread::JoinHandle<io::Result<()>>>>>,
}

impl Output {
    pub fn new(file: File) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<Option<Vec<u8>>>();
        let thread = thread::Builder::new()
            .name("protocol-writer".into())
            .spawn(move || {
                let mut stdout = BufWriter::new(file);
                while let Ok(Some(frame)) = receiver.recv() {
                    stdout.write_all(&frame)?;
                    stdout.flush()?;
                }
                Ok(())
            })?;
        Ok(Self {
            next_rpc: Arc::new(Mutex::new(1)),
            generation: None,
            sender,
            thread: Arc::new(Mutex::new(Some(thread))),
        })
    }

    fn rpc_id(&self) -> PyResult<u64> {
        let mut next = self.next_rpc.lock().expect("worker RPC counter");
        let id = *next;
        *next = id
            .checked_add(1)
            .ok_or_else(|| PyRuntimeError::new_err("RPC id overflow"))?;
        Ok(id)
    }

    fn emit(&self, mut frame: Value) -> PyResult<()> {
        if let Some(id) = self.generation {
            frame["generation"] = id.into();
        }
        let mut bytes = serde_json::to_vec(&frame).map_err(invalid)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_FRAME {
            return Err(PyValueError::new_err(
                "outgoing protocol frame exceeds 16 MiB",
            ));
        }
        self.sender
            .send(Some(bytes))
            .map_err(|_| PyRuntimeError::new_err("parent output is closed"))
    }

    pub fn finish(&self) -> io::Result<()> {
        let _ = self.sender.send(None);
        if let Some(thread) = self.thread.lock().unwrap().take() {
            thread
                .join()
                .map_err(|_| io::Error::other("protocol writer terminated"))??;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReloadPhase {
    Startup,
    ReloadPre,
    ReloadRetire,
    Reloaded,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Lifecycle {
        id: u64,
        phase: ReloadPhase,
    },
    CancelCallback {
        id: u64,
    },
    Ping {
        id: u64,
    },
    PluginUnload {
        id: u64,
        owner: String,
        commit: bool,
    },
    PluginReconcile {
        id: u64,
        owner: String,
        token: Option<u64>,
    },
    PluginReconcileAll {
        id: u64,
        token: Option<u64>,
    },
    Dispatch {
        id: u64,
        #[serde(default)]
        observed: bool,
        plugin: String,
        handler: String,
        event: Event,
        matched_prefix: Option<String>,
        matched_command: Option<String>,
        packet_id: Option<u64>,
    },
    Language {
        id: u64,
        name: String,
    },
    Evaluate {
        id: u64,
        packet_id: u64,
        event: Event,
        code: String,
    },
    Observe {
        id: u64,
        event: Event,
        packet_id: Option<u64>,
    },
    RpcResult {
        id: u64,
        #[serde(flatten)]
        body: serde_json::Map<String, Value>,
    },
}

#[pyclass]
struct Incoming(Option<Request>);

#[pyclass(frozen)]
struct Update {
    model: Event,
    key: PacketKey,
    observed: bool,
    #[pyo3(get)]
    matched: Option<(String, String)>,
}

#[pymethods]
impl Update {
    #[getter]
    fn kind(&self) -> &str {
        &self.model.kind
    }
}

#[pyclass(frozen)]
struct DispatchScope {
    id: u64,
    packet_id: u64,
}

#[derive(Deserialize)]
struct Registration {
    plugin: String,
    handler: String,
    dialect: Dialect,
    kind: String,
}

type Routes = HashMap<(String, String), (Dialect, String)>;

fn snapshot_routes(snapshot: &Value) -> PyResult<Routes> {
    let rows: Vec<Registration> =
        serde_json::from_value(snapshot["registrations"].clone()).map_err(invalid)?;
    if snapshot["issues"].as_array().is_none() {
        return Err(PyValueError::new_err("invalid legacy issues snapshot"));
    }
    let mut routes = Routes::with_capacity(rows.len());
    for row in rows {
        if routes
            .insert((row.plugin, row.handler), (row.dialect, row.kind))
            .is_some()
        {
            return Err(PyValueError::new_err("duplicate legacy handler ID"));
        }
    }
    Ok(routes)
}

fn registry(runtime: &Bound<'_, PyAny>) -> PyResult<(Value, Routes)> {
    let registrations: Value = from_python(&runtime.call_method0("_wire_registrations")?)?;
    let issues: Vec<Value> = from_python(&runtime.call_method0("issues")?)?;
    let snapshot = json!({"registrations":registrations,"issues":issues});
    let routes = snapshot_routes(&snapshot)?;
    Ok((snapshot, routes))
}

struct ReconcilePlan {
    token: u64,
    owner: String,
    baseline: Value,
    candidate: Value,
    staged: Py<PyAny>,
}

struct GlobalReconcilePlan {
    token: u64,
    baseline: Value,
    candidate: Value,
    staged: Py<PyAny>,
}

fn unaffected(snapshot: &Value, owner: &str) -> PyResult<Value> {
    let mut filtered = snapshot.clone();
    for key in ["registrations", "issues"] {
        filtered[key]
            .as_array_mut()
            .ok_or_else(|| PyValueError::new_err("invalid legacy reconcile snapshot"))?
            .retain(|row| row["plugin"].as_str() != Some(owner));
    }
    Ok(filtered)
}

struct Pending {
    future: Py<PyAny>,
    decoder: Option<(Dialect, Py<PyAny>)>,
    boxed_reply: bool,
    registration: bool,
}

// Synchronous helpers return on the SDK thread. The protocol reader delivers
// only their receipts directly, so that thread need not pump its asyncio loop.
type SyncReplies = Arc<Mutex<HashMap<u64, mpsc::SyncSender<serde_json::Map<String, Value>>>>>;

#[pyclass]
pub struct Wire {
    root: PathBuf,
    input: Option<generations::Input>,
    output: Output,
    sync_replies: SyncReplies,
    views: VecDeque<(PacketKey, Py<PyDict>)>,
    view_capacity: usize,
    peers: crate::peers::Peers,
    running: Option<Running>,
}

struct Running {
    event_loop: Py<PyAny>,
    bridge: Py<PyAny>,
    runtime: Py<PyAny>,
    routes: Routes,
    retired_routes: HashSet<(String, String)>,
    unload_plan: Option<(String, Value)>,
    reconcile_plan: Option<ReconcilePlan>,
    global_plan: Option<GlobalReconcilePlan>,
    registration_failed: bool,
    // None denotes a global lifecycle operation. Ordinary observations
    // only wake conversations, and a passive target has no conversation
    // waiters. Never block retirement just because its apt packet is observed.
    task_owners: HashMap<u64, Option<String>>,
    tasks: HashMap<u64, Py<PyAny>>,
    pending: HashMap<u64, Pending>,
    closed: Py<PyAny>,
    shutting_down: bool,
    startup: Option<Py<PyAny>>,
    topic: Py<PyAny>,
    scope_var: Py<PyAny>,
    scopes: HashMap<u64, Py<DispatchScope>>,
    packets: HashMap<u64, u64>,
}

impl Running {
    fn packet(&self, py: Python<'_>) -> PyResult<Option<u64>> {
        let current = self.scope_var.call_method1(py, "get", (py.None(),))?;
        let Some(scope) = current.bind(py).downcast::<DispatchScope>().ok() else {
            return Ok(None);
        };
        let cap = scope.borrow();
        Ok(self
            .scopes
            .get(&cap.id)
            .filter(|live| live.bind(py).is(scope))
            .and_then(|_| self.tasks.get(&cap.id))
            .filter(|task| {
                task.bind(py)
                    .call_method0("done")
                    .and_then(|v| v.is_truthy())
                    .ok()
                    == Some(false)
            })
            .map(|_| cap.packet_id))
    }

    // Only the parent control path uses this. Ordinary conversation
    // observation does not create target tasks for eligible plugin shapes.
    fn can_mutate_owner(&self, py: Python<'_>, owner: &str) -> PyResult<bool> {
        if owner.is_empty()
            || owner.len() > 1024
            || owner.contains(['.', '/', '\\', ':'])
            || owner.chars().any(char::is_control)
            || self
                .startup
                .as_ref()
                .map(|task| {
                    task.call_method0(py, "done")
                        .and_then(|v| v.bind(py).is_truthy())
                })
                .transpose()?
                != Some(true)
            || self
                .task_owners
                .values()
                .any(|id| id.as_ref().map_or(true, |id| id == owner))
            || self.registration_failed
            || self.pending.values().any(|pending| pending.registration)
            || self.runtime.bind(py).getattr("in_lifecycle")?.is_truthy()?
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn check_id(&self, id: u64) -> PyResult<()> {
        if self.tasks.contains_key(&id) {
            return Err(PyValueError::new_err("duplicate active request id"));
        }
        Ok(())
    }

    fn track(&mut self, wire: &Bound<'_, Wire>, id: u64, task: Py<PyAny>) -> PyResult<()> {
        let py = wire.py();
        let done = py
            .import("functools")?
            .getattr("partial")?
            .call1((wire.getattr("completed")?, id))?;
        task.call_method1(py, "add_done_callback", (done,))?;
        self.tasks.insert(id, task);
        Ok(())
    }
}

impl Wire {
    fn new(root: PathBuf, input: generations::Input, output: Output) -> Self {
        Self {
            root,
            input: Some(input),
            output,
            running: None,
            sync_replies: Default::default(),
            views: VecDeque::new(),
            view_capacity: std::env::var("RUSTMAID_WORKER_CONCURRENCY")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(pagermaid_model::worker::DEFAULT_CONCURRENCY)
                .clamp(1, pagermaid_model::worker::MAX_CONCURRENCY),
            peers: Default::default(),
        }
    }

    fn forward_view(
        &mut self,
        py: Python<'_>,
        view: &str,
        data: &Bound<'_, PyAny>,
        headers: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        let action = Action {
            op: "pagermaid.web_view".into(),
            chat_id: 0,
            message_id: None,
            text: String::new(),
            extra: json!({"view":view, "data":from_python::<Value>(data)?,
                "headers":from_python::<Value>(headers.as_any())?}),
        };
        self.rpc(py, action, None, false)
    }

    fn running(&mut self) -> PyResult<&mut Running> {
        self.running
            .as_mut()
            .filter(|r| !r.shutting_down)
            .ok_or_else(|| PyRuntimeError::new_err("worker is disconnected"))
    }

    fn rpc(
        &mut self,
        py: Python<'_>,
        mut action: Action,
        decoder: Option<(Dialect, Py<PyAny>)>,
        boxed_reply: bool,
    ) -> PyResult<Py<PyAny>> {
        let synchronous = self
            .sync_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        if self.running()?.pending.len() + synchronous >= pagermaid_model::worker::MAX_PENDING_RPCS
        {
            return Err(PyRuntimeError::new_err(
                "account endpoint request queue full",
            ));
        }
        let future = self
            .running()?
            .event_loop
            .call_method0(py, "create_future")?;
        let id = self.output.rpc_id()?;
        let registration = action.op == "pagermaid.registrations";
        let running = self.running()?;
        let scope = running
            .bridge
            .bind(py)
            .getattr("generation_tasks")?
            .getattr("scope")?
            .call_method0("get")?
            .extract::<Option<u64>>()?
            .filter(|id| running.tasks.contains_key(id));
        if !action.op.starts_with("pagermaid.") {
            let packet = scope.and_then(|id| running.packets.get(&id).copied());
            if let Some(extra) = action.extra.as_object_mut() {
                extra.remove("_generation_packet");
                if let Some(packet) = packet {
                    extra.insert("_generation_packet".into(), json!(packet));
                }
            }
        }
        let mut frame = json!({"type":"rpc","id":id,"action":action});
        if let Some(callback) = scope {
            frame["callback_id"] = callback.into();
        }
        self.output.emit(frame)?;
        self.running()?.pending.insert(
            id,
            Pending {
                future: future.clone_ref(py),
                decoder,
                boxed_reply,
                registration,
            },
        );
        Ok(future)
    }

    pub(crate) fn forget_account(&mut self) {
        self.peers = Default::default();
        self.views.clear();
    }

    pub(crate) fn account_request(
        &mut self,
        py: Python<'_>,
        op: &str,
        query: Option<(Dialect, Py<PyAny>)>,
    ) -> PyResult<Py<PyAny>> {
        let action = Action {
            op: op.into(),
            chat_id: 0,
            message_id: None,
            text: String::new(),
            extra: json!({}),
        };
        self.rpc(py, action, query, false)
    }

    fn reply(
        &mut self,
        py: Python<'_>,
        id: u64,
        body: serde_json::Map<String, Value>,
    ) -> PyResult<()> {
        let Some(pending) = self.running()?.pending.remove(&id) else {
            eprintln!("legacy worker received an unexpected rpc_result id {id}");
            return Ok(());
        };
        let future = pending.future.bind(py);
        if pending.registration
            && (body.get("value") != Some(&Value::Null)
                || body.contains_key("error")
                || future.call_method0("done")?.is_truthy()?)
        {
            // A declined or abandoned additive publication means the host
            // can no longer prove the parent and worker snapshots agree.
            self.running()?.registration_failed = true;
        }
        if future.call_method0("done")?.is_truthy()? {
            return Ok(()); // A cancelled callback can race a genuine backend response.
        }
        let result = match (body.get("value"), body.get("error")) {
            (Some(value), None) => match &pending.decoder {
                Some((dialect, request)) if pending.boxed_reply => {
                    tl::read_response(py, *dialect, request.bind(py), value)
                }
                _ => to_python(py, value),
            },
            (None, Some(error)) => {
                let error = tl::rpc_error(py, pending.decoder.as_ref(), error);
                if !pending.boxed_reply
                    && matches!(pending.decoder, Some((Dialect::Modify, _)))
                    && error
                        .value(py)
                        .is_instance(&py.import("telethon.errors")?.getattr("RPCError")?)?
                {
                    Ok(false.into_pyobject(py)?.to_owned().into_any().unbind())
                } else {
                    Err(error)
                }
            }
            _ => Err(PyValueError::new_err(
                "rpc_result requires exactly one of value or error",
            )),
        };
        match result {
            Ok(value) => future.call_method1("set_result", (value,))?,
            Err(error) => future.call_method1("set_exception", (error.value(py),))?,
        };
        Ok(())
    }

    fn schedule(
        slf: &Bound<'_, Self>,
        id: u64,
        route: Option<(String, String)>,
        code: Option<String>,
        event: Event,
        matched: Option<(String, String)>,
        (packet_id, observed): (Option<u64>, bool),
    ) -> PyResult<()> {
        let py = slf.py();
        let mut wire = slf.borrow_mut();
        let running = wire.running()?;
        running.check_id(id)?;
        if running.startup.is_none() {
            return Err(PyRuntimeError::new_err("worker is awaiting activation"));
        }
        // Identify the same update across observer and per-handler frames. Distinct
        // edits of the same message include fresh wire metadata or normalized text.
        let topic = event
            .topic_id
            .filter(|id| *id > 1 && event.chat_id < -1_000_000_000_000)
            .map(|id| (event.chat_id, id, event.id));
        let key = PacketKey::new(packet_id, &event).map_err(invalid)?;
        let event = Py::new(
            py,
            Update {
                model: event,
                key,
                observed,
                matched,
            },
        )?;
        let scope = if route.is_some() {
            packet_id
                .map(|packet_id| Py::new(py, DispatchScope { id, packet_id }))
                .transpose()?
        } else {
            None
        };
        let owner = route.as_ref().map(|key| key.0.clone());
        if route
            .as_ref()
            .is_some_and(|key| running.retired_routes.contains(key))
        {
            // A packet retained an old immutable app route snapshot. It must
            // never invoke a new callback, nor claim SDK propagation.
            return wire
                .output
                .emit(json!({"type":"result","id":id,"actions":[],
                "stop":false,"propagation":"skipped"}));
        }
        let coroutine = if let Some(code) = code {
            running
                .bridge
                .call_method1(py, "owner_eval", (event, code))?
        } else if let Some(key) = route {
            let (dialect, kind) = running.routes.get(&key).ok_or_else(|| {
                PyKeyError::new_err(format!("unknown handler {}/{}", key.0, key.1))
            })?;
            let (plugin, handler) = key;
            running.bridge.call_method1(
                py,
                "dispatch",
                (
                    &running.runtime,
                    dialect.name(),
                    kind,
                    plugin,
                    handler,
                    event,
                ),
            )?
        } else {
            running.bridge.call_method1(py, "observe", (event,))?
        };
        let token = running.topic.call_method1(py, "set", (topic,))?;
        let scope_token = running
            .scope_var
            .call_method1(py, "set", (scope.as_ref(),))?;
        let task_scope = running
            .bridge
            .bind(py)
            .getattr("generation_tasks")?
            .getattr("scope")?;
        let task_token = task_scope.call_method1("set", (id,))?;
        let task = running
            .event_loop
            .call_method1(py, "create_task", (coroutine,));
        task_scope.call_method1("reset", (task_token,))?;
        running
            .scope_var
            .call_method1(py, "reset", (scope_token,))?;
        running.topic.call_method1(py, "reset", (token,))?;
        let task = task?;
        if let Some(scope) = scope {
            running.scopes.insert(id, scope);
        }
        running.track(slf, id, task)?;
        if let Some(packet) = packet_id {
            running.packets.insert(id, packet);
        }
        if owner.is_some() {
            // A global candidate cannot survive admission to any old callback.
            running.global_plan = None;
            running.task_owners.insert(id, owner);
        }
        Ok(())
    }

    fn schedule_reload(slf: &Bound<'_, Self>, id: u64, phase: ReloadPhase) -> PyResult<()> {
        let py = slf.py();
        let mut wire = slf.borrow_mut();
        let running = wire.running()?;
        running.check_id(id)?;
        running.unload_plan = None;
        running.reconcile_plan = None;
        running.global_plan = None;
        let method = match (phase, running.startup.is_some()) {
            (ReloadPhase::ReloadPre, true) => "reload_pre",
            (ReloadPhase::ReloadRetire, true) => "reload_retire",
            (ReloadPhase::Startup, false) => "startup",
            (ReloadPhase::Reloaded, false) => "reloaded",
            _ => return Err(PyRuntimeError::new_err("invalid lifecycle transition")),
        };
        if matches!(phase, ReloadPhase::ReloadRetire) {
            running
                .retired_routes
                .extend(running.routes.keys().cloned());
        }
        let generation_tasks = running.bridge.bind(py).getattr("generation_tasks")?;
        if matches!(phase, ReloadPhase::Startup | ReloadPhase::Reloaded) {
            running
                .runtime
                .bind(py)
                .getattr("shared")?
                .call_method1("pop", ("_reload_unactivated", py.None()))?;
            generation_tasks
                .getattr("import_gate")?
                .call_method0("set")?;
        }
        let hook = if matches!(phase, ReloadPhase::ReloadRetire) {
            running
                .bridge
                .call_method1(py, "retire", (&running.runtime,))?
        } else {
            running.runtime.call_method0(py, method)?
        };
        let scope = generation_tasks.getattr("scope")?;
        let token = scope.call_method1("set", (id,))?;
        let task = running.event_loop.call_method1(py, "create_task", (hook,));
        scope.call_method1("reset", (token,))?;
        let task = task?;
        if matches!(phase, ReloadPhase::Startup | ReloadPhase::Reloaded) {
            running.bridge.setattr(py, "starting", &task)?;
            running.startup = Some(task.clone_ref(py));
        }
        running.track(slf, id, task)?;
        running.task_owners.insert(id, None);
        Ok(())
    }

    fn plugin_unload(slf: &Bound<'_, Self>, id: u64, owner: String, commit: bool) -> PyResult<()> {
        let py = slf.py();
        let mut wire = slf.borrow_mut();
        let accepted = {
            let running = wire.running()?;
            running.check_id(id)?;
            running.reconcile_plan = None;
            running.global_plan = None;
            let previous_plan = running.unload_plan.take();
            // No Python code execution interleaves these checks and commit:
            // the control frame is processed synchronously on the worker loop.
            // Other plugins may still have ongoing callbacks and tasks.
            (|| -> PyResult<bool> {
                const MAX_RETIRED: usize = 65_536;
                if !running.can_mutate_owner(py, &owner)? {
                    return Ok(false);
                }
                let runtime = running.runtime.bind(py);
                let (snapshot, routes) = registry(runtime)?;
                if routes != running.routes
                    || running.retired_routes.len()
                        + routes.keys().filter(|key| key.0 == owner).count()
                        > MAX_RETIRED
                    || !pagermaid_legacy_facade::can_unload(runtime, &owner)?
                {
                    return Ok(false);
                }
                if !commit {
                    running.unload_plan = Some((owner, snapshot));
                    return Ok(true);
                }
                if !previous_plan
                    .as_ref()
                    .is_some_and(|(planned_owner, planned_snapshot)| {
                        planned_owner == &owner && planned_snapshot == &snapshot
                    })
                {
                    return Ok(false);
                }
                if !pagermaid_legacy_facade::unload(runtime, &owner)? {
                    return Ok(false);
                }
                // Validate all descriptors and issues, not just route names:
                // releasing one owner cannot mutate another owner's authority.
                let (after, after_routes) = registry(runtime)?;
                let mut expected = snapshot;
                for key in ["registrations", "issues"] {
                    expected[key]
                        .as_array_mut()
                        .expect("registry array")
                        .retain(|row| row["plugin"].as_str() != Some(owner.as_str()));
                }
                if after != expected {
                    return Err(PyRuntimeError::new_err(
                        "owner unload changed unrelated registrations",
                    ));
                }
                running
                    .retired_routes
                    .extend(routes.into_keys().filter(|key| key.0 == owner));
                running.routes = after_routes;
                Ok(true)
            })()
        }?;
        wire.output
            .emit(json!({"type":"result","id":id,"actions":[],"stop":false,"unload":accepted}))
    }
    fn plugin_reconcile(
        slf: &Bound<'_, Self>,
        id: u64,
        owner: String,
        token: Option<u64>,
    ) -> PyResult<()> {
        let py = slf.py();
        let mut wire = slf.borrow_mut();
        let mut corrupt = false;
        let outcome = {
            let running = wire.running()?;
            running.check_id(id)?;
            running.unload_plan = None;
            running.global_plan = None;
            let prior = running.reconcile_plan.take();
            let rejected = if token.is_none() {
                json!({"phase":"unsupported"})
            } else {
                json!({"phase":"committed","applied":false})
            };
            // The entire operation runs synchronously on the owner loop.
            // The opaque candidate is not installed until every check passes.
            (|| -> PyResult<Value> {
                const MAX_RETIRED: usize = 65_536;
                if !running.can_mutate_owner(py, &owner)? {
                    return Ok(rejected);
                }
                let runtime = running.runtime.bind(py);
                let (baseline, old_routes) = registry(runtime)?;
                if old_routes != running.routes
                    || running.retired_routes.len()
                        + old_routes.keys().filter(|key| key.0 == owner).count()
                        > MAX_RETIRED
                {
                    return Ok(rejected);
                }
                if let Some(token) = token {
                    let Some(plan) = prior
                        .filter(|p| p.token == token && p.owner == owner && p.baseline == baseline)
                    else {
                        return Ok(rejected);
                    };
                    // Source, dependency and owner eligibility are rechecked
                    // by the facade. Commit false leaves the old runtime intact.
                    let applied =
                        pagermaid_legacy_facade::commit_reconcile(runtime, plan.staged.bind(py))?;
                    let (after, routes) = registry(runtime)?;
                    if !applied {
                        if after != baseline {
                            return Err(PyRuntimeError::new_err(
                                "declined plugin reconcile changed the worker",
                            ));
                        }
                        return Ok(rejected);
                    }
                    if after != plan.candidate {
                        return Err(PyRuntimeError::new_err(
                            "plugin reconcile differs from prepared snapshot",
                        ));
                    }
                    running
                        .retired_routes
                        .extend(old_routes.into_keys().filter(|key| key.0 == owner));
                    running.routes = routes;
                    return Ok(json!({"phase":"committed","applied":true}));
                }

                let prepared = pagermaid_legacy_facade::prepare_reconcile(runtime, &owner);
                if !registry(runtime).is_ok_and(|(snapshot, _)| snapshot == baseline) {
                    corrupt = true;
                    return Err(PyRuntimeError::new_err(
                        "plugin reconcile preparation changed the worker",
                    ));
                }
                let Some(staged) = prepared? else {
                    return Ok(rejected);
                };
                let candidate =
                    pagermaid_legacy_facade::reconcile_snapshot(runtime, staged.bind(py));
                if !registry(runtime).is_ok_and(|(snapshot, _)| snapshot == baseline) {
                    corrupt = true;
                    return Err(PyRuntimeError::new_err(
                        "plugin reconcile inspection changed the worker",
                    ));
                }
                let candidate = candidate?;
                let candidate_routes = snapshot_routes(&candidate)?;
                if unaffected(&baseline, &owner)? != unaffected(&candidate, &owner)?
                    || candidate_routes.keys().any(|key| {
                        running.retired_routes.contains(key)
                            || (key.0 == owner && old_routes.contains_key(key))
                    })
                {
                    return Err(PyRuntimeError::new_err(
                        "invalid plugin reconcile scope or reused handler",
                    ));
                }
                // Token is the plan request ID. A cancelled caller cannot
                // accidentally apply this candidate via an unrelated commit.
                let result = json!({"phase":"planned","token":id,"snapshot":candidate});
                running.reconcile_plan = Some(ReconcilePlan {
                    token: id,
                    owner,
                    baseline,
                    candidate,
                    staged,
                });
                Ok(result)
            })()
        };
        if corrupt {
            wire.eof(py)?;
        }
        let receipt = outcome?;
        wire.output
            .emit(json!({"type":"result","id":id,"actions":[],"stop":false,"reconcile":receipt}))
    }
    fn plugin_reconcile_all(slf: &Bound<'_, Self>, id: u64, token: Option<u64>) -> PyResult<()> {
        let py = slf.py();
        let mut wire = slf.borrow_mut();
        let mut corrupt = false;
        let outcome = {
            let running = wire.running()?;
            running.check_id(id)?;
            running.unload_plan = None;
            running.reconcile_plan = None;
            let prior = running.global_plan.take();
            let rejected = if token.is_none() {
                json!({"phase":"unsupported"})
            } else {
                json!({"phase":"committed","applied":false})
            };
            (|| -> PyResult<Value> {
                const MAX_RETIRED: usize = 65_536;
                // All callbacks and lifecycle tasks must be idle. Ordinary
                // conversation observations do not create callbacks for
                // lifetime-passive eligible plugins.
                if !running.task_owners.is_empty()
                    || !running.pending.is_empty()
                    || !running.can_mutate_owner(py, "__all__")?
                {
                    return Ok(rejected);
                }
                let runtime = running.runtime.bind(py);
                let (baseline, old_routes) = registry(runtime)?;
                if old_routes != running.routes
                    || running.retired_routes.len() + old_routes.len() > MAX_RETIRED
                {
                    return Ok(rejected);
                }
                if let Some(token) = token {
                    let Some(plan) = prior.filter(|p| p.token == token && p.baseline == baseline)
                    else {
                        return Ok(rejected);
                    };
                    let applied = pagermaid_legacy_facade::commit_reconcile_all(
                        runtime,
                        plan.staged.bind(py),
                    )?;
                    let (after, routes) = registry(runtime)?;
                    if !applied {
                        if after != baseline {
                            return Err(PyRuntimeError::new_err(
                                "declined global reconcile changed the worker",
                            ));
                        }
                        return Ok(rejected);
                    }
                    if after != plan.candidate {
                        return Err(PyRuntimeError::new_err(
                            "global reconcile differs from prepared table",
                        ));
                    }
                    running.retired_routes.extend(old_routes.into_keys());
                    running.routes = routes;
                    return Ok(json!({"phase":"committed","applied":true}));
                }

                let prepared = pagermaid_legacy_facade::prepare_reconcile_all(runtime);
                if !registry(runtime).is_ok_and(|(snapshot, _)| snapshot == baseline) {
                    corrupt = true;
                    return Err(PyRuntimeError::new_err(
                        "global reconcile preparation changed the worker",
                    ));
                }
                let Some(staged) = prepared? else {
                    return Ok(rejected);
                };
                let candidate =
                    pagermaid_legacy_facade::reconcile_all_snapshot(runtime, staged.bind(py));
                if !registry(runtime).is_ok_and(|(snapshot, _)| snapshot == baseline) {
                    corrupt = true;
                    return Err(PyRuntimeError::new_err(
                        "global reconcile inspection changed the worker",
                    ));
                }
                let candidate = candidate?;
                let candidate_routes = snapshot_routes(&candidate)?;
                if candidate_routes
                    .keys()
                    .any(|key| old_routes.contains_key(key) || running.retired_routes.contains(key))
                {
                    return Err(PyRuntimeError::new_err("global reconcile reused a handler"));
                }
                let result = json!({"phase":"planned","token":id,"snapshot":candidate});
                running.global_plan = Some(GlobalReconcilePlan {
                    token: id,
                    baseline,
                    candidate,
                    staged,
                });
                Ok(result)
            })()
        };
        if corrupt {
            wire.eof(py)?;
        }
        let receipt = outcome?;
        wire.output
            .emit(json!({"type":"result","id":id,"actions":[],"stop":false,"reconcile":receipt}))
    }
}

#[pymethods]
impl Wire {
    fn start(slf: &Bound<'_, Self>, bridge: Py<PyAny>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let root = slf.borrow().root.clone();
        let staged = slf
            .borrow()
            .input
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("already started"))?
            .staged();
        let generation_tasks = bridge.bind(py).getattr("generation_tasks")?;
        generation_tasks.setattr("importing", staged)?;
        if !staged {
            generation_tasks
                .getattr("import_gate")?
                .call_method0("set")?;
        }
        let loaded = pagermaid_legacy_facade::install(py, &root, bridge.bind(py));
        generation_tasks.setattr("importing", false)?;
        let runtime = loaded?;
        if staged {
            let shared = runtime.bind(py).getattr("shared")?;
            shared.set_item("_reload_unactivated", true)?;
            let scheduler = shared.call_method1("get", ("scheduler",))?;
            if !scheduler.is_none() && scheduler.getattr("running")?.is_truthy()? {
                scheduler.call_method0("pause")?;
                shared.set_item("_reload_staged_scheduler", true)?;
            }
        }
        let (mut ready, routes) = registry(runtime.bind(py))?;
        let event_loop = py.import("asyncio")?.call_method0("get_running_loop")?;
        let closed = event_loop.call_method0("create_future")?.unbind();
        let topic = py
            .import("contextvars")?
            .getattr("ContextVar")?
            .call1(("pagermaid_topic",))?
            .unbind();
        let scope_var = py
            .import("contextvars")?
            .getattr("ContextVar")?
            .call1(("pagermaid_dispatch",))?
            .unbind();
        let startup = if staged {
            None
        } else {
            let task =
                event_loop.call_method1("create_task", (runtime.call_method0(py, "startup")?,))?;
            task.call_method1("add_done_callback", (slf.getattr("startup_completed")?,))?;
            Some(task.unbind())
        };
        bridge.setattr(py, "starting", startup.as_ref())?;
        bridge.setattr(py, "runtime", &runtime)?;
        let mut wire = slf.borrow_mut();
        let input = wire
            .input
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("worker already started"))?;
        wire.running = Some(Running {
            event_loop: event_loop.clone().unbind(),
            runtime,
            bridge,
            routes,
            retired_routes: HashSet::new(),
            unload_plan: None,
            reconcile_plan: None,
            global_plan: None,
            registration_failed: false,
            task_owners: HashMap::new(),
            tasks: HashMap::new(),
            pending: HashMap::new(),
            closed: closed.clone_ref(py),
            shutting_down: false,
            topic,
            scope_var,
            scopes: HashMap::new(),
            packets: HashMap::new(),
            startup,
        });
        let deliver = slf.getattr("deliver")?.unbind();
        let eof = slf.getattr("eof")?.unbind();
        let output = wire.output.clone();
        let sync_replies = wire.sync_replies.clone();
        let event_loop = event_loop.unbind();
        ready["type"] = "ready".into();
        ready["reload_hooks"] = true.into();
        ready["cancel_callback_v1"] = true.into();
        ready["plugin_unload_v1"] = true.into();
        ready["plugin_reconcile_v1"] = true.into();
        ready["plugin_reconcile_all_v1"] = true.into();
        if ready["issues"].as_array().is_some_and(Vec::is_empty) {
            ready.as_object_mut().unwrap().remove("issues");
        }
        input.ready(&wire.output, ready)?;
        thread::Builder::new()
            .name("protocol-reader".into())
            .spawn(move || {
                if let Err(err) =
                    read_requests(input, &output, &event_loop, &deliver, &sync_replies)
                {
                    eprintln!("legacy worker input: {err}");
                }
                sync_replies
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                Python::with_gil(|py| {
                    let _ = event_loop.call_method1(py, "call_soon_threadsafe", (eof,));
                });
            })?;
        Ok(closed)
    }

    fn deliver(slf: &Bound<'_, Self>, mut incoming: PyRefMut<'_, Incoming>) -> PyResult<()> {
        let request = incoming
            .0
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("frame already delivered"))?;
        let (id, result) = match request {
            Request::Lifecycle { id, phase } => (id, Self::schedule_reload(slf, id, phase)),
            Request::PluginUnload { id, owner, commit } => {
                (id, Self::plugin_unload(slf, id, owner, commit))
            }
            Request::PluginReconcile { id, owner, token } => {
                (id, Self::plugin_reconcile(slf, id, owner, token))
            }
            Request::PluginReconcileAll { id, token } => {
                (id, Self::plugin_reconcile_all(slf, id, token))
            }
            Request::CancelCallback { id } => {
                // Completion may already be on the pipe. Never emit an
                // additional response: completed() owns the terminal receipt.
                let task = slf
                    .borrow()
                    .running
                    .as_ref()
                    .and_then(|running| running.tasks.get(&id))
                    .map(|task| task.clone_ref(slf.py()));
                if let Some(task) = task {
                    task.call_method0(slf.py(), "cancel")?;
                }
                return Ok(());
            }
            Request::Ping { id } => {
                return slf
                    .borrow()
                    .output
                    .emit(json!({"type":"result","id":id,"actions":[],"stop":false}))
            }
            Request::Dispatch {
                id,
                observed,
                plugin,
                handler,
                event,
                matched_prefix,
                matched_command,
                packet_id,
            } => {
                let result = if matched_prefix.is_some() != matched_command.is_some() {
                    Err(PyValueError::new_err(
                        "matched_prefix and matched_command must be paired",
                    ))
                } else {
                    Self::schedule(
                        slf,
                        id,
                        Some((plugin, handler)),
                        None,
                        event,
                        matched_prefix.zip(matched_command),
                        (packet_id, observed),
                    )
                };
                (id, result)
            }
            Request::Language { id, name } => (
                id,
                (|| {
                    let wire = slf.borrow();
                    let runtime = wire
                        .running
                        .as_ref()
                        .ok_or_else(|| PyRuntimeError::new_err("worker is disconnected"))?;
                    let shared = runtime.runtime.bind(slf.py()).getattr("shared")?;
                    pagermaid_legacy_facade::set_language(
                        shared.downcast::<PyDict>()?,
                        &wire.root,
                        &name,
                    )?;
                    wire.output
                        .emit(json!({"type":"result","id":id,"actions":[],"stop":false}))
                })(),
            ),
            Request::Evaluate {
                id,
                packet_id,
                event,
                code,
            } => (
                id,
                Self::schedule(
                    slf,
                    id,
                    None,
                    Some(code),
                    event,
                    None,
                    (Some(packet_id), false),
                ),
            ),
            Request::Observe {
                id,
                event,
                packet_id,
            } => (
                id,
                Self::schedule(slf, id, None, None, event, None, (packet_id, false)),
            ),
            Request::RpcResult { id, body } => return slf.borrow_mut().reply(slf.py(), id, body),
        };
        if let Err(err) = result {
            slf.borrow()
                .output
                .emit(json!({"type":"error","id":id,"error":err.to_string()}))?;
        }
        Ok(())
    }

    fn completed(&mut self, py: Python<'_>, id: u64, task: &Bound<'_, PyAny>) -> PyResult<()> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        running.tasks.remove(&id);
        running.task_owners.remove(&id);
        running.scopes.remove(&id);
        running.packets.remove(&id);
        if task.call_method0("cancelled")?.is_truthy()? {
            if !running.shutting_down {
                self.output
                    .emit(json!({"type":"error","id":id,"error":"callback cancelled"}))?;
            }
            return Ok(());
        }
        // Retrieve exceptions even when the generation is shutting down.
        let result = task
            .call_method0("result")
            .and_then(|value| completion(&value));
        if !running.shutting_down {
            let frame = match result {
                Ok(mut value) => {
                    value["type"] = json!("result");
                    value["id"] = json!(id);
                    value
                }
                Err(error) => {
                    error.print(py);
                    json!({"type":"error","id":id,"error":error.to_string()})
                }
            };
            if let Err(error) = self.output.emit(frame) {
                self.output
                    .emit(json!({"type":"error","id":id,"error":error.to_string()}))?;
            }
        }
        Ok(())
    }

    fn startup_completed(&self, task: &Bound<'_, PyAny>) -> PyResult<()> {
        let Some(running) = &self.running else {
            return Ok(());
        };
        if !task.call_method0("cancelled")?.is_truthy()? {
            let error = task.call_method0("exception")?;
            let closed = running.closed.bind(task.py());
            if !error.is_none() && !closed.call_method0("done")?.is_truthy()? {
                closed.call_method1("set_exception", (error,))?;
            }
        }
        Ok(())
    }

    fn eof(&mut self, py: Python<'_>) -> PyResult<()> {
        let Some(running) = &mut self.running else {
            return Ok(());
        };
        if running.shutting_down {
            return Ok(());
        }
        running.shutting_down = true;
        running
            .bridge
            .bind(py)
            .getattr("pyro")?
            .getattr("_pagermaid_account")?
            .downcast::<crate::lifecycle::Account>()?
            .borrow_mut()
            .close_view(py)?;
        running.scopes.clear();
        running.packets.clear();
        if let Some(startup) = &running.startup {
            startup.call_method0(py, "cancel")?;
        }
        for (id, task) in &running.tasks {
            task.call_method0(py, "cancel")?;
            // The physical connection stays open for other generations.
            if self.output.generation.is_some() {
                self.output
                    .emit(json!({"type":"error","id":id,"error":"generation retired"}))?;
            }
        }
        for (_, pending) in running.pending.drain() {
            pending.future.call_method0(py, "cancel")?;
        }
        if !running.closed.bind(py).call_method0("done")?.is_truthy()? {
            running
                .closed
                .call_method1(py, "set_result", (py.None(),))?;
        }
        Ok(())
    }

    fn live_task_scopes(&mut self) -> PyResult<Vec<u64>> {
        Ok(self.running()?.tasks.keys().copied().collect())
    }

    fn cancel_tasks(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.eof(py)?;
        let aio = py.import("asyncio")?;
        let current = aio.call_method0("current_task")?;
        let tasks = PyList::empty(py);
        for task in aio.call_method0("all_tasks")?.try_iter()? {
            let task = task?;
            if !task.is(&current) {
                task.call_method0("cancel")?;
                tasks.append(task)?;
            }
        }
        let kwargs = PyDict::new(py);
        kwargs.set_item("return_exceptions", true)?;
        Ok(aio
            .call_method("gather", tasks.to_tuple(), Some(&kwargs))?
            .unbind())
    }

    /// Raw SDK calls return a Future on the same loop that is executing plugins.
    #[pyo3(signature = (dialect, request, dc_id=None))]
    pub(crate) fn raw(
        &mut self,
        py: Python<'_>,
        dialect: &str,
        request: Py<PyAny>,
        dc_id: Option<i32>,
    ) -> PyResult<Py<PyAny>> {
        let dialect = Dialect::parse(dialect)?;
        if !self
            .running()?
            .bridge
            .bind(py)
            .getattr("pyro")?
            .getattr("is_connected")?
            .is_truthy()?
        {
            return Err(pyo3::exceptions::PyConnectionError::new_err(
                "the parent account is disconnected",
            ));
        }
        let topic = self
            .running()?
            .topic
            .call_method1(py, "get", (py.None(),))?
            .extract::<Option<(i64, i64, i64)>>(py)?;
        let routed = match topic {
            Some(topic) => crate::topic::route(py, dialect, request.bind(py), topic)?,
            None => request.bind(py).clone(),
        };
        let bytes = routed.call_method0(if dialect == Dialect::Pyro {
            "write"
        } else {
            "__bytes__"
        })?;
        let mut extra = json!({"tl":STANDARD.encode(bytes.downcast::<PyBytes>()?.as_bytes())});
        if let Some(dc) = dc_id {
            extra["dc_id"] = json!(dc);
        }
        let action = Action {
            op: "raw".into(),
            chat_id: 0,
            message_id: None,
            text: String::new(),
            extra,
        };
        self.rpc(py, action, Some((dialect, request)), true)
    }

    /// Publish the facade's actual bindings, never descriptors supplied by a plugin.
    /// The parent may deliver a new handler as soon as it accepts the snapshot.
    fn publish_registrations(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let running = self.running()?;
        let (snapshot, routes) = registry(running.runtime.bind(py))?;
        // Plans are invalidated even on an additive report that presents
        // identical rows. A receipt must arrive before another plan.
        running.unload_plan = None;
        running.reconcile_plan = None;
        running.global_plan = None;
        if routes
            .keys()
            .any(|key| running.retired_routes.contains(key))
            || !running
                .routes
                .iter()
                .all(|(id, old)| routes.get(id) == Some(old))
        {
            return Err(PyValueError::new_err(
                "load_all cannot replace an existing handler",
            ));
        }
        let receipt = self.rpc(
            py,
            Action {
                op: "pagermaid.registrations".into(),
                chat_id: 0,
                message_id: None,
                text: String::new(),
                extra: snapshot,
            },
            None,
            false,
        )?;
        self.running()?.routes = routes;
        Ok(receipt)
    }

    /// Web views carry only the caller's request context. The parent dispatches
    /// the closed set of views through this instance's normal protected HTTP routes.
    fn web_view(
        &mut self,
        py: Python<'_>,
        view: &str,
        data: &Bound<'_, PyAny>,
        headers: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        if pagermaid_legacy_facade::WebChange::requires_route(view) {
            return Err(PyPermissionError::new_err(
                "Original Web management request required",
            ));
        }
        self.forward_view(py, view, data, headers)
    }

    fn web_change(
        slf: &Bound<'_, Self>,
        change: &mut pagermaid_legacy_facade::WebChange,
    ) -> PyResult<Py<PyAny>> {
        let (view, data, headers) = change.take(slf.as_any())?;
        slf.borrow_mut()
            .forward_view(slf.py(), &view, &data, &headers)
    }

    /// The reply has already been delivered. The parent can now retire this worker.
    fn finish_web_views(&mut self, py: Python<'_>, receipts: Vec<u64>) -> PyResult<()> {
        let pending = self.rpc(
            py,
            Action {
                op: "pagermaid.web_view_done".into(),
                chat_id: 0,
                message_id: None,
                text: String::new(),
                extra: json!(receipts),
            },
            None,
            false,
        )?;
        // This is a one-way acknowledgment. Shutdown may close the pipe after
        // the parent consumes it and before it writes its empty RPC response.
        pending.call_method0(py, "cancel")?;
        Ok(())
    }

    /// Framework commands obtain their packet authority exclusively from a live
    /// parent dispatch. A task may inherit the context but cannot extend its lifetime.
    fn framework(
        &mut self,
        py: Python<'_>,
        kind: &str,
        method: &str,
        params: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        let op = match kind {
            "query" => "pagermaid.query",
            "command" => "pagermaid.command",
            _ => return Err(PyValueError::new_err("expected framework query or command")),
        };
        if method.is_empty() || (kind == "command" && params.contains("packet_id")?) {
            return Err(PyValueError::new_err(
                "expected a method name and no caller-supplied packet_id",
            ));
        }
        let packet = self.running()?.packet(py)?;
        if kind == "command" && packet.is_none() {
            return Err(PyPermissionError::new_err(
                "framework command needs an active parent dispatch",
            ));
        }
        let mut extra = json!({"method":method, "params":from_python::<Value>(params.as_any())?});
        if let Some(packet) = packet {
            extra["packet_id"] = json!(packet);
        }
        self.rpc(
            py,
            Action {
                op: op.into(),
                chat_id: 0,
                message_id: None,
                text: String::new(),
                extra,
            },
            None,
            false,
        )
    }

    fn web_start(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let request = self.web_listener_request(py, "pagermaid.web_start")?;
        self.rpc(py, request, None, false)
    }

    fn web_stop(slf: &Bound<'_, Self>) -> PyResult<()> {
        let request = slf
            .borrow_mut()
            .web_listener_request(slf.py(), "pagermaid.web_stop")?;
        Self::sync_unit_request(slf, request, "Web listener stop")
    }

    /// Disk staging only. The parent takes its mutation lock without waiting for
    /// this worker's reload hooks. Its reader can thus acknowledge on a sync call.
    fn plugin_file(slf: &Bound<'_, Self>, operation: &str, selection: &str) -> PyResult<()> {
        if !matches!(operation, "move" | "remove") {
            return Err(PyValueError::new_err("unknown plugin file helper"));
        }
        let packet = slf
            .borrow_mut()
            .running()?
            .packet(slf.py())?
            .ok_or_else(|| {
                PyPermissionError::new_err("plugin file helper needs an active owner command")
            })?;
        let action = json!({"op":"pagermaid.command","chat_id":0,"extra":{
            "method":format!("apt.{operation}"),"packet_id":packet,"params":{"arguments":selection,"parameters":[selection],"stage_file":true}
        }});
        Self::sync_unit_request(slf, action, "file transaction")
    }

    /// Request a login DC on the parent-owned session. The parent verifies the
    /// current login phase and chooses the endpoint from its own session.
    fn migrate_to_dc(&mut self, py: Python<'_>, dc_id: i32) -> PyResult<Py<PyAny>> {
        if dc_id <= 0 {
            return Err(PyValueError::new_err("Invalid Telegram login data center"));
        }
        let request = py
            .import("pyrogram.raw.functions.help")?
            .call_method0("GetNearestDc")?;
        self.rpc(
            py,
            Action {
                op: "account.migrate_to_dc".into(),
                chat_id: 0,
                message_id: None,
                text: String::new(),
                extra: json!({"dc_id":dc_id}),
            },
            Some((Dialect::Pyro, request.unbind())),
            false,
        )
    }

    /// Facade services can also submit an ordinary model Action.
    fn action(&mut self, py: Python<'_>, action: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let action: Action = from_python(action)?;
        if !matches!(action.op.as_str(), "send" | "edit" | "reply" | "raw") {
            return Err(PyPermissionError::new_err(
                "use a typed account or scoped framework operation",
            ));
        }
        self.rpc(py, action, None, false)
    }

    #[pyo3(signature=(dc_id=None))]
    fn endpoint(
        slf: Py<Self>,
        py: Python<'_>,
        dc_id: Option<i32>,
    ) -> PyResult<Py<crate::endpoint::Endpoint>> {
        Py::new(py, crate::endpoint::Endpoint::new(slf, dc_id))
    }

    fn views(&mut self, py: Python<'_>, event: &Update) -> PyResult<Py<PyDict>> {
        let key = event.key;
        let views = match self.views.iter().position(|item| item.0 == key) {
            Some(index) => self.views.remove(index).unwrap().1,
            None => {
                if self.views.len() == self.view_capacity {
                    self.views.pop_front();
                }
                PyDict::new(py).unbind()
            }
        };
        self.views.push_back((key, views.clone_ref(py)));
        Ok(views)
    }

    /// Start at most one conversation notification for an incoming update,
    /// including when observe and multiple handler frames arrive together.
    fn observer(&mut self, py: Python<'_>, event: Py<Update>) -> PyResult<Option<Py<PyAny>>> {
        // Queueing can outlive the SDK view cache. A second notification
        // could otherwise satisfy a later waiter with the same reply.
        if event.borrow(py).observed {
            return Ok(None);
        }
        let views = self.views(py, &event.borrow(py))?;
        if let Some(existing) = views.bind(py).get_item("observer")? {
            return Ok((!existing.is_none()).then(|| existing.unbind()));
        }
        let running = self.running()?;
        let bridge = running.bridge.bind(py);
        let dialogs = bridge.getattr("pyro")?.getattr("_pagermaid_dialogs").ok();
        let dialogs = match dialogs {
            Some(dialogs)
                if matches!(event.borrow(py).model.kind.as_str(), "message" | "edited")
                    && dialogs.getattr("pending")?.is_truthy()? =>
            {
                Some(dialogs)
            }
            _ => None,
        };
        let groups = bridge
            .getattr("modify")?
            .getattr("_conversations")?
            .call_method0("values")?;
        let conversations = PyList::empty(py);
        for group in groups.try_iter()? {
            conversations.call_method1("extend", (group?,))?;
        }
        let task = if dialogs.is_some() || !conversations.is_empty() {
            let coroutine = bridge.call_method1("notify", (event, dialogs, conversations))?;
            Some(
                running
                    .event_loop
                    .call_method1(py, "create_task", (coroutine,))?,
            )
        } else {
            None
        };
        views.bind(py).set_item("observer", task.as_ref())?;
        Ok(task)
    }

    fn configure(
        slf: &Bound<'_, Self>,
        bridge: &Bound<'_, PyAny>,
        pyro: &Bound<'_, PyAny>,
        modify: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        crate::sdk::configure(slf.py(), slf.as_any(), bridge, pyro, modify)
    }

    fn load(
        &mut self,
        py: Python<'_>,
        client: &Bound<'_, PyAny>,
        dialect: &str,
        event: &Update,
    ) -> PyResult<Py<PyAny>> {
        crate::sdk::load(
            py,
            client,
            Dialect::parse(dialect)?,
            &event.model,
            &mut self.peers,
        )
    }

    fn packet(&mut self, py: Python<'_>, dialect: &str, event: Py<Update>) -> PyResult<Py<PyAny>> {
        let dialect = Dialect::parse(dialect)?.name();
        let views = self.views(py, &event.borrow(py))?;
        let running = self.running()?;
        cached_task(py, views.bind(py), dialect, || {
            running.bridge.call_method1(py, "load", (dialect, event))
        })
    }

    fn invoke(
        &self,
        runtime: &Bound<'_, PyAny>,
        plugin: &str,
        handler: &str,
        view: &Bound<'_, PyAny>,
        event: &Update,
    ) -> PyResult<Py<PyAny>> {
        const MATCH: &str = "_pagermaid_match";
        if let Some(matched) = &event.matched {
            view.setattr(MATCH, (&matched.0, &matched.1))?;
        } else if view.hasattr(MATCH)? {
            let message_event = view
                .py()
                .import("telethon.events")?
                .getattr("NewMessage")?
                .getattr("Event")?;
            // Telethon forwards new attributes to its message, but deletion acts on the event.
            let owner = if view.is_instance(&message_event)?
                && !view.getattr("__dict__")?.contains(MATCH)?
            {
                view.getattr("message")?
            } else {
                view.clone()
            };
            owner.delattr(MATCH)?;
        }
        Ok(runtime
            .call_method1("dispatch", (plugin, handler, view))?
            .unbind())
    }

    /// Only the cached Pyrogram parse task should be awaited. Raw payloads and
    /// Telethon builder results pass through exactly as supplied by their SDK.
    fn event_view(
        slf: &Bound<'_, Self>,
        bridge: &Bound<'_, PyAny>,
        packet: &Bound<'_, PyAny>,
        event: &Update,
        dialect: &str,
        kind: &str,
    ) -> PyResult<(Py<PyAny>, bool)> {
        let py = slf.py();
        let view = match Dialect::parse(dialect)? {
            Dialect::Modify => {
                let builder = match (kind, event.model.kind.as_str()) {
                    ("raw", _) => "Raw",
                    (_, "edited") => "MessageEdited",
                    _ => "NewMessage",
                };
                packet
                    .get_item(py.import("telethon.events")?.getattr(builder)?)?
                    .unbind()
            }
            Dialect::Pyro if kind == "raw" => packet.clone().unbind(),
            Dialect::Pyro => {
                let client = bridge.getattr("pyro")?;
                let task = slf
                    .try_borrow_mut()?
                    .parse_message(py, &client, packet, event)?;
                return Ok((task, true));
            }
        };
        Ok((view, false))
    }

    fn parse_message(
        &mut self,
        py: Python<'_>,
        client: &Bound<'_, PyAny>,
        packet: &Bound<'_, PyAny>,
        event: &Update,
    ) -> PyResult<Py<PyAny>> {
        let views = self.views(py, event)?;
        cached_task(py, views.bind(py), "message", || {
            crate::sdk::parse_message(py, client, packet, &event.model, &self.peers)
        })
    }

    fn notify<'py>(
        &self,
        py: Python<'py>,
        built: &Bound<'py, PyAny>,
        conversations: &Bound<'py, PyList>,
    ) -> PyResult<Bound<'py, PyList>> {
        crate::sdk::notify(py, built, conversations)
    }
}

fn cached_task(
    py: Python<'_>,
    views: &Bound<'_, PyDict>,
    key: &str,
    create: impl FnOnce() -> PyResult<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let asyncio = py.import("asyncio")?;
    let task = match views.get_item(key)? {
        Some(task) => task,
        None => {
            let task = asyncio.call_method1("create_task", (create()?,))?;
            views.set_item(key, &task)?;
            task
        }
    };
    Ok(asyncio.call_method1("shield", (task,))?.unbind())
}

fn completion(result: &Bound<'_, PyAny>) -> PyResult<Value> {
    let mut frame = json!({"actions":[],"stop":false});
    if result.is_none() {
        return Ok(frame);
    }
    if result.is_instance_of::<PyBool>() {
        frame["stop"] = json!(result.is_truthy()?);
        return Ok(frame);
    }
    let value: Value = from_python(result)?;
    if let Some(outcome) = value.as_str() {
        frame["stop"] = json!(outcome == "stop");
        frame["propagation"] = json!(outcome);
    } else if let Some(object) = value.as_object() {
        if let Some(output) = object.get("evaluation") {
            frame["evaluation"] = output.clone();
        }
        if let Some(actions) = object.get("actions") {
            let actions: Vec<Action> = serde_json::from_value(actions.clone()).map_err(invalid)?;
            frame["actions"] = json!(actions);
        }
        if let Some(stop) = object.get("stop") {
            frame["stop"] = json!(stop
                .as_bool()
                .ok_or_else(|| PyValueError::new_err("stop must be boolean"))?);
        }
        if let Some(outcome) = object.get("propagation") {
            frame["propagation"] = outcome.clone();
        }
    } else {
        return Err(PyValueError::new_err("invalid facade dispatch result"));
    }
    Ok(frame)
}

fn read_requests(
    input: generations::Input,
    output: &Output,
    event_loop: &Py<PyAny>,
    deliver: &Py<PyAny>,
    sync_replies: &SyncReplies,
) -> anyhow::Result<()> {
    let mut stream = input.frames();
    while let Some(line) = stream.next_frame()? {
        match serde_json::from_slice::<Request>(&line) {
            Ok(mut request) => {
                if let Request::RpcResult { id, body } = &mut request {
                    let sender = sync_replies
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(id);
                    if let Some(sender) = sender {
                        let _ = sender.send(std::mem::take(body));
                        continue;
                    }
                }
                Python::with_gil(|py| -> PyResult<()> {
                    let incoming = Py::new(py, Incoming(Some(request)))?;
                    event_loop.call_method1(py, "call_soon_threadsafe", (deliver, incoming))?;
                    Ok(())
                })?;
            }
            Err(error) => {
                let value: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                if let Some(id) = value["id"].as_u64() {
                    output.emit(json!({"type":"error","id":id,"error":error.to_string()}))?;
                } else {
                    eprintln!("invalid parent frame: {error}");
                }
            }
        }
    }
    Ok(())
}

pub fn invalid(error: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(error.to_string())
}

fn to_python<T: Serialize>(py: Python<'_>, value: &T) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("json")?
        .call_method1("loads", (serde_json::to_string(value).map_err(invalid)?,))?
        .unbind())
}

fn from_python<T: DeserializeOwned>(value: &Bound<'_, PyAny>) -> PyResult<T> {
    let data: String = value
        .py()
        .import("json")?
        .call_method1("dumps", (value,))?
        .extract()?;
    serde_json::from_str(&data).map_err(invalid)
}
