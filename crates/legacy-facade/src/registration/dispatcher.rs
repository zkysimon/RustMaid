//! Plugin imports inspect their registered handlers on an SDK dispatcher copy.
//! Its groups never enter the SDK worker that owns the account's update queue.
use super::{command::calling_owner, Facade, Owner, Route};
use crate::sdk_methods::{dispatcher_add_handler, insert_handler, sorted_groups};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};

const DISPATCHER: &str = "_pyro_registration_dispatcher";
const RUNTIME: &str = "_pagermaid_dispatcher_runtime";

#[derive(Default)]
pub(crate) struct DispatcherState {
    // A clear affects only admissions preceding it. Failed imports may have
    // interleaved successful imports/clears, so an entire groups snapshot cannot be rolled back.
    pending: Mutex<HashMap<String, u64>>,
    hide_native: AtomicBool,
    pub(super) reported: AtomicU64,
}

impl DispatcherState {
    pub(crate) fn pending_cutoff(&self) -> Option<u64> {
        self.pending.lock().unwrap().values().max().copied()
    }
}

pub(super) fn before_clear(row: &Bound<'_, PyAny>, cutoff: Option<u64>) -> PyResult<bool> {
    let Some(cutoff) = cutoff else {
        return Ok(false);
    };
    Ok(row.get_item("dialect")?.eq("pyro")? && admission(row)? < cutoff)
}

fn admission(row: &Bound<'_, PyAny>) -> PyResult<u64> {
    row.get_item("handler")?
        .extract::<String>()?
        .parse()
        .map_err(|_| PyValueError::new_err("invalid legacy handler ID"))
}

// A saved bound method may be scheduled by asyncio without a plugin frame
// on the stack. Keep the importing owner with that method across the hand-off.
pub(crate) fn import_clear<'py>(
    owner: &Bound<'py, Owner>,
    view: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = owner.py();
    let plugin = owner.borrow();
    let importer = plugin.facade.borrow(py).state.executing();
    let functools = py.import("functools")?;
    let guarded = functools.call_method1(
        "partial",
        (
            wrap_pyfunction!(clear_from_import, py)?,
            view.getattr(RUNTIME)?,
            &plugin.id,
            importer,
        ),
    )?;
    let method = plugin
        .messages
        .borrow(py)
        .helpers
        .bind(py)
        .call_method1("method_adapter", (guarded,))?;
    let original = view.get_type().getattr("remove_all_handlers")?;
    functools.call_method1("update_wrapper", (&method, original))?;
    method.call_method1("__get__", (view,))
}

#[pyfunction(signature=(reference, plugin, importer, view))]
fn clear_from_import(
    reference: &Bound<'_, PyAny>,
    plugin: &str,
    importer: Option<&str>,
    view: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let target = reference.call0()?;
    if target.is_none()
        || !view
            .getattr_opt(RUNTIME)?
            .is_some_and(|current| current.is(reference))
    {
        return Ok(());
    }
    let Ok(facade) = target.downcast::<Facade>()?.try_borrow() else {
        return Ok(());
    };
    facade.state.check(plugin)?;
    if let Some(id) = importer {
        facade.state.check(id)?;
    }
    clear(view, importer)
}

#[pyfunction(text_signature = "(self)")]
pub(crate) fn remove_all_handlers(instance: &Bound<'_, PyAny>) -> PyResult<()> {
    clear(instance, None)
}

fn clear(instance: &Bound<'_, PyAny>, importer: Option<&str>) -> PyResult<()> {
    let py = instance.py();
    // Bound managed methods retain their generation's view even across reload.
    // Unbound Dispatcher.remove_all_handlers(native) must use the same binding.
    let view = if instance.hasattr(RUNTIME)? {
        Some(instance.clone())
    } else {
        let own = instance.getattr("__dict__")?.downcast_into::<PyDict>()?;
        match own.get_item("remove_all_handlers")? {
            Some(method) => method
                .getattr_opt("__self__")?
                .filter(|receiver| !receiver.is(instance)),
            None => None,
        }
    };
    if let Some(view) = view {
        if let Some(reference) = view.getattr_opt(RUNTIME)? {
            let target = reference.call0()?;
            if target.is_none() {
                return Ok(());
            }
            let facade = target.downcast::<Facade>()?;
            let Ok(runtime) = facade.try_borrow() else {
                return Ok(());
            };
            let pair = runtime.shared.bind(py).get_item(DISPATCHER)?;
            let native = pair.map(|pair| pair.get_item(0)).transpose()?;
            if instance.is(&view) || native.is_some_and(|native| native.is(instance)) {
                if let Some(owner) = calling_owner(py)? {
                    let owner = owner.borrow(py);
                    if !owner.facade.bind(py).is(facade) {
                        return Ok(());
                    }
                    runtime.state.check(&owner.id)?;
                }
                return runtime.clear_dispatcher(&view, importer);
            }
        }
    }
    // Another worker may still hold the class lease after this plugin's
    // account binding has gone away. A late callback cannot clear live SDK groups.
    if let Some(owner) = calling_owner(py)? {
        let owner = owner.borrow(py);
        if owner
            .client
            .bind(py)
            .getattr_opt("dispatcher")?
            .is_some_and(|native| native.is(instance))
        {
            let Ok(runtime) = owner.facade.try_borrow(py) else {
                return Ok(());
            };
            if let Some(pair) = runtime.shared.bind(py).get_item(DISPATCHER)? {
                runtime.state.check(&owner.id)?;
                return runtime.clear_dispatcher(&pair.get_item(1)?, importer);
            }
            return Ok(());
        }
    }
    let lock = instance.getattr("_groups_lock")?;
    lock.call_method0("acquire")?;
    let cleared = instance.setattr("groups", PyDict::new(py));
    lock.call_method0("release")?;
    cleared
}

#[pyfunction]
fn inactive_registration(
    _handler: &Bound<'_, PyAny>,
    _group: &Bound<'_, PyAny>,
    _first: &Bound<'_, PyAny>,
) -> PyResult<()> {
    Err(PyRuntimeError::new_err(
        "managed dispatcher registration requires an active plugin import",
    ))
}

impl Facade {
    pub(crate) fn registration_dispatcher<'py>(
        slf: &Bound<'py, Self>,
        native: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = native.py();
        let runtime = slf.borrow();
        let shared = runtime.shared.bind(py);
        if let Some(pair) = shared.get_item(DISPATCHER)? {
            return pair.get_item(1);
        }
        let view = py.import("copy")?.call_method1("copy", (native,))?;
        view.setattr("groups", native.call_method0("_copy_groups")?)?;
        view.setattr(
            "_pagermaid_add_handler",
            wrap_pyfunction!(inactive_registration, py)?,
        )?;
        let add = runtime
            .glue
            .bind(py)
            .getattr("add_handler")?
            .call_method1("__get__", (&view,))?;
        view.setattr("add_handler", add)?;
        // Even if a plugin retains the registration view, SDK workers and queues
        // still use the live dispatcher's groups. Only the Rust router runs these handlers.
        for name in [
            "_rebuild_loop_bound_state",
            "start",
            "stop",
            "enqueue",
            "handler_worker",
            "handle_update_handler_exception",
        ] {
            view.setattr(name, native.getattr(name)?)?;
        }
        view.setattr(RUNTIME, py.import("weakref")?.call_method1("ref", (slf,))?)?;
        let clear = native
            .get_type()
            .getattr("remove_all_handlers")?
            .call_method1("__get__", (&view,))?;
        view.setattr("remove_all_handlers", &clear)?;
        crate::sdk_methods::bind_dispatcher_clear(shared, native, &clear)?;
        shared.set_item(DISPATCHER, (native, &view))?;
        Ok(view)
    }

    fn clear_dispatcher(
        &self,
        view: &Bound<'_, PyAny>,
        captured_importer: Option<&str>,
    ) -> PyResult<()> {
        let py = view.py();
        let Some(pair) = self.shared.bind(py).get_item(DISPATCHER)? else {
            return Ok(());
        };
        if !pair.get_item(1)?.is(view) {
            return Ok(());
        }
        let cutoff = self.next_handler.load(Ordering::Relaxed);
        let importer = self.state.executing().or_else(|| {
            captured_importer
                .filter(|id| self.state.importing(id))
                .map(str::to_owned)
        });
        if let Some(importer) = importer {
            self.dispatcher
                .pending
                .lock()
                .unwrap()
                .insert(importer, cutoff);
        } else {
            self.commit_dispatcher_clear(py, cutoff)?;
        }
        view.setattr("groups", PyDict::new(py))
    }

    fn commit_dispatcher_clear(&self, py: Python<'_>, cutoff: u64) -> PyResult<()> {
        let rows = self.entries.bind(py);
        let callbacks = self.callbacks.bind(py);
        let reported = self.dispatcher.reported.load(Ordering::Relaxed);
        for i in (0..rows.len()).rev() {
            let row = rows.get_item(i)?;
            if !before_clear(&row, Some(cutoff))? {
                continue;
            }
            let key = (row.get_item("plugin")?, row.get_item("handler")?);
            if admission(&row)? < reported {
                callbacks.set_item(key, py.None())?;
            } else {
                callbacks.del_item(key)?;
                rows.del_item(i)?;
            }
        }
        self.dispatcher.hide_native.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn finish_dispatcher_clears(&self, py: Python<'_>) -> PyResult<()> {
        let pending = std::mem::take(&mut *self.dispatcher.pending.lock().unwrap());
        if pending.is_empty() {
            return Ok(());
        }
        let cutoff = pending
            .into_iter()
            .filter(|(owner, _)| !self.state.failed(owner))
            .map(|(_, n)| n)
            .max();
        if let Some(cutoff) = cutoff {
            self.commit_dispatcher_clear(py, cutoff)?;
        }
        self.rebuild_dispatcher_groups(py)
    }

    pub(crate) fn detach_dispatcher(&self, py: Python<'_>) -> PyResult<()> {
        let shared = self.shared.bind(py);
        if let Some(pair) = shared.get_item(DISPATCHER)? {
            pair.get_item(1)?
                .setattr("groups", pair.get_item(0)?.call_method0("_copy_groups")?)?;
            shared.del_item(DISPATCHER)?;
        }
        self.dispatcher.pending.lock().unwrap().clear();
        self.dispatcher.hide_native.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn record_dispatcher_handler(
        &self,
        py: Python<'_>,
        handler: &Bound<'_, PyAny>,
        group: i32,
        first: bool,
    ) -> PyResult<()> {
        if let Some(pair) = self.shared.bind(py).get_item(DISPATCHER)? {
            dispatcher_add_handler(
                &pair.get_item(1)?,
                handler,
                group.into_pyobject(py)?.as_any(),
                first,
            )?;
        }
        Ok(())
    }

    pub(super) fn rebuild_dispatcher_groups(&self, py: Python<'_>) -> PyResult<()> {
        let Some(pair) = self.shared.bind(py).get_item(DISPATCHER)? else {
            return Ok(());
        };
        let cutoff = self.dispatcher.pending_cutoff();
        let groups = if cutoff.is_some() || self.dispatcher.hide_native.load(Ordering::Relaxed) {
            PyDict::new(py).into_any()
        } else {
            pair.get_item(0)?.call_method0("_copy_groups")?
        };
        for row in self.entries.bind(py) {
            if !row.get_item("dialect")?.eq("pyro")? || before_clear(&row, cutoff)? {
                continue;
            }
            let key = (row.get_item("plugin")?, row.get_item("handler")?);
            let route = self.callbacks.bind(py).get_item(key)?.unwrap();
            if route.is_none() {
                continue;
            }
            let route = route.downcast::<Route>()?;
            let route = route.borrow();
            if let Some(handler) = &route.checker {
                insert_handler(
                    &groups,
                    handler.bind(py),
                    &row.get_item("priority")?,
                    route.first,
                )?;
            }
        }
        pair.get_item(1)?.setattr("groups", sorted_groups(&groups)?)
    }
}
