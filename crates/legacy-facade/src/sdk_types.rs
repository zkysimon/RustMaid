//! Add constructor names removed by layer 233 without replacing native SDK classes.
use pyo3::{
    exceptions::PyTypeError,
    prelude::*,
    types::{PyDict, PyTuple},
};

#[pyfunction]
fn expiring_instance(class: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    let native = class.getattr("__base__")?;
    Ok(value.is_instance(&native)? && !value.getattr("until")?.is_none())
}

#[pyfunction(signature=(class, *, document_id, until))]
fn expiring_status<'py>(
    class: &Bound<'py, PyAny>,
    document_id: i64,
    until: i32,
) -> PyResult<Bound<'py, PyAny>> {
    let attrs = PyDict::new(class.py());
    attrs.set_item("document_id", document_id)?;
    attrs.set_item("until", until)?;
    class.getattr("__base__")?.call((), Some(&attrs))
}

#[pyfunction]
fn status_isinstance(
    native: &Bound<'_, PyAny>,
    value: &Bound<'_, PyAny>,
    kind: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    if let Ok(tuple) = kind.downcast::<PyTuple>() {
        for member in tuple {
            if status_isinstance(native, value, &member)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if kind.is(native) && value.is_instance(native)? {
        return Ok(value.getattr("until")?.is_none());
    }
    value.is_instance(kind)
}

const AUDIT_FLAGS: &[(&str, &str)] = &[
    ("new_restrictions", "member_restrictions"),
    ("new_privileges", "member_promotions"),
    ("new_members", "member_joins"),
    ("chat_info", "info_changes"),
    ("chat_settings", "setting_changes"),
    ("invite_links", "invite_link_changes"),
    ("deleted_messages", "message_deletions"),
    ("edited_messages", "message_edits"),
    ("pinned_messages", "message_pins"),
    ("leaving_members", "member_leaves"),
    ("video_chats", "video_chat_changes"),
];

#[pyfunction(signature=(instance, **flags))]
fn init_filter(instance: &Bound<'_, PyAny>, flags: Option<&Bound<'_, PyDict>>) -> PyResult<()> {
    instance
        .py()
        .import("pyrogram.types")?
        .getattr("ChatEventLogFilters")?
        .call_method1("__init__", (instance,))?;
    if let Some(flags) = flags {
        for name in flags.keys() {
            let name: String = name.extract()?;
            if !AUDIT_FLAGS.iter().any(|(old, _)| *old == name) {
                return Err(PyTypeError::new_err(format!(
                    "unknown ChatEventFilter flag {name}"
                )));
            }
        }
    }
    for &(old, new) in AUDIT_FLAGS {
        if let Some(value) = flags.map(|f| f.get_item(old)).transpose()?.flatten() {
            instance.setattr(new, value)?;
        } else {
            instance.setattr(new, false)?;
        }
    }
    Ok(())
}

#[pyfunction]
fn set_flag(name: &str, object: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>) -> PyResult<()> {
    object.setattr(name, value)
}

pub(crate) fn install<'py>(py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let builtin = py.import("builtins")?;
    let class = builtin.getattr("type")?;
    let tools = py.import("functools")?;
    let types = py.import("pyrogram.types")?;
    if !types.hasattr("ChatEventFilter")? && types.hasattr("ChatEventLogFilters")? {
        let attrs = PyDict::new(py);
        attrs.set_item("__module__", "pyromod._legacy_types")?;
        attrs.set_item(
            "__init__",
            tools.call_method1("partialmethod", (wrap_pyfunction!(init_filter, py)?,))?,
        )?;
        let attrgetter = py.import("operator")?.getattr("attrgetter")?;
        for (old, new) in AUDIT_FLAGS {
            let get = attrgetter.call1((new,))?;
            let set = tools.call_method1("partial", (wrap_pyfunction!(set_flag, py)?, new))?;
            attrs.set_item(old, builtin.call_method1("property", (get, set))?)?;
        }
        let inspect = py.import("inspect")?;
        let parameter = inspect.getattr("Parameter")?;
        let default = PyDict::new(py);
        default.set_item("default", false)?;
        let mut parameters = Vec::new();
        for (name, _) in AUDIT_FLAGS {
            parameters
                .push(parameter.call((name, parameter.getattr("KEYWORD_ONLY")?), Some(&default))?);
        }
        attrs.set_item(
            "__signature__",
            inspect.getattr("Signature")?.call1((parameters,))?,
        )?;
        let model = class.call1((
            "ChatEventFilter",
            (types.getattr("ChatEventLogFilters")?,),
            attrs,
        ))?;
        types.setattr("ChatEventFilter", model)?;
        if let Ok(all) = types.getattr("__all__") {
            if all.hasattr("append")? && !all.contains("ChatEventFilter")? {
                all.call_method1("append", ("ChatEventFilter",))?;
            }
        }
    }
    let raw = py.import("pyrogram.raw.types")?;
    let native = raw.getattr("EmojiStatus")?;
    if !raw.hasattr("EmojiStatusUntil")? {
        let attrs = PyDict::new(py);
        attrs.set_item(
            "__instancecheck__",
            tools.call_method1("partialmethod", (wrap_pyfunction!(expiring_instance, py)?,))?,
        )?;
        attrs.set_item("__module__", "pyromod._legacy_types")?;
        let metaclass = class.call1(("_ExpiringStatusType", (&class,), attrs))?;
        let attrs = PyDict::new(py);
        attrs.set_item("__slots__", PyTuple::empty(py))?;
        attrs.set_item("__module__", "pyromod._legacy_types")?;
        let inspect = py.import("inspect")?;
        let parameter = inspect.getattr("Parameter")?;
        let params = ["document_id", "until"]
            .iter()
            .map(|name| parameter.call1((name, parameter.getattr("KEYWORD_ONLY")?)))
            .collect::<PyResult<Vec<_>>>()?;
        attrs.set_item(
            "__signature__",
            inspect.getattr("Signature")?.call1((params,))?,
        )?;
        attrs.set_item(
            "__new__",
            builtin.call_method1("staticmethod", (wrap_pyfunction!(expiring_status, py)?,))?,
        )?;
        attrs.set_item("_pagermaid_split_status", true)?;
        raw.setattr(
            "EmojiStatusUntil",
            metaclass.call1(("EmojiStatusUntil", (&native,), attrs))?,
        )?;
    }
    if raw
        .getattr("EmojiStatusUntil")?
        .hasattr("_pagermaid_split_status")?
    {
        return Ok(Some(tools.call_method1(
            "partial",
            (wrap_pyfunction!(status_isinstance, py)?, native),
        )?));
    }
    Ok(None)
}
