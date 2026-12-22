//! Share the exception types used by conversation waits and legacy imports.
use crate::{class, export, new_module, sdk_types::method, set_annotated_init};
use pyo3::{
    prelude::*,
    types::{PyCFunction, PyDict, PyModule, PyString},
};

#[pyfunction(text_signature = "(message, self)")]
fn conversation_error(message: &str, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    instance
        .py()
        .import("builtins")?
        .getattr("Exception")?
        .call_method1("__init__", (instance, message))?;
    Ok(())
}

fn init_qr(
    owner: &Bound<'_, PyAny>,
    instance: &Bound<'_, PyAny>,
    field: &str,
    value: &Bound<'_, PyAny>,
    message: &str,
) -> PyResult<()> {
    instance.setattr(field, value)?;
    owner
        .py()
        .import("builtins")?
        .call_method1("super", (owner, instance))?
        .call_method1("__init__", (message,))?;
    Ok(())
}

#[pyfunction(name = "__init__", text_signature = "(owner, self, msg)")]
fn qr_error(
    owner: &Bound<'_, PyAny>,
    instance: &Bound<'_, PyAny>,
    msg: &Bound<'_, PyAny>,
) -> PyResult<()> {
    init_qr(owner, instance, "msg", msg, "QR code not scanned")
}
#[pyfunction(name = "__init__", text_signature = "(owner, self, code)")]
fn qr_code(
    owner: &Bound<'_, PyAny>,
    instance: &Bound<'_, PyAny>,
    code: &Bound<'_, PyAny>,
) -> PyResult<()> {
    init_qr(owner, instance, "code", code, "QR code not scanned")
}
#[pyfunction(name = "__init__", text_signature = "(owner, self, hint)")]
fn qr_password(
    owner: &Bound<'_, PyAny>,
    instance: &Bound<'_, PyAny>,
    hint: &Bound<'_, PyAny>,
) -> PyResult<()> {
    init_qr(
        owner,
        instance,
        "hint",
        hint,
        "Account needs to be verified",
    )
}

pub(crate) fn install<'py>(
    py: Python<'py>,
    shared: &Bound<'py, PyDict>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let native = new_module(py, "pyromod.utils.errors")?;
    let exception = py.import("builtins")?.getattr("Exception")?;
    let define = |name: &str, base: &Bound<'py, PyAny>| -> PyResult<Bound<'py, PyAny>> {
        let attrs = PyDict::new(py);
        attrs.set_item("__module__", "pyromod.utils.errors")?;
        let cls = class(py, name, base, &attrs)?;
        native.setattr(name, &cls)?;
        Ok(cls)
    };
    let make = wrap_pyfunction!(conversation_error, py)?;
    let partial = py.import("functools")?.getattr("partial")?;
    for (name, msg) in [
        (
            "AlreadyInConversationError",
            "Cannot open exclusive conversation in a chat that already has one open conversation",
        ),
        ("TimeoutConversationError", "Response read timed out"),
        ("ListenerCanceled", "Listener was canceled"),
    ] {
        define(name, &exception)?.setattr(
            "__init__",
            method(glue, &partial.call1((&make, msg))?, false)?,
        )?;
    }
    let define_qr = |name: &str,
                     base: &Bound<'py, PyAny>,
                     field: &str,
                     native_init: Bound<'py, PyCFunction>|
     -> PyResult<Bound<'py, PyAny>> {
        let cls = define(name, base)?;
        // Bind the defining class, just as the __class__ cell in Python's
        // zero-argument super() does. A plugin subclass can extend the MRO.
        let init = partial.call1((native_init, &cls))?;
        set_annotated_init(
            &cls,
            glue,
            &init,
            (field, py.get_type::<PyString>().as_any()),
        )?;
        Ok(cls)
    };
    let base = define_qr(
        "QRCodeWebError",
        &exception,
        "msg",
        wrap_pyfunction!(qr_error, py)?,
    )?;
    define_qr(
        "QRCodeWebCodeError",
        &base,
        "code",
        wrap_pyfunction!(qr_code, py)?,
    )?;
    define_qr(
        "QRCodeWebNeedPWDError",
        &base,
        "hint",
        wrap_pyfunction!(qr_password, py)?,
    )?;
    let module = new_module(py, "pagermaid.errors")?;
    export(
        &module,
        &native,
        &[
            "AlreadyInConversationError",
            "TimeoutConversationError",
            "ListenerCanceled",
        ],
    )?;
    shared.set_item("_dialog_errors", native)?;
    Ok(module)
}
