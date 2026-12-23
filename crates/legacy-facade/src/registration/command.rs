//! Public CommandHandler descriptors and the link from a plugin-owned listener
//! to its registered SDK callback. A directly constructed handler needs no route.
use super::{Dialect, Owner, Route};
use pyo3::{
    exceptions::{PyRuntimeError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyFunction, PyModule, PyTuple, PyType},
};
use std::collections::HashSet;

const MODULE: &str = "pagermaid.enums.command";

#[pyclass]
pub(crate) struct CommandHandler {
    owner: Option<Py<Owner>>,
    // The public parent name is the spelling at decoration. The native router
    // retains the logical name so a later alias change also affects its children.
    renamed_parent: Option<(String, String)>,
}

fn globals_owner(globals: &Bound<'_, PyDict>) -> PyResult<Option<Py<Owner>>> {
    Ok(globals
        .get_item("__pagermaid_owner__")?
        .and_then(|v| v.downcast_into::<Owner>().ok())
        .map(Bound::unbind))
}

pub(crate) fn calling_owner(py: Python<'_>) -> PyResult<Option<Py<Owner>>> {
    let mut frame = match py.import("sys")?.call_method0("_getframe") {
        Ok(frame) => frame,
        Err(err) if err.is_instance_of::<PyValueError>(py) => return Ok(None),
        Err(err) => return Err(err),
    };
    while !frame.is_none() {
        if let Some(owner) = globals_owner(frame.getattr("f_globals")?.downcast::<PyDict>()?)? {
            return Ok(Some(owner));
        }
        frame = frame.getattr("f_back")?;
    }
    Ok(None)
}

#[pymethods]
impl CommandHandler {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.owner)?;
        Ok(())
    }
}

// Keep the native ownership record in a Python slot. On the supported PyO3
// version, deallocating instances of a Python subclass of a native pyclass
// retains the heap subtype, and hence its generation's SDK/module graph.
// Ordinary Python subclasses own their lifetime; the slot remains Rust-only.
struct HandlerLayout {
    base: Py<PyType>,
    state: Py<PyAny>,
}

fn layout(py: Python<'_>) -> PyResult<&HandlerLayout> {
    static LAYOUT: pyo3::sync::GILOnceCell<HandlerLayout> = pyo3::sync::GILOnceCell::new();
    LAYOUT.get_or_try_init(py, || {
        let attrs = PyDict::new(py);
        attrs.set_item("__module__", MODULE)?;
        attrs.set_item("__slots__", ("_state",))?;
        attrs.set_item(
            "__new__",
            py.import("builtins")?
                .call_method1("staticmethod", (wrap_pyfunction!(new_handler, py)?,))?,
        )?;
        let base = py
            .get_type::<PyType>()
            .call1(("_CommandHandler", PyTuple::empty(py), attrs))?
            .downcast_into::<PyType>()?;
        let state = base.getattr("_state")?;
        base.delattr("_state")?;
        Ok(HandlerLayout {
            base: base.unbind(),
            state: state.unbind(),
        })
    })
}

#[pyfunction(signature=(cls, /, *args, **kwargs))]
fn new_handler<'py>(
    cls: &Bound<'py, PyType>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    // The constructor belongs to the calling plugin even when the callback
    // was imported from a peer. Host-side callers can use callback globals.
    let mut owner = calling_owner(args.py())?;
    if owner.is_none() {
        let func = if args.is_empty() {
            kwargs.map(|kw| kw.get_item("func")).transpose()?.flatten()
        } else {
            Some(args.get_item(0)?)
        };
        if let Some(f) = func.and_then(|v| v.downcast_into::<PyFunction>().ok()) {
            owner = globals_owner(f.getattr("__globals__")?.downcast::<PyDict>()?)?;
        }
    }
    let py = cls.py();
    let instance = py
        .import("builtins")?
        .getattr("object")?
        .call_method1("__new__", (cls,))?;
    let state = Bound::new(
        py,
        CommandHandler {
            owner,
            renamed_parent: None,
        },
    )?;
    layout(py)?
        .state
        .call_method1(py, "__set__", (&instance, state))?;
    Ok(instance)
}

impl CommandHandler {
    pub(crate) fn state<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, Self>>> {
        let py = instance.py();
        let layout = layout(py)?;
        if !instance.get_type().is_subclass(layout.base.bind(py))? {
            return Ok(None);
        }
        Ok(Some(
            layout
                .state
                .bind(py)
                .call_method1("__get__", (instance,))?
                .downcast_into::<Self>()?,
        ))
    }

    pub(super) fn remember_parent(&mut self, logical: &str, effective: &str) {
        if logical != effective {
            self.renamed_parent = Some((effective.into(), logical.into()));
        }
    }

    pub(crate) fn owner_key(&self) -> usize {
        self.owner
            .as_ref()
            .map_or(0, |owner| owner.as_ptr() as usize)
    }

    pub(crate) fn owned<'py>(
        owner: &Bound<'py, Owner>,
        func: &Bound<'py, PyAny>,
        command: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let ty = owner
            .borrow()
            .commands
            .bind(owner.py())
            .getattr("CommandHandler")?;
        let handler = ty.call1((func, command))?;
        Self::state(&handler)?
            .ok_or_else(|| PyTypeError::new_err("invalid command handler"))?
            .borrow_mut()
            .owner = Some(owner.clone().unbind());
        Ok(handler)
    }

    pub(crate) fn builtin<'py>(
        owner: &Bound<'py, Owner>,
        func: &Bound<'py, PyAny>,
        command: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handler = Self::owned(owner, func, command)?;
        // Modify publishes undecorated command views. Pyro publishes the
        // initialized SDK entrypoint, including its per-callback attributes.
        if owner.borrow().dialect == Dialect::Pyro {
            let raw = owner
                .py()
                .import("functools")?
                .call_method1("partial", (handler.getattr("handler")?,))?;
            handler.call_method1("set_handler", (raw,))?;
        }
        Ok(handler)
    }

    pub(super) fn route_callback<'py>(func: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let mut callback = func.clone();
        let mut seen = HashSet::new();
        while callback
            .get_type()
            .is_subclass(layout(func.py())?.base.bind(func.py()))?
        {
            if !seen.insert(callback.as_ptr() as usize) {
                return Err(PyValueError::new_err("cyclic CommandHandler callback"));
            }
            callback = callback.call_method0("func")?;
        }
        Ok(callback)
    }

    pub(crate) fn install<'py>(
        py: Python<'py>,
        modules: &Bound<'py, PyDict>,
        shared: &Bound<'py, PyDict>,
        dialect: Dialect,
        helpers: &Bound<'py, PyAny>,
    ) -> PyResult<()> {
        let module = modules
            .get_item(MODULE)?
            .unwrap()
            .downcast_into::<PyModule>()?;
        module.setattr("_command_helpers", helpers)?;
        module.setattr("_modify_command", dialect == Dialect::Modify)?;
        module.setattr(
            "inject",
            modules
                .get_item("pagermaid.inject")?
                .unwrap()
                .getattr("inject")?,
        )?;
        module.setattr(
            "_listener",
            py.import("weakref")?
                .call_method1("ref", (modules.get_item("pagermaid.listener")?.unwrap(),))?,
        )?;
        let key = format!("_{}_command_handler", dialect.name());
        if let Some(cached) = shared.get_item(&key)? {
            return module.setattr("CommandHandler", cached);
        }
        let attrs = PyDict::new(py);
        attrs.set_item("__module__", MODULE)?;
        if dialect == Dialect::Modify {
            attrs.set_item("ignore_sub_commands_key", "_ignore_sub_commands")?;
        }
        for (name, native) in [
            ("__init__", wrap_pyfunction!(initialize, &module)?),
            ("__call__", wrap_pyfunction!(call, &module)?),
            ("func", wrap_pyfunction!(func, &module)?),
            ("get_handler", wrap_pyfunction!(get_handler, &module)?),
            ("set_handler", wrap_pyfunction!(set_handler, &module)?),
            ("sub_command", wrap_pyfunction!(sub_command, &module)?),
            (
                "_invoke",
                match dialect {
                    Dialect::Pyro => wrap_pyfunction!(pyro_invoke, &module)?,
                    Dialect::Modify => wrap_pyfunction!(modify_invoke, &module)?,
                },
            ),
        ] {
            let method = helpers.call_method1("method_adapter", (native,))?;
            method.setattr("__name__", name)?;
            method.setattr("__qualname__", format!("CommandHandler.{name}"))?;
            method.setattr("__module__", MODULE)?;
            annotate(&module, name, &method)?;
            attrs.set_item(name, method)?;
        }
        let handler = helpers.getattr(match dialect {
            Dialect::Pyro => "pyro_command_handler",
            Dialect::Modify => "modify_command_handler",
        })?;
        handler.setattr("__module__", MODULE)?;
        handler.setattr("__qualname__", "CommandHandler.handler")?;
        handler.setattr("__name__", "handler")?;
        attrs.set_item("handler", handler)?;
        let ty = py.get_type::<PyType>().call1((
            "CommandHandler",
            (layout(py)?.base.bind(py),),
            attrs,
        ))?;
        shared.set_item(key, &ty)?;
        module.setattr("CommandHandler", ty)
    }
}

/// PyO3 text signatures describe the native binder and cannot carry Python
/// annotations. Add the actual exported NewTypes to that signature.
fn annotate(module: &Bound<'_, PyModule>, name: &str, method: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = module.py();
    let annotations = method
        .getattr("__annotations__")?
        .downcast_into::<PyDict>()?;
    match name {
        "__init__" => {
            annotations.set_item("func", module.getattr("CommandHandlerFunc")?)?;
            annotations.set_item(
                "command",
                py.import("typing")?
                    .getattr("Optional")?
                    .get_item(py.get_type::<pyo3::types::PyString>())?,
            )?;
            annotations.set_item("return", py.None())?;
        }
        "func" => annotations.set_item("return", module.getattr("CommandHandlerFunc")?)?,
        "sub_command" => {
            annotations.set_item("return", module.getattr("CommandHandlerDecorator")?)?
        }
        _ => {}
    }
    finish_signature(method)
}

pub(crate) fn finish_signature(method: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = method.py();
    let annotations = method
        .getattr("__annotations__")?
        .downcast_into::<PyDict>()?;
    let signature = py.import("inspect")?.call_method1("signature", (method,))?;
    if annotations.is_empty() {
        return method.setattr("__signature__", signature);
    }
    let mut parameters = Vec::new();
    for p in signature
        .getattr("parameters")?
        .call_method0("values")?
        .try_iter()?
    {
        let p = p?;
        parameters.push(
            if let Some(annotation) = annotations.get_item(p.getattr("name")?)? {
                let replace = PyDict::new(py);
                replace.set_item("annotation", annotation)?;
                p.call_method("replace", (), Some(&replace))?
            } else {
                p
            },
        );
    }
    let replace = PyDict::new(py);
    replace.set_item("parameters", parameters)?;
    if let Some(annotation) = annotations.get_item("return")? {
        replace.set_item("return_annotation", annotation)?;
    }
    method.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&replace))?,
    )
}

// The Python method adapter binds an ordinary positional-or-keyword self,
// including C.method(self=obj). The native function enforces the remaining
// parameters. Attribute access deliberately goes through the public instance.
#[pyfunction(name = "__init__", text_signature = "(self, func, command)")]
fn initialize(
    instance: &Bound<'_, PyAny>,
    func: &Bound<'_, PyAny>,
    command: &Bound<'_, PyAny>,
) -> PyResult<()> {
    instance.setattr("_pgp_func__", func)?;
    instance.setattr("_pgp_command__", command)?;
    instance.setattr("_pgp_raw_handler", instance.py().None())
}

// A direct SDK/compatibility handler escape is not represented by a parent
// dispatch lease. Retire only commands whose callables never escaped after
// registration; ordinary in-import self-access by the standard listener is safe.
fn guard_direct_access(instance: &Bound<'_, PyAny>, invoked: bool) -> PyResult<()> {
    if let Some(handler) = CommandHandler::state(instance)? {
        if let Some(owner) = &handler.borrow().owner {
            let owner = owner.borrow(instance.py());
            if owner.retired.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(PyRuntimeError::new_err("legacy owner detached"));
            }
            if owner.staging.is_some() {
                return Ok(());
            }
            let facade = owner.facade.borrow(instance.py());
            if facade.state.retired(&owner.id) {
                facade.state.check(&owner.id)?;
            }
            if invoked || facade.state.executing().as_deref() != Some(owner.id.as_str()) {
                facade.state.mark_escaped(&owner.id);
            }
        }
    }
    Ok(())
}

#[pyfunction(text_signature = "(self)")]
fn func<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    guard_direct_access(instance, false)?;
    instance.getattr("_pgp_func__")
}

#[pyfunction(name="__call__", signature=(instance, /, *args, **kwargs), text_signature="(self, *args, **kwargs)")]
fn call<'py>(
    instance: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    guard_direct_access(instance, true)?;
    instance.call_method0("func")?.call(args, kwargs)
}

#[pyfunction(text_signature = "(self, handler)")]
fn set_handler(instance: &Bound<'_, PyAny>, handler: &Bound<'_, PyAny>) -> PyResult<()> {
    instance.setattr("_pgp_raw_handler", handler)
}

#[pyfunction(text_signature = "(self)")]
fn get_handler<'py>(instance: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    guard_direct_access(instance, false)?;
    instance.getattr("_pgp_raw_handler")
}

fn scope<'py>(
    fallback: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let py = fallback.py();
    Ok(CommandHandler::state(instance)?
        .and_then(|handler| {
            handler
                .borrow()
                .owner
                .as_ref()
                .map(|o| o.borrow(py).commands.bind(py).clone())
        })
        .unwrap_or_else(|| fallback.clone()))
}

fn invoke<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    client: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    guard_direct_access(instance, true)?;
    let function = instance.call_method0("func")?;
    let module = scope(module, instance)?;
    let data = module.call_method1("inject", (message, &function))?;
    let helpers = module.getattr("_command_helpers")?;
    let result = if data.is_truthy()? {
        if let Ok(kwargs) = data.downcast::<PyDict>() {
            function.call((), Some(kwargs))?
        } else {
            // Python's ** accepts mappings, including a plugin-supplied proxy.
            if !data.hasattr("keys")? {
                return Err(PyTypeError::new_err(
                    "command injection must return a mapping",
                ));
            }
            let kwargs = PyDict::new(py);
            for key in data.call_method0("keys")?.try_iter()? {
                let key = key?;
                kwargs.set_item(&key, data.get_item(&key)?)?;
            }
            function.call((), Some(&kwargs))?
        }
    } else {
        match function
            .getattr("__code__")?
            .getattr("co_argcount")?
            .extract::<usize>()?
        {
            0 => function.call0()?,
            1 => function.call1((message,))?,
            2 => {
                let client = match client {
                    Some(value) => value.clone(),
                    None => message.getattr("client")?,
                };
                function.call1((client, message))?
            }
            _ => return helpers.call_method1("resolve", (py.None(),)),
        }
    };
    Ok(result)
}

#[pyfunction(
    pass_module,
    name = "_invoke",
    text_signature = "($module, self, message, client)"
)]
fn pyro_invoke<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    invoke(module, instance, message, Some(client))
}

#[pyfunction(
    pass_module,
    name = "_invoke",
    text_signature = "($module, self, message)"
)]
fn modify_invoke<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    invoke(module, instance, message, None)
}

#[pyfunction]
fn decorate<'py>(
    listener: &Bound<'py, PyAny>,
    instance: &Bound<'py, PyAny>,
    options: &Bound<'py, PyDict>,
    func: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let args = options.copy()?;
    if args.contains("__parent_command")? {
        return Err(PyTypeError::new_err(
            "listener() got multiple values for keyword argument '__parent_command'",
        ));
    }
    let mut parent = instance.getattr("_pgp_command__")?;
    if let Some(handler) = CommandHandler::state(instance)? {
        if let Some((effective, logical)) = &handler.borrow().renamed_parent {
            if parent.eq(effective)? {
                let target = listener
                    .py()
                    .import("inspect")?
                    .call_method1("unwrap", (listener,))?;
                if target
                    .getattr("__self__")
                    .is_ok_and(|v| v.is_instance_of::<Owner>())
                {
                    parent = logical.into_pyobject(parent.py())?.into_any();
                }
            }
        }
    }
    args.set_item("__parent_command", parent)?;
    listener.call((), Some(&args))?.call1((func,))
}

#[pyfunction(pass_module, signature=(instance, /, **kwargs), text_signature="($module, self, **kwargs)")]
fn sub_command<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if instance.getattr("_pgp_command__")?.is_none() {
        return Err(PyValueError::new_err(
            "Cannot add subcommand to a handler without a command",
        ));
    }
    let modify = module.getattr("_modify_command")?.is_truthy()?;
    let raw = if modify {
        instance.call_method0("get_handler")?
    } else {
        instance.getattr("_pgp_raw_handler")?
    };
    if raw.is_none() {
        return Err(PyValueError::new_err(
            "Cannot add subcommand to a handler without init",
        ));
    }
    let builtins = py.import("builtins")?;
    let marker = if modify {
        instance.getattr("ignore_sub_commands_key")?
    } else {
        builtins.call_method1("getattr", (instance, "ignore_sub_commands_key", py.None()))?
    };
    if modify || !marker.is_none() {
        builtins.call_method1("setattr", (&raw, marker, true))?;
    }
    let module = scope(module, instance)?;
    let listener = module.getattr("_listener")?.call0()?.getattr("listener")?;
    let factory = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(decorate, py)?,
            listener,
            instance,
            kwargs.cloned().unwrap_or_else(|| PyDict::new(py)),
        ),
    )?;
    let decorator = module
        .getattr("_command_helpers")?
        .call_method1("function_adapter", (factory,))?;
    decorator.setattr("__name__", "decorator")?;
    decorator.setattr(
        "__qualname__",
        "CommandHandler.sub_command.<locals>.decorator",
    )?;
    decorator.setattr("__module__", MODULE)?;
    Ok(decorator)
}

#[pyfunction]
fn propagated(result: &Bound<'_, PyAny>, telethon: bool) -> PyResult<()> {
    let py = result.py();
    let stopped = result.is(&true.into_pyobject(py)?.to_owned());
    let (package, signal) = if telethon {
        if !stopped {
            return Ok(());
        }
        ("telethon.events", "StopPropagation")
    } else if stopped {
        ("pyrogram", "StopPropagation")
    } else {
        ("pyrogram", "ContinuePropagation")
    };
    Err(PyErr::from_value(
        py.import(package)?.getattr(signal)?.call0()?,
    ))
}

/// Reuse the worker's checks, exclusion and hooks for a call through the
/// registered SDK callback. The SDK supplies its client and invokes the public
/// handler dynamically; the normal router keeps its precompiled argument plan.
#[pyclass]
struct RawInvocation {
    route: Py<Route>,
    command: Py<PyAny>,
    client: Option<Py<PyAny>>,
    attributes: Py<PyDict>,
}

#[pymethods]
impl RawInvocation {
    fn __getattr__<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        self.route.bind(py).getattr(name)
    }

    fn prepare(&self, event: &Bound<'_, PyAny>) -> PyResult<bool> {
        let py = event.py();
        let route = self.route.borrow(py);
        let skip_parent = route.telethon
            && self
                .attributes
                .bind(py)
                .get_item(
                    self.command
                        .bind(py)
                        .get_type()
                        .getattr("ignore_sub_commands_key")?,
                )?
                .map(|value| value.is_truthy())
                .transpose()?
                .unwrap_or(false);
        route.prepare(event, skip_parent)
    }

    fn call<'py>(
        &self,
        event: &Bound<'py, PyAny>,
        _packet: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = event.py();
        let callback = self.command.bind(py).getattr("handler")?;
        match &self.client {
            Some(client) => callback.call1((client.bind(py), event)),
            None => callback.call1((event,)),
        }
    }
}

#[pyfunction(signature=(glue, registration_ref, command, attributes, event, /, *client))]
fn dispatch_raw<'py>(
    glue: &Bound<'py, PyAny>,
    registration_ref: &Bound<'py, PyAny>,
    command: Py<PyAny>,
    attributes: Py<PyDict>,
    event: &Bound<'py, PyAny>,
    client: &Bound<'py, PyTuple>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = event.py();
    if CommandHandler::state(command.bind(py))?.is_none() {
        return Err(PyTypeError::new_err(
            "expected a registered command handler",
        ));
    }
    guard_direct_access(command.bind(py), true)?;
    let route = registration_ref
        .call0()?
        .downcast_into::<Route>()
        .map_err(|_| PyRuntimeError::new_err("legacy command registration detached"))?;
    let registration = route.borrow();
    let options = PyDict::new(py);
    options.set_item("telethon", registration.telethon)?;
    let finish = py
        .import("functools")?
        .getattr("partial")?
        .call((wrap_pyfunction!(propagated, py)?,), Some(&options))?;
    let invocation = Bound::new(
        py,
        RawInvocation {
            route: route.clone().unbind(),
            command,
            attributes,
            client: client.iter().next().map(Bound::unbind),
        },
    )?;
    let dispatched = glue.call_method1("dispatch", (invocation, event))?;
    let helpers = registration.messages.borrow(py).helpers.bind(py).clone();
    helpers.call_method1("then", (dispatched, finish))
}

pub(super) fn set_registered_handler(
    handler: &Bound<'_, PyAny>,
    route: &Bound<'_, Route>,
    owner: &Owner,
) -> PyResult<()> {
    let py = handler.py();
    let partial = py.import("functools")?.getattr("partial")?;
    let receiver = py.import("types")?.call_method0("SimpleNamespace")?;
    let attributes = PyDict::new(py);
    receiver.setattr(
        "_invoke",
        partial.call1((
            wrap_pyfunction!(dispatch_raw, py)?,
            owner.facade.borrow(py).glue.bind(py),
            py.import("weakref")?.call_method1("ref", (route,))?,
            handler,
            &attributes,
        ))?,
    )?;
    // Bind the same fixed-arity coroutine as the SDK entrypoint. partial gives
    // each registered callback its writable marker dictionary and keeps the
    // native call-time argument checks, even before anyone awaits it.
    let helpers = owner.messages.borrow(py).helpers.bind(py).clone();
    let pyro = owner.dialect == Dialect::Pyro;
    let entry = helpers.getattr(if pyro {
        "pyro_command_handler"
    } else {
        "modify_command_handler"
    })?;
    let method = py.import("types")?.call_method1(
        "FunctionType",
        (
            entry.getattr("__code__")?,
            entry.getattr("__globals__")?,
            "handler",
        ),
    )?;
    let annotations = entry
        .getattr("__annotations__")?
        .downcast_into::<PyDict>()?
        .copy()?;
    if pyro {
        // The SDK callback imported its actual Client and Message types. The
        // class method was declared with forward annotations in both releases.
        let listener = owner.commands.bind(py).getattr("_listener")?.call0()?;
        annotations.set_item("client", listener.getattr("Client")?)?;
        annotations.set_item("message", listener.getattr("Message")?)?;
    }
    let raw = partial.call1((&method, receiver))?;
    raw.setattr("__dict__", attributes)?;
    for callback in [&method, &raw] {
        callback.setattr("__name__", "handler")?;
        callback.setattr(
            "__qualname__",
            "listener.<locals>.decorator.<locals>.handler",
        )?;
        callback.setattr("__module__", "pagermaid.listener")?;
        callback.setattr("__annotations__", &annotations)?;
    }
    raw.setattr("_pagermaid_owner", handler.call_method0("func")?)?;
    handler.call_method1("set_handler", (raw,))?;
    Ok(())
}
