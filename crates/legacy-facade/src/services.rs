//! Add plugin-owned decorators and SDK type exports to the shared service views.

use crate::{
    dialect::Dialect,
    registration::{CommandHandler, Owner},
};
use pyo3::{
    exceptions::{PyImportError, PyTypeError},
    prelude::*,
    types::{PyDict, PyList, PyString},
};

fn module<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    name: &str,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(existing) = modules.get_item(name)? {
        return Ok(existing);
    }
    let result = PyModule::new(py, name)?;
    result.setattr("__package__", name)?;
    result.setattr("__path__", PyList::empty(py))?;
    modules.set_item(name, &result)?;
    Ok(result.into_any())
}

// pyromod's @patch returns its subclass and installs the marked methods on the
// SDK base. Both listen imports must keep that same subclass across plugin scopes.
fn listen_class<'py>(
    shared: &Bound<'py, PyDict>,
    native: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let name = native.getattr("__name__")?.extract::<String>()?;
    let key = format!("pyromod.listen.listen.{name}");
    if let Some(existing) = shared.get_item(&key)? {
        return Ok(existing);
    }
    let attrs = PyDict::new(native.py());
    attrs.set_item("__module__", "pyromod.listen.listen")?;
    let class = native.get_type().call1((name, (native,), attrs))?;
    shared.set_item(key, &class)?;
    Ok(class)
}

#[pyfunction]
fn identity(function: Bound<'_, PyAny>) -> Bound<'_, PyAny> {
    function
}

#[pyfunction]
#[pyo3(signature=(version=Python::with_gil(|gil| 2_i32.into_pyobject(gil).unwrap().into_any().unbind())), text_signature="(version=2)")]
fn require_mod_version<'py>(py: Python<'py>, version: Py<PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if version.bind(py).gt(2)? {
        return Err(PyImportError::new_err(
            "plugin requires a newer pyromod version",
        ));
    }
    Ok(wrap_pyfunction!(identity, py)?.into_any())
}

#[pyfunction]
fn patchable(func: Bound<'_, PyAny>) -> PyResult<Bound<'_, PyAny>> {
    func.setattr("patchable", true)?;
    Ok(func)
}

const PATCH_UTILS: &str = "pyromod.utils.utils";

#[pyfunction]
fn install_patch<'py>(
    obj: &Bound<'py, PyAny>,
    container: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = obj.py();
    let builtins = py.import("builtins")?;
    let getattr = builtins.getattr("getattr")?;
    let attr_or_none =
        |value: &Bound<'py, PyAny>, name: &str| getattr.call1((value, name, py.None()));
    let attributes = builtins.call_method1("vars", (&container,))?;
    for entry in attributes.call_method0("items")?.try_iter()? {
        let (name, method): (Bound<'py, PyAny>, Bound<'py, PyAny>) = entry?.extract()?;
        if !getattr.call1((&method, "patchable", false))?.is_truthy()? {
            continue;
        }

        let previous = getattr.call1((obj, &name, py.None()))?;
        let original_name = PyString::new(py, "old{}")
            .call_method1("format", (&name,))?
            .downcast_into::<PyString>()?;
        // A hot reload recreates functions. Keep the original available to the new method.
        let qualified = attr_or_none(&method, "__qualname__")?;
        let reinstall = previous.is(&method)
            || (!qualified.is_none()
                && attr_or_none(&previous, "__qualname__")?.eq(&qualified)?
                && attr_or_none(&previous, "__module__")?
                    .eq(attr_or_none(&method, "__module__")?)?);
        if !reinstall || !obj.hasattr(&original_name)? {
            obj.setattr(original_name, &previous)?;
        }
        obj.setattr(name.downcast::<PyString>()?, method)?;
    }
    Ok(container)
}

/// Install marked methods on the native class and retain its original methods.
#[pyfunction(pass_module)]
fn patch<'py>(glue: &Bound<'py, PyModule>, obj: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = glue.py();
    let install = py
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(install_patch, py)?, obj))?;
    let wrapper = glue.call_method1("function_adapter", (install,))?;
    wrapper.setattr("__module__", PATCH_UTILS)?;
    wrapper.setattr("__name__", "wrapper")?;
    wrapper.setattr("__qualname__", "patch.<locals>.wrapper")?;
    wrapper.setattr("__doc__", py.None())?;
    Ok(wrapper)
}

#[pyfunction]
fn get_dialogs_list<'py>(client: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    client.call_method0("get_dialogs_list")
}

#[pyfunction(signature=(client,chat_id,max_id=0),text_signature="(self, chat_id, max_id=0)")]
fn read_chat_history<'py>(
    client: &Bound<'py, PyAny>,
    chat_id: &Bound<'py, PyAny>,
    max_id: i64,
) -> PyResult<Bound<'py, PyAny>> {
    client.call_method1("read_chat_history", (chat_id, max_id))
}

fn install_reaction_filter<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    helpers: &Bound<'py, PyAny>,
) -> PyResult<()> {
    const NAME: &str = "pyromod.utils.mod_filters";
    if let Some(filters) = shared.get_item(NAME)? {
        return modules.set_item(NAME, filters);
    }
    let filters = module(py, modules, NAME)?;
    let message = module(py, modules, "pagermaid.enums")?.getattr("Message")?;
    let create = py.import("pyrogram.filters")?.getattr("create")?;
    let callback = helpers.getattr("reacted_filter")?;
    callback.setattr("__module__", NAME)?;
    callback
        .getattr("__annotations__")?
        .set_item("m", &message)?;
    filters.setattr("Message", message)?;
    filters.setattr("create", &create)?;
    filters.setattr("reacted", create.call1((&callback,))?)?;
    filters.setattr("reacted_filter", callback)?;
    shared.set_item(NAME, filters)
}

pub(crate) fn modules<'py>(
    py: Python<'py>,
    base: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    dialect: Dialect,
) -> PyResult<Bound<'py, PyDict>> {
    let modules = base.clone();
    for name in [
        "pagermaid",
        "pagermaid.enums",
        "pagermaid.enums._client",
        "pagermaid.enums.command",
        "pagermaid.listener",
        "pagermaid.inject",
        "pagermaid.services",
        "pagermaid.dependence",
        "pagermaid.utils",
        "pagermaid.version",
        "pyromod",
        "pyromod.listen",
        "pyromod.listen.listen",
        "pyromod.utils",
        "pyromod.utils.utils",
        "pyromod.utils.errors",
    ] {
        module(py, &modules, name)?;
    }
    let (sdk, client_name, message) = if dialect == Dialect::Pyro {
        (
            "pyrogram",
            "Client",
            py.import("pyrogram.types")?.getattr("Message")?,
        )
    } else {
        (
            "telethon",
            "TelegramClient",
            py.import("telethon.tl.patched")?.getattr("Message")?,
        )
    };
    let client_class = py.import(sdk)?.getattr(client_name)?;
    let listen_client = listen_class(shared, &client_class)?;
    for name in ["pyromod.listen", "pyromod.listen.listen"] {
        let target = module(py, &modules, name)?;
        target.setattr(client_name, &listen_client)?;
        target.setattr("Message", &message)?;
        if dialect == Dialect::Modify {
            target.setattr("Client", &client_class)?;
        }
    }
    let pyromod = module(py, &modules, "pyromod")?;
    pyromod.setattr("__version__", 2)?;
    let helpers = modules
        .get_item("pagermaid.static")?
        .unwrap()
        .getattr("_async")?;
    CommandHandler::install(py, &modules, shared, dialect, &helpers)?;
    // The management view and the loader must agree on Python files, disabled packages and native manifests.
    let installed = modules.get_item("pagermaid.modules")?.unwrap();
    let list = py.import("functools")?.call_method1(
        "partial",
        (
            shared.get_item("_legacy_scan_plugins")?.unwrap(),
            installed.getattr("_plugins")?,
        ),
    )?;
    installed.setattr(
        "__list_plugins",
        helpers.call_method1("function_adapter", (list,))?,
    )?;
    installed.setattr(
        "plugin_list",
        shared.get_item("_legacy_active_plugins")?.unwrap(),
    )?;
    pyromod.setattr(
        "require_mod_version",
        helpers.call_method1(
            "function_adapter",
            (wrap_pyfunction!(require_mod_version, py)?,),
        )?,
    )?;
    // Re-export the same decorator functions through both modules in both dialects.
    let leaf = module(py, &modules, PATCH_UTILS)?;
    let package = module(py, &modules, "pyromod.utils")?;
    for (name, native) in [
        (
            "patch",
            wrap_pyfunction!(patch, helpers.downcast::<PyModule>()?)?,
        ),
        ("patchable", wrap_pyfunction!(patchable, py)?),
    ] {
        let key = format!("{PATCH_UTILS}.{name}");
        let function = match shared.get_item(&key)? {
            Some(existing) => existing,
            None => {
                let function = helpers.call_method1("function_adapter", (native,))?;
                function.setattr("__module__", PATCH_UTILS)?;
                shared.set_item(key, &function)?;
                function
            }
        };
        leaf.setattr(name, &function)?;
        package.setattr(name, function)?;
    }
    let errors = shared
        .get_item("_dialog_errors")?
        .ok_or_else(|| PyImportError::new_err("missing shared pyromod exception types"))?;
    modules.set_item("pyromod.utils.errors", errors)?;
    if dialect == Dialect::Pyro {
        let listen = module(py, &modules, "pyromod.listen")?;
        for name in ["User", "Chat"] {
            listen.setattr(name, py.import("pyrogram.types")?.getattr(name)?)?;
        }
        listen.setattr(
            "MessageHandler",
            listen_class(
                shared,
                &py.import("pyrogram.handlers")?.getattr("MessageHandler")?,
            )?,
        )?;
        module(py, &modules, "pyromod.utils.conversation")?;
    }
    let listen = module(py, &modules, "pyromod.listen.listen")?;
    let dialogs = module(py, &modules, "pyromod.methods.get_dialogs_list")?;
    let query = helpers.call_method1("coroutine", (wrap_pyfunction!(get_dialogs_list, py)?,))?;
    dialogs.setattr("get_dialogs_list", &query)?;
    listen.setattr("get_dialogs_list_func", query)?;
    if dialect == Dialect::Pyro {
        install_reaction_filter(py, &modules, shared, &helpers)?;
        let read = module(py, &modules, "pyromod.methods.read_chat_history")?;
        let reader =
            helpers.call_method1("coroutine", (wrap_pyfunction!(read_chat_history, py)?,))?;
        read.setattr("read_chat_history", &reader)?;
        listen.setattr("read_chat_history_func", reader)?;
        for name in ["Chat", "User"] {
            listen.setattr(name, py.import("pyrogram.types")?.getattr(name)?)?;
        }
        for name in ["MessageHandler", "EditedMessageHandler"] {
            listen.setattr(
                name,
                listen_class(shared, &py.import("pyrogram.handlers")?.getattr(name)?)?,
            )?;
        }
        listen.setattr(
            "Dispatcher",
            listen_class(
                shared,
                &py.import("pyrogram.dispatcher")?.getattr("Dispatcher")?,
            )?,
        )?;
        let legacy = module(py, &modules, "pyromod._legacy_types")?;
        legacy.setattr(
            "ChatEventFilter",
            py.import("pyrogram.types")?.getattr("ChatEventFilter")?,
        )?;
        for name in ["EmojiStatus", "EmojiStatusUntil"] {
            legacy.setattr(name, py.import("pyrogram.raw.types")?.getattr(name)?)?;
        }
    }
    // Connect the additional modules for dotted and from-imports.
    let keys: Vec<String> = modules.keys().extract()?;
    for name in keys {
        let mut child = name.as_str();
        while let Some((parent, attr)) = child.rsplit_once('.') {
            let parent_view = module(py, &modules, parent)?;
            parent_view.setattr(attr, module(py, &modules, child)?)?;
            child = parent;
        }
    }
    Ok(modules)
}

pub(crate) fn attach(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    owner: &Bound<'_, Owner>,
) -> PyResult<()> {
    let borrowed = owner.borrow();
    let bot = borrowed.client.bind(py);
    modules
        .get_item("pagermaid.common.reload")?
        .unwrap()
        .setattr("_runtime", borrowed.facade.bind(py))?;
    for name in ["pagermaid", "pagermaid.services", "pagermaid.dependence"] {
        modules.get_item(name)?.unwrap().setattr("bot", bot)?;
    }
    let hooks = modules.get_item("pagermaid.listener")?.unwrap();
    let helpers = modules
        .get_item("pagermaid.static")?
        .unwrap()
        .getattr("_async")?;
    hooks.setattr(
        "listener",
        helpers.call_method1("function_adapter", (owner.getattr("listener")?,))?,
    )?;
    hooks.setattr("bot", bot)?;
    for (source, names) in [
        (
            "pagermaid.enums.command",
            &["CommandHandler", "CommandHandlerDecorator"][..],
        ),
        ("pagermaid.enums", &["Client", "Message"]),
        ("pagermaid.utils", &["lang", "alias_command"]),
        ("pagermaid.static", &["all_permissions", "help_messages"]),
        ("pagermaid.config", &["Config"]),
        ("pagermaid.hook", &["HookRunner"]),
    ] {
        let source = modules.get_item(source)?.unwrap();
        for name in names {
            hooks.setattr(*name, source.getattr(*name)?)?;
        }
    }
    let listener_utils = modules.get_item("pagermaid.utils.listener")?.unwrap();
    if let Ok(format) = listener_utils.getattr("format_exc") {
        hooks.setattr("format_exc_text", format)?;
    }
    hooks.setattr("get_permission_name", borrowed.permission_name.bind(py))?;
    if borrowed.dialect == Dialect::Pyro {
        let conversation = modules.get_item("pyromod.utils.conversation")?.unwrap();
        let errors = modules.get_item("pyromod.utils.errors")?.unwrap();
        let class = crate::conversation::conversation_type(
            bot,
            &errors,
            borrowed.facade.borrow(py).glue.bind(py),
            &helpers,
        )?;
        // A shared account can already have waits from a predecessor. Export
        // the exceptions raised by that manager and the leased SDK cancellation.
        let actual = class.getattr("_errors")?;
        let sdk_cancelled = crate::sdk_methods::leased_cancellation(bot)?;
        let public = modules.get_item("pagermaid.errors")?.unwrap();
        for name in [
            "AlreadyInConversationError",
            "TimeoutConversationError",
            "ListenerCanceled",
        ] {
            let kind = match (name, &sdk_cancelled) {
                ("ListenerCanceled", Some(kind)) => kind.clone(),
                _ => actual.getattr(name)?,
            };
            errors.setattr(name, &kind)?;
            public.setattr(name, kind)?;
        }
        conversation.setattr("Conversation", &class)?;
        conversation.setattr("_scopes", class.getattr("_scopes")?)?;
        conversation.setattr("utils", py.import("pyrogram.utils")?)?;
        let peers = py.import("pyrogram.raw.types")?;
        for name in [
            "InputPeerSelf",
            "InputPeerChannel",
            "InputPeerChat",
            "InputPeerUser",
        ] {
            conversation.setattr(name, peers.getattr(name)?)?;
        }
        for name in ["AlreadyInConversationError", "TimeoutConversationError"] {
            conversation.setattr(name, errors.getattr(name)?)?;
        }
        modules
            .get_item("pyromod.listen.listen")?
            .unwrap()
            .setattr("Conversation", class)?;
        hooks.setattr(
            "raw_listener",
            helpers.call_method1("function_adapter", (owner.getattr("raw_listener")?,))?,
        )?;
    }
    if let Some(static_module) = modules.get_item("pagermaid.static")? {
        if let Ok(context) = static_module.getattr("read_context") {
            hooks.setattr("read_context", context)?;
        }
    }
    let services = modules
        .get_item("pagermaid.services")?
        .ok_or_else(|| PyTypeError::new_err("missing services module"))?;
    if let Ok(logger) = modules.get_item("pagermaid")?.unwrap().getattr("logs") {
        hooks.setattr("logs", logger)?;
    }
    if let Some(config) = modules.get_item("pagermaid.config")? {
        if let Ok(data) = config.getattr("config") {
            hooks.setattr("config", data)?;
        }
    }
    debug_assert!(services.is(borrowed.services.bind(py)));
    if let Some(prune) = modules.get_item("pagermaid.modules.prune")? {
        let function = prune.getattr("self_prune")?;
        let handler = CommandHandler::builtin(owner, &function, Some("selfprune"))?;
        prune.setattr("self_prune", handler)?;
    }
    Ok(())
}
