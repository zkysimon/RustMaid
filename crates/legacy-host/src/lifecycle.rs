//! SDK lifecycle calls acknowledge one Rust-owned account. Worker lifetime,
//! account connectivity, and a plugin's borrowed context are independent.
use pyo3::exceptions::{PyConnectionError, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyTuple};

use crate::protocol::Wire;
use crate::tl::Dialect;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Operation {
    Status,
    LoadSession,
    Connect,
    Initialize,
    Start,
    Stop,
    Disconnect,
    Logout,
}

impl Operation {
    fn action(self) -> &'static str {
        match self {
            Self::Status | Self::LoadSession => "account.status",
            Self::Connect => "account.connect",
            Self::Start | Self::Initialize => "account.start",
            Self::Disconnect | Self::Stop => "account.disconnect",
            Self::Logout => "account.logout",
        }
    }
}

#[pyclass]
pub struct Account {
    wire: Py<Wire>,
    pyro: Py<PyAny>,
    modify: Py<PyAny>,
    owner_loop: Py<PyAny>,
    lock: Py<PyAny>,
    disconnected: Py<PyAny>,
    #[pyo3(get)]
    connected: bool,
    initialized: bool,
    authorized: bool,
    self_id: Option<i64>,
}

#[pymethods]
impl Account {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.wire)?;
        visit.call(&self.pyro)?;
        visit.call(&self.modify)?;
        visit.call(&self.owner_loop)?;
        visit.call(&self.lock)?;
        visit.call(&self.disconnected)?;
        Ok(())
    }

    #[getter]
    fn active(&self) -> bool {
        self.connected && self.authorized && self.initialized
    }

    fn borrow(slf: &Bound<'_, Self>, client: Py<PyAny>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let owner_loop = {
            let account = slf.borrow();
            if account.active() {
                return Ok(client);
            }
            account.owner_loop.clone_ref(py)
        };
        let aio = py.import("asyncio")?;
        if let Ok(caller) = aio.call_method0("get_running_loop") {
            if caller.is(owner_loop.bind(py)) {
                return Err(PyRuntimeError::new_err(
                    "use async with to start a paused account on its owner loop",
                ));
            }
        }
        // __aenter__ always returns a coroutine, including on a foreign live
        // loop where a public hybrid start() instead returns a Future.
        let enter = client.call_method0(py, "__aenter__")?;
        Ok(aio
            .call_method1("run_coroutine_threadsafe", (enter, owner_loop))?
            .call_method0("result")?
            .unbind())
    }
}

impl Account {
    fn connectivity(
        &mut self,
        py: Python<'_>,
        connected: bool,
        initialized: bool,
        reset: bool,
    ) -> PyResult<()> {
        if reset || connected != self.connected {
            // One owner-loop future is the lifetime of all borrowed endpoints,
            // even if plugin code replaces the public SDK session attribute.
            let previous = self.disconnected.bind(py);
            if !previous.call_method0("done")?.is_truthy()? {
                previous.call_method1("set_result", (py.None(),))?;
            }
            if connected {
                self.disconnected = self.owner_loop.call_method0(py, "create_future")?;
            }
            crate::sdk::session::replace(
                self.pyro.bind(py),
                self.modify.bind(py),
                self.wire.bind(py),
                self.disconnected.bind(py),
                connected,
            )?;
        }
        self.connected = connected;
        self.initialized = connected && initialized;
        self.pyro.setattr(py, "is_connected", self.connected)?;
        self.pyro.setattr(py, "is_initialized", self.initialized)?;
        Ok(())
    }

    pub fn close_view(&mut self, py: Python<'_>) -> PyResult<()> {
        self.connectivity(py, false, false, false)
    }

    fn client(&self, py: Python<'_>, dialect: Dialect) -> Py<PyAny> {
        match dialect {
            Dialect::Pyro => self.pyro.clone_ref(py),
            Dialect::Modify => self.modify.clone_ref(py),
        }
    }
}

#[pyclass]
struct Method {
    control: Py<Account>,
    dialect: Dialect,
    op: Operation,
    signature: Py<PyAny>,
}

#[pymethods]
impl Method {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.control)?;
        visit.call(&self.signature)?;
        Ok(())
    }

    #[getter]
    fn lock(&self, py: Python<'_>) -> Py<PyAny> {
        self.control.borrow(py).lock.clone_ref(py)
    }

    /// Pyrogram's sync wrappers and Telethon's public start/disconnect block
    /// callers outside asyncio, while handing an awaitable to a running loop.
    fn hybrid(
        slf: &Bound<'_, Self>,
        args: &Bound<'_, PyTuple>,
        kwargs: &Bound<'_, PyDict>,
    ) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let method = slf.borrow();
        let account = method.control.borrow(py);
        let owner = account.owner_loop.bind(py);
        let aio = py.import("asyncio")?;
        let caller = aio.call_method0("get_running_loop").ok();
        let local = caller
            .as_ref()
            .is_some_and(|event_loop| event_loop.is(owner));
        let invoke = py
            .import("_pagermaid_legacy_sdk")?
            .getattr("account_call")?;
        let bound = method
            .signature
            .bind(py)
            .call_method("bind", args, Some(kwargs))?;
        let coro = if method.dialect == Dialect::Modify && method.op == Operation::Start {
            // Keep the SDK's actual defaults and value checks. Its public
            // start consults the calling thread's event loop, so enter it on
            // the owner when a synchronous executor or foreign loop calls us.
            let start = py
                .import("telethon")?
                .getattr("TelegramClient")?
                .getattr("start")?
                .call_method1("__get__", (&account.modify,))?;
            if local {
                start.call(args, Some(kwargs))?
            } else {
                invoke.call1((start, args, kwargs))?
            }
        } else {
            let options = bound.getattr("arguments")?;
            let block = options.call_method1("get", ("block", true))?.is_truthy()?;
            let clear_handlers = method.op == Operation::Stop
                && options
                    .call_method1("get", ("clear_handlers", true))?
                    .is_truthy()?;
            invoke.call1((
                slf.getattr("begin")?,
                (block, clear_handlers),
                PyDict::new(py),
            ))?
        };
        let eager = method.dialect == Dialect::Modify && method.op == Operation::Disconnect;
        match caller {
            Some(caller) if local && eager => Ok(aio
                .call_method1("shield", (caller.call_method1("create_task", (coro,))?,))?
                .unbind()),
            Some(_) if local => Ok(coro.unbind()),
            caller => {
                // Do not hold a PyCell borrow while blocking a synchronous SDK
                // thread: applying the owner's receipt mutates this account.
                let owner = owner.clone();
                drop(account);
                let concurrent = aio.call_method1("run_coroutine_threadsafe", (coro, owner))?;
                if caller.is_none() {
                    return Ok(concurrent.call_method0("result")?.unbind());
                }
                let future = aio.call_method1("wrap_future", (concurrent,))?;
                if eager {
                    Ok(aio.call_method1("shield", (future,))?.unbind())
                } else {
                    Ok(future.unbind())
                }
            }
        }
    }

    #[pyo3(signature=(block=true, clear_handlers=false))]
    fn begin(slf: &Bound<'_, Self>, block: bool, clear_handlers: bool) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let method = slf.borrow();
        let account = method.control.borrow(py);
        let aio = py.import("asyncio")?;
        let caller = aio.call_method0("get_running_loop")?;
        let operation = py
            .import("_pagermaid_legacy_sdk")?
            .call_method1("account_operation", (slf, clear_handlers))?;
        let task = if caller.is(account.owner_loop.bind(py)) {
            caller.call_method1("create_task", (operation,))?
        } else {
            let concurrent =
                aio.call_method1("run_coroutine_threadsafe", (operation, &account.owner_loop))?;
            aio.call_method1("wrap_future", (concurrent,))?
        };
        if !block {
            task.call_method1("add_done_callback", (slf.getattr("report_error")?,))?;
            let done = caller.call_method0("create_future")?;
            done.call_method1("set_result", (&account.pyro,))?;
            return Ok(done.unbind());
        }
        // A caller's cancellation cannot cancel an already-submitted mutation
        // or release the lifecycle lock before its acknowledgement has been applied.
        Ok(aio.call_method1("shield", (task,))?.unbind())
    }

    fn report_error(&self, task: &Bound<'_, PyAny>) -> PyResult<()> {
        if !task.call_method0("cancelled")?.is_truthy()? {
            let error = task.call_method0("exception")?;
            if !error.is_none() {
                let context = PyDict::new(task.py());
                context.set_item("message", "unblocked account stop failed")?;
                context.set_item("exception", error)?;
                task.call_method0("get_loop")?
                    .call_method1("call_exception_handler", (context,))?;
            }
        }
        Ok(())
    }

    fn request(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        // account_operation holds the owner-loop lock through request, apply and result.
        if self.op == Operation::Initialize {
            let account = self.control.borrow(py);
            if !account.connected {
                return Err(PyConnectionError::new_err(
                    "Can't initialize a disconnected client",
                ));
            }
            if account.initialized {
                return Err(PyConnectionError::new_err("Client is already initialized"));
            }
        }
        let wire = self.control.borrow(py).wire.clone_ref(py);
        let query = if self.op == Operation::Logout {
            let boxed = match self.dialect {
                Dialect::Pyro => py
                    .import("pyrogram.raw.functions.auth")?
                    .call_method0("LogOut")?,
                Dialect::Modify => py
                    .import("telethon.tl.functions.auth")?
                    .call_method0("LogOutRequest")?,
            };
            Some((self.dialect, boxed.unbind()))
        } else {
            None
        };
        let result = wire
            .borrow_mut(py)
            .account_request(py, self.op.action(), query);
        result
    }

    fn apply(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if self.op == Operation::Logout
            && self.dialect == Dialect::Modify
            && value.is_instance_of::<PyBool>()
            && !value.is_truthy()?
        {
            return Ok(py.None());
        }
        let status = value
            .downcast::<PyDict>()
            .map_err(|_| PyTypeError::new_err("expected an account status object"))?;
        let field = |key: &str| {
            status
                .get_item(key)?
                .ok_or_else(|| PyValueError::new_err(format!("account reply is missing {key}")))
        };
        let state: String = field("state")?.extract()?;
        let connected: bool = field("connected")?.extract()?;
        let authorized: bool = field("authorized")?.extract()?;
        let id = status
            .get_item("self_id")?
            .map(|v| v.extract::<Option<i64>>())
            .transpose()?
            .flatten();
        let mut account = self.control.borrow_mut(py);
        let reported = status
            .get_item("initialized")?
            .map(|value| value.extract::<bool>())
            .transpose()?;
        let initialized = if self.op == Operation::Initialize {
            match (state.as_str(), connected, authorized, reported) {
                ("running" | "started" | "online", true, true, Some(true)) => true,
                // Apply an explicit loss of authorization, then fail in result()
                // after account_operation has awaited the storage reset.
                ("unauthorized", true, false, Some(false))
                | (
                    "disconnected" | "paused" | "logged_out" | "closed",
                    false,
                    false,
                    Some(false),
                ) if id.is_none() => false,
                _ => {
                    return Err(PyConnectionError::new_err(
                        "the parent did not confirm initialization",
                    ))
                }
            }
        } else {
            reported.unwrap_or_else(|| match state.as_str() {
                "running" | "started" | "online" => true,
                "connected" | "disconnected" | "paused" | "logged_out" | "closed"
                | "unauthorized" => false,
                _ => self.op == Operation::Start || account.initialized,
            }) && connected
                && authorized
        };
        let previous_id = account.self_id.or_else(|| {
            account
                .pyro
                .getattr(py, "me")
                .ok()?
                .getattr(py, "id")
                .ok()?
                .extract(py)
                .ok()
        });
        let reset = (!authorized && (account.authorized || self.op == Operation::Initialize))
            || (previous_id.is_some() && id.is_some() && previous_id != id);
        account.connectivity(py, connected, initialized, reset)?;
        account.authorized = authorized;
        account.self_id = if authorized { id.or(previous_id) } else { None };
        if reset || !connected {
            account.pyro.setattr(py, "me", py.None())?;
            account.modify.setattr(py, "me", py.None())?;
        }
        let storage = account.pyro.getattr(py, "storage")?;
        let write = if reset {
            account.wire.borrow_mut(py).forget_account();
            let tele = account.modify.bind(py);
            tele.setattr(
                "session",
                py.import("telethon.sessions")?
                    .call_method0("MemorySession")?,
            )?;
            tele.setattr("_authorized", py.None())?;
            tele.setattr("_phone", py.None())?;
            tele.getattr("_phone_code_hash")?.call_method0("clear")?;
            let cache_type = tele.getattr("_mb_entity_cache")?.get_type();
            tele.setattr("_mb_entity_cache", cache_type.call0()?)?;
            for (name, capacity) in [
                ("message_cache", "max_message_cache_size"),
                ("topic_cache", "max_topic_cache_size"),
                ("sticker_set_name_cache", "max_sticker_set_name_cache_size"),
            ] {
                let client = account.pyro.bind(py);
                let cache = client
                    .getattr(name)?
                    .get_type()
                    .call1((client.getattr(capacity)?,))?;
                client.setattr(name, cache)?;
            }
            py.import("_pagermaid_legacy_sdk")?
                .call_method1("reset_storage", (storage, account.self_id))?
                .unbind()
        } else if let Some(id) = account.self_id {
            storage.call_method1(py, "user_id", (id,))?
        } else {
            py.None()
        };
        if let Some(id) = account.self_id {
            let cache = account.modify.bind(py).getattr("_mb_entity_cache")?;
            if cache.getattr("self_id")?.extract::<Option<i64>>()? != Some(id) {
                cache.call_method1("set_self_user", (id, py.None(), py.None()))?;
            }
        }
        Ok(write)
    }

    fn result(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        clear_handlers: bool,
    ) -> PyResult<Py<PyAny>> {
        if self.op == Operation::Logout
            && self.dialect == Dialect::Modify
            && value.is_instance_of::<PyBool>()
            && !value.is_truthy()?
        {
            return Ok(false.into_pyobject(py)?.to_owned().into_any().unbind());
        }
        let account = self.control.borrow(py);
        let (connected, authorized) = (account.connected, account.authorized);
        let result = match self.op {
            Operation::Start | Operation::Initialize if !account.active() => {
                return Err(PyConnectionError::new_err(
                    "the parent did not start an authorized account",
                ))
            }
            Operation::Connect if !connected => {
                return Err(PyConnectionError::new_err(
                    "the parent did not connect the account",
                ))
            }
            Operation::Stop | Operation::Disconnect if connected => {
                return Err(PyConnectionError::new_err(
                    "the parent did not disconnect the account",
                ))
            }
            Operation::Logout if connected || authorized => {
                if self.dialect == Dialect::Pyro {
                    return Err(PyConnectionError::new_err(
                        "the parent did not confirm logout",
                    ));
                }
                false.into_pyobject(py)?.to_owned().into_any().unbind()
            }
            Operation::Stop => {
                if clear_handlers {
                    let dispatcher = account.pyro.bind(py).getattr("dispatcher")?;
                    if let Some(clear) = dispatcher.getattr_opt("remove_all_handlers")? {
                        clear.call0()?;
                    } else {
                        // A Modify-only generation can also use the primary.
                        // With no Pyro facade installed, this is the actual
                        // SDK group table and its native registration lock.
                        let lock = dispatcher.getattr("_groups_lock")?;
                        lock.call_method0("acquire")?;
                        let cleared = dispatcher.setattr("groups", PyDict::new(py));
                        lock.call_method0("release")?;
                        cleared?;
                    }
                }
                account.client(py, self.dialect)
            }
            Operation::Start => account.client(py, self.dialect),
            Operation::Connect if self.dialect == Dialect::Pyro => {
                authorized.into_pyobject(py)?.to_owned().into_any().unbind()
            }
            Operation::Status => (connected && authorized)
                .into_pyobject(py)?
                .to_owned()
                .into_any()
                .unbind(),
            Operation::Logout => true.into_pyobject(py)?.to_owned().into_any().unbind(),
            Operation::Initialize
            | Operation::Connect
            | Operation::Disconnect
            | Operation::LoadSession => py.None(),
        };
        Ok(result)
    }
}

/// Telethon.start keeps an already-authorized account and warns if supplied
/// credentials identify a different one. Use only identity confirmed by the
/// parent; never evaluate a login callback or transmit its arguments over IPC.
#[pyfunction]
fn _started<'py>(
    client: &Bound<'py, PyAny>,
    phone: &Bound<'py, PyAny>,
    bot_token: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = client.py();
    let mismatch = if bot_token.is_truthy()? {
        let id = client.getattr("_mb_entity_cache")?.getattr("self_id")?;
        if id.is_none() {
            false
        } else {
            let prefix = bot_token.call_method1("partition", (":",))?.get_item(0)?;
            !prefix.eq(id.str()?)?
        }
    } else if phone.is_truthy()? && !phone.is_callable() {
        let me = client.getattr("me")?;
        !me.is_none()
            && !py
                .import("telethon.utils")?
                .call_method1("parse_phone", (phone,))?
                .eq(me.getattr("phone")?)?
    } else {
        false
    };
    if mismatch {
        py.import("warnings")?.call_method1("warn", (
            "the session already had an authorized user; the supplied login did not change the account",
        ))?;
    }
    Ok(client.clone())
}

pub fn install(
    py: Python<'_>,
    wire: Py<Wire>,
    pyro: &Bound<'_, PyAny>,
    modify: &Bound<'_, PyAny>,
    owner_loop: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let disconnected = owner_loop.call_method0("create_future")?;
    crate::sdk::session::replace(pyro, modify, wire.bind(py), &disconnected, true)?;
    let account = Bound::new(
        py,
        Account {
            wire,
            pyro: pyro.clone().unbind(),
            modify: modify.clone().unbind(),
            owner_loop: owner_loop.clone().unbind(),
            lock: py.import("asyncio")?.call_method0("Lock")?.unbind(),
            disconnected: disconnected.unbind(),
            connected: true,
            initialized: true,
            authorized: true,
            self_id: None,
        },
    )?;
    let sdk = py.import("_pagermaid_legacy_sdk")?;
    sdk.add_function(wrap_pyfunction!(_started, &sdk)?)?;
    // Enter borrows the singleton. Use the standard non-owning context's
    // real exit methods, including its exception propagation and async shape.
    let managed = sdk.getattr("Managed")?;
    let borrowed = py.import("contextlib")?.getattr("nullcontext")?;
    for exit in ["__exit__", "__aexit__"] {
        managed.setattr(exit, borrowed.getattr(exit)?)?;
    }
    let inspect = py.import("inspect")?;
    let bind = sdk.getattr("account_method")?;
    for (dialect, client) in [(Dialect::Pyro, pyro), (Dialect::Modify, modify)] {
        client.setattr("_pagermaid_account", &account)?;
        let base = match dialect {
            Dialect::Pyro => py.import("pyrogram")?.getattr("Client")?,
            Dialect::Modify => py.import("telethon")?.getattr("TelegramClient")?,
        };
        for (name, op) in [
            ("start", Operation::Start),
            ("connect", Operation::Connect),
            ("initialize", Operation::Initialize),
            ("disconnect", Operation::Disconnect),
            ("log_out", Operation::Logout),
            ("stop", Operation::Stop),
            ("is_user_authorized", Operation::Status),
            ("load_session", Operation::LoadSession),
        ] {
            if (dialect == Dialect::Modify
                && matches!(
                    op,
                    Operation::Stop | Operation::Initialize | Operation::LoadSession
                ))
                || (dialect == Dialect::Pyro && op == Operation::Status)
            {
                continue;
            }
            let native = base.getattr(name)?;
            let signature =
                inspect.call_method1("signature", (native.call_method1("__get__", (client,))?,))?;
            let method = Bound::new(
                py,
                Method {
                    control: account.clone().unbind(),
                    dialect,
                    op,
                    signature: signature.unbind(),
                },
            )?;
            let slot = format!("_pagermaid_{name}");
            client.setattr(slot.as_str(), method)?;
            // The descriptor finds the control on its receiver. Unbound calls
            // through type(bot) therefore use the very same managed transport.
            client
                .get_type()
                .setattr(name, bind.call1((native, slot))?)?;
        }
    }
    Ok(())
}
