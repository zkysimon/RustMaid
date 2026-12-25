use pyo3::{
    exceptions::{PyKeyError, PyRuntimeError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyTuple, PyType},
};
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

use crate::dialect::Dialect;

mod command;
mod dispatcher;
pub(crate) use command::{calling_owner, finish_signature, CommandHandler};
pub(crate) use dispatcher::{import_clear, remove_all_handlers, DispatcherState};

pub(crate) fn flag(options: &Bound<'_, PyDict>, name: &str, default: bool) -> PyResult<bool> {
    options
        .get_item(name)?
        .map(|v| v.is_truthy())
        .unwrap_or(Ok(default))
}

fn truth(event: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    Ok(event
        .getattr(name)
        .ok()
        .map(|v| v.is_truthy())
        .transpose()?
        .unwrap_or(false))
}

#[pyclass(weakref)]
pub(crate) struct Facade {
    pub dispatcher: DispatcherState,
    pub entries: Py<PyList>,
    pub state: Arc<crate::startup::Startup>,
    pub next_handler: AtomicU64,
    pub callbacks: Py<PyDict>,
    pub glue: Py<PyModule>,
    pub scopes: Py<PyDict>,
    pub loader: Option<crate::imports::Loader>,
    pub revision: AtomicU64,
    pub published: AtomicU64,
    #[pyo3(get)]
    pub lifecycle_lock: Py<PyAny>,
    pub lifecycle_context: Py<PyAny>,
    #[pyo3(get)]
    pub shared: Py<PyDict>,
}

impl Facade {
    fn lifecycle<'py>(slf: Bound<'py, Self>, phase: &str) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let glue = slf.borrow().glue.bind(py).clone();
        let hooks: &[&str] = match phase {
            "reload_pre" => &["reload_pre_exec"],
            "reload_resume" | "reload_retire" => &[],
            "startup" | "load_all" => &["load_success_exec", "startup"],
            "reloaded" => &["load_success_exec"],
            _ => unreachable!("unknown lifecycle phase"),
        };
        let hooks = PyTuple::new(py, hooks.iter().copied())?;
        glue.call_method1("lifecycle", (slf, phase, hooks))
    }

    /// Parent control-plane use only: the worker must independently fence
    /// dispatch and lifecycle requests until the retirement receipt is sent.
    pub(crate) fn can_unload(&self, py: Python<'_>, plugin: &str) -> PyResult<bool> {
        Ok(self.unload_routes(py, plugin, false, false)?.is_some())
    }

    pub(crate) fn unload(&self, py: Python<'_>, plugin: &str) -> PyResult<bool> {
        let Some((target, rows)) = self.unload_routes(py, plugin, true, false)? else {
            return Ok(false);
        };
        let Some(management) =
            crate::imports::plan_management_removal(self, target.bind(py), plugin)?
        else {
            return Ok(false);
        };
        // No Python callback or await may intervene between the final check
        // and publication. Keep old callback IDs as inert tombstones; never
        // bind them to a replacement module. The new wire report excludes them.
        self.state.retire(plugin);
        for (index, key) in rows.into_iter().rev() {
            self.callbacks.bind(py).set_item(key.bind(py), py.None())?;
            self.entries.bind(py).del_item(index)?;
        }
        self.prune_plugins(py, |name| name == plugin)?;
        management.apply(py, plugin)?;
        crate::imports::cleanup_unloaded(target.bind(py))?;
        Ok(true)
    }

    pub(crate) fn unload_routes(
        &self,
        py: Python<'_>,
        plugin: &str,
        commit: bool,
        replace: bool,
    ) -> PyResult<Option<(Py<PyAny>, Vec<(usize, Py<PyTuple>)>)>> {
        let Some((target, commands)) =
            crate::imports::unload_plan(self, py, plugin, commit, replace)?
        else {
            return Ok(None);
        };
        if self.dispatcher.pending_cutoff().is_some() {
            return Ok(None);
        }
        let mut rows = Vec::new();
        let mut observed = HashSet::new();
        let active = self.active_plugins(py)?;
        if !active.iter().any(|name| name.eq(plugin).unwrap_or(false)) {
            return Ok(None);
        }
        for (index, row) in self.entries.bind(py).iter().enumerate() {
            let id: String = row.get_item("plugin")?.extract()?;
            let key = PyTuple::new(py, [row.get_item("plugin")?, row.get_item("handler")?])?;
            let route = self.callbacks.bind(py).get_item(&key)?;
            if let Some(route) = route.filter(|r| !r.is_none()) {
                let route = route.downcast::<Route>()?.borrow();
                if id != plugin {
                    if route.registered_by.as_deref() == Some(plugin) {
                        return Ok(None);
                    }
                    continue;
                }
                let command: Option<String> = row.get_item("command")?.extract()?;
                let kind: String = row.get_item("kind")?.extract()?;
                let Some(command) = command else {
                    return Ok(None);
                };
                // Canonical listeners produce one message row and, unless
                // ignore_edited was declared, one edited row. Pyro's command
                // listener has no SDK
                // dispatcher checker. No raw handlers or cross-owner registration.
                if !commands.contains(&(command.clone(), kind.clone()))
                    || !observed.insert((command, kind))
                    || route.registered_by.is_some()
                    || (row.get_item("dialect")?.eq("pyro")? && route.checker.is_some())
                    || route.raw_pyro
                    || route.options.is_none()
                {
                    return Ok(None);
                }
                rows.push((index, key.unbind()));
            } else if id == plugin {
                return Ok(None);
            }
        }
        if observed.len() != commands.len() {
            return Ok(None);
        }
        Ok(Some((target, rows)))
    }

    pub(crate) fn globally_passive_routes(
        &self,
        py: Python<'_>,
        expected: &std::collections::BTreeMap<String, Vec<(String, String)>>,
    ) -> PyResult<bool> {
        let mut observed = HashSet::new();
        for row in self.entries.bind(py) {
            let id: String = row.get_item("plugin")?.extract()?;
            let (command, kind): (Option<String>, String) = (
                row.get_item("command")?.extract()?,
                row.get_item("kind")?.extract()?,
            );
            let Some(command) = command else {
                return Ok(false);
            };
            let Some(profile) = expected.get(&id) else {
                return Ok(false);
            };
            if !profile.contains(&(command.clone(), kind.clone()))
                || !observed.insert((id.clone(), command, kind))
            {
                return Ok(false);
            }
            let Some(route) = self
                .callbacks
                .bind(py)
                .get_item((id.as_str(), row.get_item("handler")?))?
            else {
                return Ok(false);
            };
            if route.is_none() {
                return Ok(false);
            }
            let route = route.downcast::<Route>()?.borrow();
            if route.registered_by.is_some()
                || route.raw_pyro
                || route.options.is_none()
                || (row.get_item("dialect")?.eq("pyro")? && route.checker.is_some())
            {
                return Ok(false);
            }
        }
        Ok(observed.len() == expected.values().map(Vec::len).sum::<usize>())
    }

    pub fn loader(&self) -> PyResult<&crate::imports::Loader> {
        self.loader
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("legacy facade detached"))
    }

    pub fn active_plugins<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        Ok(self
            .shared
            .bind(py)
            .get_item("_legacy_active_plugins")?
            .ok_or_else(|| PyRuntimeError::new_err("legacy facade detached"))?
            .downcast_into::<PyList>()?)
    }

    pub fn prune_plugins(&self, py: Python<'_>, remove: impl Fn(&str) -> bool) -> PyResult<()> {
        let active = self.active_plugins(py)?;
        for i in (0..active.len()).rev() {
            if remove(active.get_item(i)?.str()?.to_str()?) {
                active.del_item(i)?;
            }
        }
        Ok(())
    }

    pub fn discard_failed(&self, py: Python<'_>, failed_scopes: &HashSet<usize>) -> PyResult<()> {
        let rows = self.entries.bind(py);
        let before = rows.len();
        for i in (0..rows.len()).rev() {
            let row = rows.get_item(i)?;
            let plugin = row.get_item("plugin")?.extract::<String>()?;
            let key = (plugin.as_str(), row.get_item("handler")?);
            let callbacks = self.callbacks.bind(py);
            let callback = callbacks
                .get_item(&key)?
                .ok_or_else(|| PyKeyError::new_err("unbound legacy registration"))?;
            if callback.is_none() {
                continue;
            }
            let callback = callback.downcast_into::<Route>()?;
            let route = callback.borrow();
            if self.state.failed(&plugin)
                || route
                    .registered_by
                    .as_deref()
                    .is_some_and(|owner| self.state.failed(owner))
                || (!failed_scopes.is_empty()
                    && crate::startup::failed_callable(route.callback.bind(py), failed_scopes)?)
            {
                callbacks.del_item(key)?;
                rows.del_item(i)?;
            }
        }
        if self.state.issue_count() > 0 {
            self.prune_plugins(py, |id| self.state.failed(id))?;
        }
        if rows.len() != before {
            self.rebuild_dispatcher_groups(py)?;
        }
        Ok(())
    }
}

#[pymethods]
impl Facade {
    fn startup<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "startup")
    }

    fn load_all<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "load_all")
    }

    fn reload_pre<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "reload_pre")
    }

    fn reload_resume<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "reload_resume")
    }

    fn reload_retire<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "reload_retire")
    }

    fn reloaded<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::lifecycle(slf, "reloaded")
    }

    fn lifecycle_scope<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stack = py.import("contextlib")?.call_method0("ExitStack")?;
        let finished = py.import("asyncio")?.call_method0("Event")?;
        let context = self.lifecycle_context.bind(py);
        let token = context.call_method1("set", (&finished,))?;
        // Child tasks inherit the event. Mark it finished before restoring the
        // parent's context, including when refresh or a startup hook is cancelled.
        stack.call_method1("callback", (context.getattr("reset")?, token))?;
        stack.call_method1("callback", (finished.getattr("set")?,))?;
        Ok(stack)
    }

    #[getter]
    fn in_lifecycle(&self, py: Python<'_>) -> PyResult<bool> {
        let enclosing = self
            .lifecycle_context
            .bind(py)
            .call_method1("get", (py.None(),))?;
        Ok(!enclosing.is_none() && !enclosing.call_method0("is_set")?.is_truthy()?)
    }

    fn refresh_plugins<'py>(
        slf: &Bound<'py, Self>,
        phase: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        crate::imports::refresh_plugins(slf, phase)?;
        let runtime = slf.borrow();
        let revision = runtime.revision.load(Ordering::Relaxed);
        if phase != "load_all" || revision == runtime.published.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let py = slf.py();
        let receipt = runtime
            .loader()?
            .bridge
            .bind(py)
            .getattr("wire")?
            .call_method0("publish_registrations")?;
        if receipt.call_method0("done")?.is_truthy()? {
            runtime._publication_done(revision, &receipt)?;
        } else {
            let callback = py
                .import("functools")?
                .call_method1("partial", (slf.getattr("_publication_done")?, revision))?;
            receipt.call_method1("add_done_callback", (callback,))?;
        }
        Ok(Some(receipt))
    }

    fn _publication_done(&self, revision: u64, receipt: &Bound<'_, PyAny>) -> PyResult<()> {
        if !receipt.call_method0("cancelled")?.is_truthy()?
            && receipt.call_method0("exception")?.is_none()
        {
            self.published.fetch_max(revision, Ordering::Relaxed);
        }
        Ok(())
    }

    fn shutdown<'py>(slf: Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let glue = slf.borrow().glue.bind(slf.py()).clone();
        glue.call_method1("shutdown", (slf,))
    }

    fn detach(&mut self, py: Python<'_>) -> PyResult<()> {
        // Shutdown and failed startup share this path. Release SDK bindings even
        // when closing the database fails.
        let closed = self
            .shared
            .bind(py)
            .get_item("sqlite")?
            .filter(|db| !db.is_none())
            .map(|db| db.call_method0("close"))
            .transpose();
        for scope in self.scopes.bind(py).values() {
            scope.call_method0("detach")?;
        }
        self.scopes.bind(py).clear();
        self.loader = None;
        self.callbacks.bind(py).clear();
        self.entries.bind(py).call_method0("clear")?;
        self.detach_dispatcher(py)?;
        if let Some(dialogs) = self.shared.bind(py).get_item("_dialogs")? {
            dialogs.call_method0("detach")?;
        }
        crate::sdk_methods::release(self.shared.bind(py))?;
        self.shared.bind(py).clear();
        closed.map(|_| ())
    }

    fn issues<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        self.state.issues(py)
    }

    fn registrations<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let result = PyList::empty(py);
        let cutoff = self.dispatcher.pending_cutoff();
        for entry in self.entries.bind(py) {
            if dispatcher::before_clear(&entry, cutoff)? {
                continue;
            }
            let key = (entry.get_item("plugin")?, entry.get_item("handler")?);
            if self
                .callbacks
                .bind(py)
                .get_item(key)?
                .is_some_and(|route| !route.is_none())
            {
                result.append(entry.downcast::<PyDict>()?.copy()?)?;
            }
        }
        Ok(result)
    }

    // The parent accepts additive snapshots. Keep descriptors for IDs it can
    // already send, even after a dispatcher clear has released their callbacks.
    fn _wire_registrations<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        self.dispatcher
            .reported
            .store(self.next_handler.load(Ordering::Relaxed), Ordering::Relaxed);
        let result = PyList::empty(py);
        for row in self.entries.bind(py) {
            result.append(row.downcast::<PyDict>()?.copy()?)?;
        }
        Ok(result)
    }

    fn dispatch<'py>(
        &self,
        py: Python<'py>,
        plugin_id: &str,
        handler_id: &str,
        event: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.state.failed(plugin_id) {
            return Err(PyKeyError::new_err(format!("{plugin_id}/{handler_id}")));
        }
        let key = (plugin_id, handler_id);
        let route = self
            .callbacks
            .bind(py)
            .get_item(key)?
            .ok_or_else(|| PyKeyError::new_err(format!("{plugin_id}/{handler_id}")))?;
        if route.is_none() {
            return self
                .glue
                .bind(py)
                .call_method1("_maybe_await", ("skipped",));
        }
        self.state.mark_dispatched(plugin_id);
        self.glue.bind(py).call_method1("dispatch", (route, event))
    }
}

#[derive(Clone, Copy)]
enum Argument {
    Event,
    Client,
    Service(&'static str),
    Default,
}

struct Parameter {
    name: String,
    source: Argument,
    positional_only: bool,
    default_value: Py<PyAny>,
}

fn plan(function: &Bound<'_, PyAny>) -> PyResult<Vec<Parameter>> {
    let py = function.py();
    let params = py
        .import("inspect")?
        .call_method1("signature", (function,))?
        .getattr("parameters")?;
    let empty = py
        .import("inspect")?
        .getattr("Parameter")?
        .getattr("empty")?;
    let mut specs = Vec::new();
    for parameter in params.call_method0("values")?.try_iter()? {
        let parameter = parameter?;
        let kind: i32 = parameter.getattr("kind")?.extract()?;
        if kind == 2 || kind == 4 {
            continue;
        }
        let name: String = parameter.getattr("name")?.extract()?;
        let annotation = parameter.getattr("annotation")?;
        let annotation = annotation
            .getattr("__name__")
            .unwrap_or(annotation)
            .extract::<String>()
            .unwrap_or_default();
        let label = annotation
            .trim_matches(['\'', '"'])
            .rsplit('.')
            .next()
            .unwrap_or("");
        let service = |text: &str| match text {
            "Message" | "Event" | "message" | "context" | "event" | "msg" => Some(Argument::Event),
            "Client" | "TelegramClient" | "Bot" | "bot" | "client" => Some(Argument::Client),
            "Config" | "config" => Some(Argument::Service("Config")),
            "AsyncClient" => Some(Argument::Service("AsyncClient")),
            "SqliteDict" | "sqlite" => Some(Argument::Service("SqliteDict")),
            "AsyncIOScheduler" | "scheduler" => Some(Argument::Service("AsyncIOScheduler")),
            "Logger" | "logger" | "logs" => Some(Argument::Service("Logger")),
            _ => None,
        };
        let source = service(label).or_else(|| service(&name));
        let default = parameter.getattr("default")?;
        let defaulted = !default.is(&empty);
        specs.push((name, source, kind, defaulted, default.unbind()));
    }
    let count = specs.len();
    specs
        .into_iter()
        .enumerate()
        .map(|(index, (name, source, kind, defaulted, default_value))| {
            let source = match source {
                Some(source) => source,
                None if defaulted => Argument::Default,
                None if kind != 3 && count == 1 => Argument::Event,
                None if kind != 3 && count == 2 && index == 0 => Argument::Client,
                None if kind != 3 && count == 2 => Argument::Event,
                _ => {
                    return Err(PyTypeError::new_err(format!(
                        "cannot inject required plugin argument {name}"
                    )))
                }
            };
            Ok(Parameter {
                name,
                source,
                positional_only: kind == 0,
                default_value,
            })
        })
        .collect()
}

pub(crate) struct Staging {
    pub entries: Py<PyList>,
    pub callbacks: Py<PyDict>,
}

#[pyclass]
pub(crate) struct Owner {
    pub id: String,
    pub dialect: Dialect,
    pub client: Py<PyAny>,
    pub services: Py<PyAny>,
    pub commands: Py<PyModule>,
    pub active: Py<PyDict>,
    pub claims: Py<PyDict>,
    pub lock: Py<PyAny>,
    pub alias: Py<PyAny>,
    pub permission_name: Py<PyAny>,
    pub messages: Py<crate::message::MessageApi>,
    pub hooks: Option<Py<PyAny>>,
    pub facade: Py<Facade>,
    pub staging: Option<Staging>,
    pub retired: Arc<AtomicBool>,
}

impl Owner {
    fn add(
        &self,
        py: Python<'_>,
        mut route: Route,
        kind: &str,
        priority: i32,
    ) -> PyResult<Py<Route>> {
        let facade = self.facade.borrow(py);
        if self.retired.load(Ordering::Relaxed) {
            return Err(PyRuntimeError::new_err("legacy owner detached"));
        }
        let row = PyDict::new(py);
        if self.staging.is_none() {
            facade.state.check(&self.id)?;
            route.registered_by = facade.state.executing().filter(|owner| owner != &self.id);
            if let Some(owner) = &route.registered_by {
                facade.state.check(owner)?;
            }
        }
        let handler = facade
            .next_handler
            .fetch_add(1, Ordering::Relaxed)
            .to_string();
        row.set_item("plugin", &self.id)?;
        row.set_item("handler", &handler)?;
        row.set_item("dialect", self.dialect.name())?;
        row.set_item(
            "command",
            route.subcommand.as_ref().or(route.command.as_ref()),
        )?;
        row.set_item("kind", kind)?;
        row.set_item("priority", priority)?;
        if route.first {
            row.set_item("first", true)?;
        }
        row.set_item("sudo", route.command.is_some())?;
        row.set_item("stop", route.stop)?;
        if let Some(options) = &route.options {
            let options = options.bind(py);
            if let Some(parent) = options.get_item("__parent_command")? {
                row.set_item("parent", parent)?;
                row.set_item("allow_parent", flag(options, "allow_parent", false)?)?;
            }
            let admin = flag(options, "need_admin", false)?;
            let plugin = flag(options, "is_plugin", true)?;
            row.set_item("need_admin", admin)?;
            row.set_item("disallow_alias", flag(options, "disallow_alias", false)?)?;
            if let Some(cmd) = &route.command {
                row.set_item(
                    "permission",
                    self.permission_name.bind(py).call1((
                        plugin,
                        admin,
                        route.subcommand.as_ref().unwrap_or(cmd),
                    ))?,
                )?;
            }
            for key in ["description", "parameters"] {
                if let Some(text) = options
                    .get_item(key)?
                    .and_then(|v| v.extract::<String>().ok())
                {
                    row.set_item(key, text)?;
                }
            }
        }
        if self.dialect == Dialect::Pyro {
            if let Some(handler) = &route.checker {
                if self.staging.is_some() {
                    return Err(PyRuntimeError::new_err(
                        "candidate registered a raw SDK handler",
                    ));
                }
                facade.record_dispatcher_handler(py, handler.bind(py), priority, route.first)?;
            }
        }
        let route = Py::new(py, route)?;
        let (callbacks, entries) = match &self.staging {
            Some(staged) => (&staged.callbacks, &staged.entries),
            None => (&facade.callbacks, &facade.entries),
        };
        callbacks
            .bind(py)
            .set_item((&self.id, handler), route.bind(py))?;
        entries.bind(py).append(row)?;
        Ok(route)
    }

    fn native(
        &self,
        callback: &Bound<'_, PyAny>,
        checker: &Bound<'_, PyAny>,
        kind: &str,
        priority: i32,
        inject: bool,
        first: bool,
    ) -> PyResult<Py<Route>> {
        let py = callback.py();
        let mut route = Route::new(py, self, callback, inject)?;
        route.checker = Some(checker.clone().unbind());
        route.first = first;
        route.raw_pyro = kind == "raw" && self.dialect == Dialect::Pyro;
        self.add(py, route, kind, priority)
    }
}

fn partial<'py>(
    method: Bound<'py, PyAny>,
    argument: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    method
        .py()
        .import("functools")?
        .call_method1("partial", (method, argument))
}

#[pymethods]
impl Owner {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.client)?;
        visit.call(&self.services)?;
        visit.call(&self.commands)?;
        visit.call(&self.active)?;
        visit.call(&self.claims)?;
        visit.call(&self.lock)?;
        visit.call(&self.alias)?;
        visit.call(&self.permission_name)?;
        visit.call(&self.messages)?;
        visit.call(&self.hooks)?;
        visit.call(&self.facade)?;
        if let Some(staged) = &self.staging {
            visit.call(&staged.entries)?;
            visit.call(&staged.callbacks)?;
        }
        Ok(())
    }

    #[pyo3(signature=(func, command))]
    fn _builtin_command<'py>(
        slf: &Bound<'py, Self>,
        func: &Bound<'py, PyAny>,
        command: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        CommandHandler::builtin(slf, func, command)
    }

    #[pyo3(signature=(**options), text_signature="($self, **args)")]
    fn listener<'py>(
        slf: Bound<'py, Self>,
        options: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = options.cloned().unwrap_or_else(|| PyDict::new(slf.py()));
        partial(slf.getattr("register")?, options.as_any())
    }

    fn raw_listener<'py>(
        slf: Bound<'py, Self>,
        filter_s: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        partial(slf.getattr("register_raw")?, filter_s)
    }

    fn register_raw<'py>(
        &self,
        py: Python<'py>,
        filter: &Bound<'py, PyAny>,
        function: Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handler = py
            .import("pyrogram.handlers")?
            .getattr("MessageHandler")?
            .call1((&function, filter))?;
        self.native(&function, &handler, "message", 2, true, false)?;
        Ok(function)
    }

    fn register<'py>(
        slf: Bound<'py, Self>,
        options: &Bound<'py, PyDict>,
        function: Bound<'py, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let owner = slf.borrow();
        let mut priority: i32 = options
            .get_item("priority")?
            .map(|v| v.extract())
            .transpose()?
            .unwrap_or(50);
        if !(0..=100).contains(&priority) {
            return Err(PyValueError::new_err("priority must be between 0 and 100"));
        }
        if priority == 0 && flag(options, "is_plugin", true)? {
            priority = 1;
        }
        let command: Option<String> = options
            .get_item("command")?
            .map(|v| v.extract())
            .transpose()?
            .flatten();
        let parent: Option<String> = options
            .get_item("__parent_command")?
            .map(|v| v.extract())
            .transpose()?;
        let route_name = command.as_ref().map(|c| {
            parent
                .as_ref()
                .map_or_else(|| c.clone(), |p| format!("{p} {c}"))
        });
        let skip_parent = parent.is_some() && !flag(options, "allow_parent", false)?;
        // Keep the public callback's identity when listeners are stacked. The
        // dispatch plan still binds the underlying plugin function's arguments.
        let func = CommandHandler::route_callback(&function)?;
        let (matcher, expression) = make_matcher(py, &owner, route_name.as_deref(), options)?;
        let top = command
            .as_deref()
            .filter(|name| !name.is_empty() && parent.is_none());
        let name = top.and(expression.as_deref());
        let handler = CommandHandler::owned(&slf, &function, name)?;
        if let (Some(logical), Some(effective)) = (top, name) {
            CommandHandler::state(&handler)?
                .expect("owned command")
                .borrow_mut()
                .remember_parent(logical, effective);
        }
        for kind in ["message", "edited"] {
            if kind == "edited" && flag(options, "ignore_edited", false)? {
                continue;
            }
            let mut route = Route::new(py, &owner, &func, true)?;
            route.options = Some(options.clone().unbind());
            route.command = route_name.clone();
            route.subcommand = parent.as_ref().and(command.clone());
            route.matcher = matcher.as_ref().map(|m| m.clone_ref(py));
            route.expression = expression.clone();
            route.stop = flag(options, "block_process", false)? || skip_parent;
            if owner.dialect == Dialect::Modify {
                route.checker = modify_builder(py, options, kind)?;
            }
            let group = priority
                + i32::from(
                    owner.dialect == Dialect::Pyro && command.is_none() && kind == "edited",
                );
            let saved = owner.add(py, route, kind, group)?;
            if kind == "message" {
                command::set_registered_handler(&handler, saved.bind(py), &owner)?;
            }
        }
        Ok(handler.unbind())
    }

    #[pyo3(signature=(handler, group=0, **_options))]
    fn add_handler<'py>(
        &self,
        py: Python<'py>,
        handler: Bound<'py, PyAny>,
        group: i32,
        _options: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<(Bound<'py, PyAny>, i32)> {
        self.add_dispatcher_handler(py, &handler, group, false)?;
        Ok((handler, group))
    }

    fn add_dispatcher_handler(
        &self,
        py: Python<'_>,
        handler: &Bound<'_, PyAny>,
        group: i32,
        #[pyo3(from_py_with = PyAnyMethods::is_truthy)] first: bool,
    ) -> PyResult<()> {
        let module = py.import("pyrogram.handlers")?;
        for (name, kind) in [
            ("EditedMessageHandler", "edited"),
            ("MessageHandler", "message"),
            ("RawUpdateHandler", "raw"),
        ] {
            let native = module.getattr(name)?;
            if handler.is_instance(&native)? {
                self.native(
                    &crate::sdk_methods::route_callback(handler, &native)?,
                    handler,
                    kind,
                    group,
                    false,
                    first,
                )?;
                return Ok(());
            }
        }
        let dispatcher = self.client.bind(py).getattr("dispatcher")?;
        // The pinned SDK exposes the accepted raw constructors for each parser.
        // Filter by these before invoking a parser that may fetch related messages.
        for (class, updates) in [
            ("DeletedMessagesHandler", "DELETE_MESSAGES_UPDATES"),
            ("CallbackQueryHandler", "CALLBACK_QUERY_UPDATES"),
            ("UserStatusHandler", "USER_STATUS_UPDATES"),
            ("InlineQueryHandler", "BOT_INLINE_QUERY_UPDATES"),
            ("PollHandler", "POLL_UPDATES"),
            ("ChosenInlineResultHandler", "CHOSEN_INLINE_RESULT_UPDATES"),
            ("ChatMemberUpdatedHandler", "CHAT_MEMBER_UPDATES"),
            ("ChatJoinRequestHandler", "CHAT_JOIN_REQUEST_UPDATES"),
            ("StoryHandler", "NEW_STORY_UPDATES"),
            ("PreCheckoutQueryHandler", "PRE_CHECKOUT_QUERY_UPDATES"),
            ("ShippingQueryHandler", "SHIPPING_QUERY_UPDATES"),
            ("MessageReactionHandler", "MESSAGE_REACTION_UPDATES"),
            (
                "MessageReactionCountHandler",
                "MESSAGE_REACTION_COUNT_UPDATES",
            ),
            ("ChatBoostHandler", "CHAT_BOOST_UPDATES"),
            ("PurchasedPaidMediaHandler", "PURCHASED_PAID_MEDIA_UPDATES"),
            ("BusinessConnectionHandler", "BUSINESS_CONNECTION_UPDATES"),
            ("BusinessMessageHandler", "NEW_BUSINESS_MESSAGE_UPDATES"),
            (
                "EditedBusinessMessageHandler",
                "EDITED_BUSINESS_MESSAGE_UPDATES",
            ),
            (
                "DeletedBusinessMessagesHandler",
                "DELETED_BUSINESS_MESSAGES_UPDATES",
            ),
            ("ManagedBotUpdatedHandler", "MANAGED_BOT_UPDATES"),
            ("GuestMessageHandler", "GUEST_MESSAGE_UPDATES"),
            ("StoppedMessageGenerationHandler", "USER_TYPING_UPDATES"),
        ] {
            if let Ok(native) = module.getattr(class) {
                if handler.is_instance(&native)? {
                    let accepted = py
                        .import("builtins")?
                        .call_method1("tuple", (dispatcher.getattr(updates)?,))?;
                    let saved = self.native(
                        &handler.getattr("callback")?,
                        handler,
                        "raw",
                        group,
                        false,
                        first,
                    )?;
                    saved.borrow_mut(py).pyro_updates = Some(accepted.unbind());
                    saved.borrow_mut(py).raw_pyro = false;
                    return Ok(());
                }
            }
        }
        Err(PyTypeError::new_err(format!(
            "unsupported Pyrogram handler {}",
            handler.get_type().name()?
        )))
    }

    #[pyo3(signature=(callback, event=None))]
    fn add_event_handler(
        &self,
        py: Python<'_>,
        callback: &Bound<'_, PyAny>,
        event: Option<Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let events = py.import("telethon.events")?;
        let registered = events.call_method1("_get_handlers", (callback,))?;
        let builders = if registered.is_none() {
            let event = event
                .filter(|v| !v.is_none())
                .unwrap_or(events.getattr("Raw")?);
            vec![if event.is_instance_of::<PyType>() {
                event.call0()?
            } else {
                event
            }]
        } else {
            registered.try_iter()?.collect::<PyResult<Vec<_>>>()?
        };
        for builder in builders {
            let kind = if builder.is_instance(&events.getattr("MessageEdited")?)? {
                "edited"
            } else if builder.is_instance(&events.getattr("NewMessage")?)? {
                "message"
            } else if builder.is_instance(
                &py.import("telethon.events.common")?
                    .getattr("EventBuilder")?,
            )? {
                "raw"
            } else {
                return Err(PyTypeError::new_err(format!(
                    "unsupported Telethon builder {}",
                    builder.get_type().name()?
                )));
            };
            let priority = if callback.hasattr("_priority")? {
                callback.getattr("_priority")?.extract()?
            } else {
                50
            };
            let saved = self.native(callback, &builder, kind, priority, false, false)?;
            saved.borrow_mut(py).build_event =
                kind == "raw" && !builder.is_instance(&events.getattr("Raw")?)?;
        }
        Ok(())
    }
}

fn command_pattern(prefix: &str, command: &str) -> String {
    format!(r"^((?-i:{prefix}))(?:{command})(?: |$)([\s\S]*)")
}

fn command_arguments<'py>(found: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    // The generated tail follows any captures in the plugin's command expression.
    found.call_method1("group", (found.getattr("lastindex")?,))
}

fn make_matcher(
    py: Python<'_>,
    owner: &Owner,
    command: Option<&str>,
    options: &Bound<'_, PyDict>,
) -> PyResult<(Option<Py<PyAny>>, Option<String>)> {
    let re = py.import("re")?;
    if let Some(command) = command {
        let disallow = flag(options, "disallow_alias", false)?;
        let effective = if let Some(parent) = options.get_item("__parent_command")? {
            let child: String = options.get_item("command")?.unwrap().extract()?;
            format!(
                "{} {child}",
                owner
                    .alias
                    .bind(py)
                    .call1((parent, disallow))?
                    .extract::<String>()?
            )
        } else {
            owner
                .alias
                .bind(py)
                .call1((command, disallow))?
                .extract::<String>()?
        };
        // Validate the command expression at registration and cache its sudo matcher.
        let pattern = command_pattern("/", &effective);
        return Ok((
            Some(
                re.call_method1("compile", (pattern, re.getattr("IGNORECASE")?))?
                    .unbind(),
            ),
            Some(effective),
        ));
    }
    let Some(pattern) = options.get_item("pattern")?.filter(|v| !v.is_none()) else {
        return Ok((None, None));
    };
    let pattern = if pattern.extract::<String>().is_ok() {
        re.call_method1("compile", (pattern, re.getattr("IGNORECASE")?))?
    } else {
        pattern
    };
    Ok((Some(pattern.unbind()), None))
}

fn modify_builder(
    py: Python<'_>,
    options: &Bound<'_, PyDict>,
    kind: &str,
) -> PyResult<Option<Py<PyAny>>> {
    let native = PyDict::new(py);
    for (key, value) in options.iter() {
        let name: String = key.extract()?;
        if matches!(
            name.as_str(),
            "__parent_command"
                | "command"
                | "allow_parent"
                | "disallow_alias"
                | "need_admin"
                | "description"
                | "parameters"
                | "diagnostics"
                | "ignore_edited"
                | "ignore_reacted"
                | "ignore_forwarded"
                | "is_plugin"
                | "groups_only"
                | "privates_only"
                | "support_inline"
                | "priority"
                | "block_process"
                | "incoming"
                | "outgoing"
                | "pattern"
        ) {
            continue;
        }
        native.set_item(key, value)?;
    }
    if native.is_empty() {
        return Ok(None);
    }
    let name = if kind == "edited" {
        "MessageEdited"
    } else {
        "NewMessage"
    };
    Ok(Some(
        py.import("telethon.events")?
            .getattr(name)?
            .call((), Some(&native))?
            .unbind(),
    ))
}

#[pyclass(weakref)]
pub(crate) struct Route {
    #[pyo3(get)]
    callback: Py<PyAny>,
    owner_retired: Arc<AtomicBool>,
    #[pyo3(get)]
    client: Py<PyAny>,
    #[pyo3(get)]
    checker: Option<Py<PyAny>>,
    #[pyo3(get)]
    telethon: bool,
    #[pyo3(get)]
    raw_pyro: bool,
    registered_by: Option<String>,
    first: bool,
    pyro_updates: Option<Py<PyAny>>,
    build_event: bool,
    run_in_executor: bool,
    #[pyo3(get)]
    stop: bool,
    #[pyo3(get)]
    legacy: bool,
    services: Py<PyAny>,
    active: Py<PyDict>,
    claims: Py<PyDict>,
    #[pyo3(get)]
    lock: Py<PyAny>,
    hooks: Option<Py<PyAny>>,
    parameters: Vec<Parameter>,
    messages: Py<crate::message::MessageApi>,
    options: Option<Py<PyDict>>,
    command: Option<String>,
    subcommand: Option<String>,
    matcher: Option<Py<PyAny>>,
    expression: Option<String>,
}

impl Route {
    fn new(
        py: Python<'_>,
        owner: &Owner,
        function: &Bound<'_, PyAny>,
        legacy: bool,
    ) -> PyResult<Self> {
        Ok(Self {
            callback: function.clone().unbind(),
            owner_retired: owner.retired.clone(),
            client: owner.client.clone_ref(py),
            checker: None,
            telethon: owner.dialect == Dialect::Modify,
            raw_pyro: false,
            registered_by: None,
            first: false,
            pyro_updates: None,
            build_event: false,
            run_in_executor: !legacy
                && owner.dialect == Dialect::Pyro
                && crate::sdk_methods::runs_in_executor(function)?,
            stop: false,
            legacy,
            services: owner.services.clone_ref(py),
            active: owner.active.clone_ref(py),
            claims: owner.claims.clone_ref(py),
            lock: owner.lock.clone_ref(py),
            hooks: owner.hooks.as_ref().map(|h| h.clone_ref(py)),
            messages: owner.messages.clone_ref(py),
            parameters: if legacy { plan(function)? } else { Vec::new() },
            options: None,
            command: None,
            subcommand: None,
            matcher: None,
            expression: None,
        })
    }

    fn match_command<'py>(
        &self,
        matcher: &Bound<'py, PyAny>,
        expression: &str,
        event: &Bound<'py, PyAny>,
        text: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = event.py();
        let metadata = event
            .getattr_opt("_pagermaid_match")?
            .map(|value| value.extract::<(String, String)>())
            .transpose()?;
        // The parent snapshots the prefix with the packet. Direct SDK calls
        // have no metadata, so use the longest currently configured prefix.
        let prefix = match &metadata {
            Some((prefix, _)) => prefix.clone(),
            None if text.starts_with('/') => "/".into(),
            None => {
                let prefix = self
                    .services
                    .bind(py)
                    .call_method1("_command_prefix", (text,))?;
                let Some(prefix) = prefix.extract::<Option<String>>()? else {
                    return Ok(py.None().into_bound(py));
                };
                prefix
            }
        };
        let re = py.import("re")?;
        let escaped: String = re.call_method1("escape", (&prefix,))?.extract()?;
        let check = |command: &str| {
            re.call_method1(
                "match",
                (
                    command_pattern(&escaped, command),
                    text,
                    re.getattr("IGNORECASE")?,
                ),
            )
        };
        let matched = if prefix == "/" {
            matcher.call_method1("match", (text,))?
        } else {
            check(expression)?
        };
        let Some((_, spelling)) = metadata else {
            return Ok(matched);
        };
        // A live alias may extend the imported expression ("ping" to "ping all").
        // Keep its plugin captures only when it consumed the parent's full spelling.
        if let Some(tail) = text
            .strip_prefix(&prefix)
            .and_then(|body| body.strip_prefix(&spelling))
        {
            if !matched.is_none()
                && command_arguments(&matched)?.eq(tail.strip_prefix(' ').unwrap_or(tail))?
            {
                return Ok(matched);
            }
        }
        check(
            &re.call_method1("escape", (spelling,))?
                .extract::<String>()?,
        )
    }

    fn allows(
        &self,
        event: &Bound<'_, PyAny>,
        options: &Bound<'_, PyDict>,
        text: &str,
    ) -> PyResult<bool> {
        let outgoing = if self.telethon {
            truth(event, "out")?
        } else {
            truth(event, "outgoing")?
                || event
                    .getattr("from_user")
                    .ok()
                    .map(|u| truth(&u, "is_self"))
                    .transpose()?
                    .unwrap_or(false)
        };
        let incoming = flag(options, "incoming", false)?;
        let outgoing_filter = flag(options, "outgoing", true)?;
        let sudo = self.command.is_some() && !outgoing && text.starts_with('/');
        if !sudo && incoming != outgoing_filter && outgoing != outgoing_filter {
            return Ok(false);
        }
        let via_bot = if self.telethon {
            "via_bot_id"
        } else {
            "via_bot"
        };
        if !flag(options, "support_inline", false)? && truth(event, via_bot)? {
            return Ok(false);
        }
        if flag(
            options,
            "ignore_forwarded",
            !self.telethon || outgoing_filter,
        )? && truth(
            event,
            if self.telethon {
                "forward"
            } else {
                "forward_origin"
            },
        )? {
            return Ok(false);
        }
        if !self.telethon && flag(options, "ignore_reacted", true)? && truth(event, "reactions")? {
            return Ok(false);
        }
        let groups = flag(options, "groups_only", false)?;
        let private = flag(options, "privates_only", false)?;
        if groups || private {
            let private_event;
            let group_event;
            if self.telethon {
                group_event = truth(event, "is_group")?;
                private_event = truth(event, "is_private")?;
            } else {
                let typ: String = event
                    .getattr("chat")?
                    .getattr("type")?
                    .getattr("value")?
                    .extract()?;
                group_event = matches!(typ.as_str(), "group" | "supergroup");
                private_event = matches!(typ.as_str(), "private" | "bot");
            }
            if (groups && !group_event) || (private && !private_event) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[pymethods]
impl Route {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.callback)?;
        visit.call(&self.client)?;
        visit.call(&self.checker)?;
        visit.call(&self.pyro_updates)?;
        visit.call(&self.services)?;
        visit.call(&self.active)?;
        visit.call(&self.claims)?;
        visit.call(&self.lock)?;
        visit.call(&self.hooks)?;
        visit.call(&self.messages)?;
        visit.call(&self.options)?;
        visit.call(&self.matcher)?;
        for parameter in &self.parameters {
            visit.call(&parameter.default_value)?;
        }
        Ok(())
    }

    fn view<'py>(slf: Bound<'py, Self>, event: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let route = slf.borrow();
        let helpers = route.messages.borrow(py).helpers.bind(py).clone();
        if route.owner_retired.load(Ordering::Relaxed) {
            return helpers.call_method1("resolve", (py.None(),));
        }
        let update = if route.raw_pyro || route.pyro_updates.is_some() {
            let packet = event.downcast::<PyTuple>()?;
            if packet.len() != 3 {
                return Err(PyTypeError::new_err(
                    "expected (update, users, chats) for a raw Pyrogram route",
                ));
            }
            let update = packet.get_item(0)?;
            if let Some(types) = &route.pyro_updates {
                if !update.is_instance(types.bind(py))? {
                    return helpers.call_method1("resolve", (py.None(),));
                }
                let parsers = route
                    .client
                    .bind(py)
                    .getattr("dispatcher")?
                    .getattr("update_parsers")?;
                let parsed = parsers.get_item(update.get_type())?.call(packet, None)?;
                return helpers.call_method1("then", (parsed, slf.getattr("parsed")?));
            }
            update
        } else if route.build_event {
            let events = py
                .import("telethon.client.updates")?
                .getattr("EventBuilderDict")?
                .call1((route.client.bind(py), event, py.None()))?;
            events.get_item(route.checker.as_ref().unwrap().bind(py))?
        } else {
            event.clone()
        };
        crate::message::MessageApi::prepare(route.messages.bind(py), &update)?;
        helpers.call_method1("resolve", (update,))
    }

    fn parsed<'py>(&self, pair: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = pair.py();
        if !self
            .checker
            .as_ref()
            .unwrap()
            .bind(py)
            .is_instance(&pair.get_item(1)?)?
        {
            return Ok(py.None().into_bound(py));
        }
        let value = pair.get_item(0)?;
        crate::message::MessageApi::prepare(self.messages.bind(py), &value)?;
        Ok(value)
    }

    fn filter_resolved<'py>(
        &self,
        event: &Bound<'py, PyAny>,
        _resolution: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.checker
            .as_ref()
            .unwrap()
            .bind(event.py())
            .call_method1("filter", (event,))
    }

    fn check<'py>(
        slf: Bound<'py, Self>,
        update: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let route = slf.borrow();
        let helpers = route.messages.borrow(py).helpers.bind(py).clone();
        let Some(checker) = &route.checker else {
            return helpers.call_method1("resolve", (true,));
        };
        let checker = checker.bind(py);
        let client = route.client.bind(py);
        if route.telethon && !checker.getattr("resolved")?.is_truthy()? {
            let ready = checker.call_method1("resolve", (client,))?;
            let apply = partial(slf.getattr("filter_resolved")?, update)?;
            return helpers.call_method1("then", (ready, apply));
        }
        let accepted = if route.telethon {
            checker.call_method1("filter", (update,))?
        } else if let Some(check) = checker.getattr_opt("_pagermaid_route_check")? {
            check.call1((client, update))?
        } else {
            checker.call_method1("check", (client, update))?
        };
        helpers.call_method1("resolve", (accepted,))
    }

    fn call<'py>(
        &self,
        update: &Bound<'py, PyAny>,
        packet: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = update.py();
        if self.owner_retired.load(Ordering::Relaxed) {
            return self
                .messages
                .borrow(py)
                .helpers
                .bind(py)
                .call_method1("resolve", (py.None(),));
        }
        let result = if !self.legacy && !self.telethon {
            let mut args = vec![self.client.bind(py).clone(), update.clone()];
            if self.raw_pyro {
                args.extend([packet.get_item(1)?, packet.get_item(2)?]);
            }
            return crate::sdk_methods::sdk_call(
                self.messages.borrow(py).helpers.bind(py),
                self.callback.bind(py),
                &PyTuple::new(py, args)?,
                self.run_in_executor,
            );
        } else {
            self.invoke(update)?
        };
        self.messages
            .borrow(py)
            .helpers
            .bind(py)
            .call_method1("resolve", (result,))
    }

    fn claim(&self, py: Python<'_>, event: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if !self.legacy {
            return Ok(py.None());
        }
        let chat = if self.telethon {
            event.getattr("chat_id")?
        } else {
            event.getattr("chat")?.getattr("id")?
        };
        let key = (chat, event.getattr("id")?);
        if self.active.bind(py).contains(&key)? {
            return Ok(false.into_pyobject(py)?.to_owned().into_any().unbind());
        }
        let token = py.import("builtins")?.getattr("object")?.call0()?;
        self.active.bind(py).set_item(&key, true)?;
        self.claims.bind(py).set_item(&key, &token)?;
        Ok((key, token).into_pyobject(py)?.into_any().unbind())
    }

    fn release(&self, py: Python<'_>, claim: &Bound<'_, PyTuple>) -> PyResult<()> {
        let key = claim.get_item(0)?;
        let token = claim.get_item(1)?;
        if self
            .claims
            .bind(py)
            .get_item(&key)?
            .is_some_and(|v| v.is(&token))
        {
            self.claims.bind(py).del_item(&key)?;
            if self.active.bind(py).contains(&key)? {
                self.active.bind(py).del_item(&key)?;
            }
        }
        Ok(())
    }

    fn hook<'py>(
        &self,
        event: &Bound<'py, PyAny>,
        phase: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(command) = &self.command else {
            return Ok(None);
        };
        let Some(hooks) = &self.hooks else {
            return Ok(None);
        };
        let top = self
            .subcommand
            .as_ref()
            .and_then(|c| command.strip_suffix(c))
            .map(str::trim_end)
            .unwrap_or(command);
        Ok(Some(hooks.bind(event.py()).call_method1(
            phase,
            (event, top, self.subcommand.as_deref()),
        )?))
    }

    #[pyo3(signature=(event, skip_parent_arguments=false))]
    fn prepare(&self, event: &Bound<'_, PyAny>, skip_parent_arguments: bool) -> PyResult<bool> {
        let Some(options) = &self.options else {
            return Ok(true);
        };
        let py = event.py();
        let text = if self.telethon {
            event.getattr("raw_text")?
        } else {
            let text = event.getattr("text")?;
            if text.is_truthy()? {
                text
            } else {
                event.getattr("caption")?
            }
        };
        let string: String = text.extract::<Option<String>>()?.unwrap_or_default();
        if !self.allows(event, options.bind(py), &string)? {
            return Ok(false);
        }
        if self.command.is_some() {
            event.setattr("_pagermaid_sudo", string.starts_with('/'))?;
        }
        let mut arguments = None;
        if let Some(matcher) = &self.matcher {
            let m = matcher.bind(py);
            let found;
            if !self.telethon && self.command.is_none() {
                let matches = py
                    .import("builtins")?
                    .getattr("list")?
                    .call1((m.call_method1("finditer", (&string,))?,))?;
                if matches.len()? == 0 {
                    return Ok(false);
                }
                found = matches.get_item(0)?;
                event.setattr("matches", matches)?;
            } else {
                found = if let Some(expression) = &self.expression {
                    self.match_command(m, expression, event, &string)?
                } else if m.hasattr("match")? {
                    m.call_method1("match", (&string,))?
                } else {
                    m.call1((&string,))?
                };
                if !found.is_truthy()? {
                    return Ok(false);
                }
                if self.telethon {
                    event.setattr("pattern_match", &found)?;
                } else {
                    event.setattr("matches", PyList::new(py, [&found])?)?;
                }
            }
            arguments = if self.command.is_some() {
                command_arguments(&found)?.extract()?
            } else {
                found
                    .call_method1("group", (2,))
                    .ok()
                    .and_then(|v| v.extract::<String>().ok())
            };
        }
        if let Some(raw) = arguments {
            if skip_parent_arguments && !raw.is_empty() {
                return Ok(false);
            }
            let mut parameters: Vec<&str> = Vec::new();
            if let Some(child) = &self.subcommand {
                parameters.push(child);
            }
            if !raw.is_empty() {
                parameters.extend(raw.split(' '));
            }
            event.setattr("parameter", parameters)?;
            let args = self
                .subcommand
                .as_ref()
                .map(|c| format!("{c} {raw}").trim().to_owned())
                .unwrap_or(raw);
            event.setattr("arguments", args)?;
        } else {
            event.setattr("arguments", py.None())?;
            event.setattr("parameter", py.None())?;
        }
        Ok(true)
    }

    fn invoke<'py>(&self, event: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = event.py();
        let cb = self.callback.bind(py);
        if !self.legacy {
            return if self.telethon {
                cb.call1((event,))
            } else {
                cb.call1((self.client.bind(py), event))
            };
        }
        let args = PyList::empty(py);
        let kwargs = PyDict::new(py);
        for p in &self.parameters {
            let value = match p.source {
                Argument::Default if p.positional_only => p.default_value.bind(py).clone(),
                Argument::Default => continue,
                Argument::Event => event.clone(),
                Argument::Client => self.client.bind(py).clone(),
                Argument::Service(name) => self.services.bind(py).call_method1("get", (name,))?,
            };
            if p.positional_only {
                args.append(value)?;
            } else {
                kwargs.set_item(&p.name, value)?;
            }
        }
        cb.call(args.to_tuple(), Some(&kwargs))
    }
}
