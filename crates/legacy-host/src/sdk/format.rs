//! Select a dialect for plugin output only. Let the pinned SDKs build their own
//! Telegram entities and resolve explicit parse modes and supplied entities.
use pagermaid_model::plugin_format::auto_html;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule, PyString, PyTuple};

pub(super) fn install<'py>(
    py: Python<'py>,
    module: &Bound<'py, PyModule>,
    pyro: &Bound<'py, PyAny>,
    modify: &Bound<'py, PyAny>,
) -> PyResult<()> {
    let partial = py.import("functools")?.getattr("partial")?;
    let modes = py.import("pyrogram.enums")?.getattr("ParseMode")?;
    let parser = pyro.getattr("parser")?;
    parser.setattr(
        "parse",
        partial.call1((
            wrap_pyfunction!(pyro_parse, module)?,
            parser.getattr("parse")?,
            modes,
            pyro,
        ))?,
    )?;

    // The pinned Pyrogram edit method overwrites its entities parameter before
    // parsing. Pass that per-call value through its parse-mode slot; don't
    // replace a shared parser during an await or duplicate the edit request.
    let edit = pyro.getattr("edit_message_text")?;
    let sig = py.import("inspect")?.call_method1("signature", (&edit,))?;
    let wrapped = partial.call1((wrap_pyfunction!(pyro_edit, module)?, &edit, sig))?;
    py.import("functools")?
        .call_method1("update_wrapper", (&wrapped, &edit))?;
    pyro.setattr("edit_message_text", wrapped)?;

    // Telethon routes only the omitted-argument sentinel through the client's
    // default parser. Explicit None, entities and explicit parser objects stay native.
    let markdown = py.import("telethon.extensions.markdown")?;
    let parser = py.import("types")?.getattr("SimpleNamespace")?.call0()?;
    parser.setattr(
        "parse",
        partial.call1((
            wrap_pyfunction!(modify_parse, module)?,
            markdown.getattr("StrictMarkdown")?.getattr("parse")?,
            py.import("telethon.extensions.html")?.getattr("parse")?,
        ))?,
    )?;
    parser.setattr("unparse", markdown.getattr("unparse")?)?;
    modify.setattr("parse_mode", parser)
}

#[pyclass(frozen)]
struct EditEntities(Py<PyAny>);

#[pyfunction(signature = (original, signature, *args, **kwargs))]
fn pyro_edit<'py>(
    original: &Bound<'py, PyAny>,
    signature: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    kwargs: Option<&Bound<'py, PyDict>>,
) -> PyResult<Bound<'py, PyAny>> {
    // Index 4 in the pinned bound method is entities (after parse_mode).
    let entities = if args.len() > 4 {
        Some(args.get_item(4)?)
    } else if let Some(kw) = kwargs {
        kw.get_item("entities")?
    } else {
        None
    };
    if let Some(entities) = entities {
        if entities.is_truthy()? {
            // Binding before rewriting preserves normal duplicate/invalid argument errors.
            let bound = signature.call_method("bind", args, kwargs)?;
            let supplied = bound.getattr("arguments")?;
            supplied.set_item(
                "parse_mode",
                Py::new(original.py(), EditEntities(entities.unbind()))?,
            )?;
            return original.call(
                bound.getattr("args")?.downcast::<PyTuple>()?,
                Some(bound.getattr("kwargs")?.downcast::<PyDict>()?),
            );
        }
    }
    original.call(args, kwargs)
}

// Pyrogram uses None for "inherit client setting" and DISABLED for plain text.
// Keep the SDK coroutine (rather than duplicating any async parsing in Rust).
#[pyfunction(signature = (original, modes, client, text, mode=None))]
fn pyro_parse<'py>(
    original: &Bound<'py, PyAny>,
    modes: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
    mode: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Some(marker) = mode.and_then(|m| m.downcast::<EditEntities>().ok()) {
        return client.py().import("pyrogram.utils")?.call_method1(
            "parse_text_entities",
            (
                client,
                text,
                client.py().None(),
                marker.borrow().0.bind(client.py()),
            ),
        );
    }
    if mode.is_some() || !client.getattr("parse_mode")?.is(&modes.getattr("DEFAULT")?) {
        return original.call1((text, mode));
    }
    if let Ok(value) = text.downcast::<PyString>() {
        if let Some(html) = auto_html(value.to_str()?) {
            return original.call1((html, modes.getattr("HTML")?));
        }
    }
    original.call1((text, modes.getattr("MARKDOWN")?))
}

#[pyfunction]
fn modify_parse<'py>(
    markdown: &Bound<'py, PyAny>,
    html: &Bound<'py, PyAny>,
    text: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if let Ok(value) = text.downcast::<PyString>() {
        if let Some(markup) = auto_html(value.to_str()?) {
            return html.call1((markup,));
        }
    }
    markdown.call1((text,))
}
