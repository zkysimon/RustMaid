use crate::helpers::asynchronous;
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};
use std::path::PathBuf;

fn upload<'py>(
    module: &Bound<'py, PyModule>,
    file_path: PathBuf,
    chat: &Bound<'py, PyAny>,
    kwargs: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !file_path.exists() {
        return Ok(false.into_pyobject(py)?.to_owned().into_any());
    }
    let action = if module.getattr("pgm_telethon")?.is_truthy()? {
        "send_file"
    } else {
        "send_document"
    };
    let sent = module
        .getattr("bot")?
        .call_method(action, (chat, file_path), Some(kwargs))?;
    crate::messaging::constant_after(module, &sent, true.into_pyobject(py)?.to_owned().into_any())
}

#[pyfunction(pass_module,name="upload_attachment",signature=(file_path,chat_id,reply_id,message_thread_id=None,caption=None,thumb=None))]
fn pyro<'py>(
    module: &Bound<'py, PyModule>,
    file_path: PathBuf,
    chat_id: &Bound<'py, PyAny>,
    reply_id: &Bound<'py, PyAny>,
    message_thread_id: Option<&Bound<'py, PyAny>>,
    caption: Option<&Bound<'py, PyAny>>,
    thumb: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let kwargs = PyDict::new(module.py());
    kwargs.set_item("reply_to_message_id", reply_id)?;
    kwargs.set_item("message_thread_id", message_thread_id)?;
    kwargs.set_item("caption", caption)?;
    kwargs.set_item("thumb", thumb)?;
    upload(module, file_path, chat_id, &kwargs)
}

#[pyfunction(pass_module,name="upload_attachment",signature=(file_path,chat_id,reply_id,message_thread_id=None,caption=None,document=false,thumb=None,parse_mode=None))]
fn modify<'py>(
    module: &Bound<'py, PyModule>,
    file_path: PathBuf,
    chat_id: &Bound<'py, PyAny>,
    reply_id: &Bound<'py, PyAny>,
    message_thread_id: Option<&Bound<'py, PyAny>>,
    caption: Option<&Bound<'py, PyAny>>,
    document: bool,
    thumb: Option<&Bound<'py, PyAny>>,
    parse_mode: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let kwargs = PyDict::new(module.py());
    kwargs.set_item(
        "reply_to",
        if reply_id.is_truthy()? {
            Some(reply_id)
        } else {
            message_thread_id
        },
    )?;
    kwargs.set_item("force_document", document)?;
    kwargs.set_item("parse_mode", parse_mode)?;
    kwargs.set_item("caption", caption)?;
    kwargs.set_item("thumb", thumb)?;
    upload(module, file_path, chat_id, &kwargs)
}

#[pyfunction(pass_module,name="upload_attachment",signature=(file_path,chat_id,reply_id,caption=None,preview=None,document=None,thumb=None))]
fn archived_modify<'py>(
    module: &Bound<'py, PyModule>,
    file_path: PathBuf,
    chat_id: &Bound<'py, PyAny>,
    reply_id: &Bound<'py, PyAny>,
    caption: Option<&Bound<'py, PyAny>>,
    preview: Option<bool>,
    document: Option<bool>,
    thumb: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let kwargs = PyDict::new(module.py());
    kwargs.set_item("reply_to", reply_id)?;
    kwargs.set_item("caption", caption)?;
    kwargs.set_item("link_preview", preview)?;
    kwargs.set_item("force_document", document)?;
    kwargs.set_item("thumb", thumb)?;
    upload(module, file_path, chat_id, &kwargs)
}

#[pyfunction(pass_module,name="upload_attachment",signature=(file_path,chat_id,reply_id,caption=None,thumb=None))]
fn archived_pyro<'py>(
    module: &Bound<'py, PyModule>,
    file_path: PathBuf,
    chat_id: &Bound<'py, PyAny>,
    reply_id: &Bound<'py, PyAny>,
    caption: Option<&Bound<'py, PyAny>>,
    thumb: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    pyro(module, file_path, chat_id, reply_id, None, caption, thumb)
}

#[pyfunction]
fn ignore_failure(_exc: &Bound<'_, PyAny>) {}

#[pyfunction]
fn perform<'py>(
    call: &Bound<'py, PyAny>,
    _previous: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    call.call0()
}

#[pyfunction(pass_module)]
fn send_report<'py>(
    module: &Bound<'py, PyModule>,
    send: &Bound<'py, PyAny>,
    conversation: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let partial = py.import("functools")?.getattr("partial")?;
    let glue = module.getattr("_async")?;
    let ping = conversation.call_method1("send_message", ("/ping",))?;
    let read = partial.call1((
        module.getattr("bot")?.getattr("send_read_acknowledge")?,
        conversation.getattr("chat_id")?,
    ))?;
    let next = wrap_pyfunction!(perform, py)?;
    let ack = glue.call_method1("then", (ping, partial.call1((&next, read))?))?;
    glue.call_method1("then", (ack, partial.call1((next, send))?))
}

#[pyfunction(pass_module,signature=(plaintext,file_name,reply_id=None,caption=None))]
fn attach_report<'py>(
    module: &Bound<'py, PyModule>,
    plaintext: &str,
    file_name: PathBuf,
    reply_id: Option<&Bound<'py, PyAny>>,
    caption: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let glue = module.getattr("_async")?;
    let partial = py.import("functools")?.getattr("partial")?;
    let options = PyDict::new(py);
    options.set_item("failure", wrap_pyfunction!(ignore_failure, py)?)?;
    let pending = if module.getattr("pgm_telethon")?.is_truthy()? {
        let stack = py.import("contextlib")?.call_method0("AsyncExitStack")?;
        let manager = module
            .getattr("bot")?
            .call_method1("conversation", ("PagerMaid_Modify_bot",))?;
        let enter = stack.call_method1("enter_async_context", (manager,))?;
        let send = partial.call1((
            module.getattr("attach_log")?,
            plaintext,
            1263764543i64,
            file_name,
            reply_id,
            caption,
        ))?;
        options.set_item(
            "success",
            partial.call1((wrap_pyfunction!(send_report, module)?, send))?,
        )?;
        options.set_item("cleanup", stack.getattr("aclose")?)?;
        enter
    } else {
        module.call_method1(
            "attach_log",
            (
                plaintext,
                "PagerMaid_Modify_bot",
                file_name,
                reply_id,
                caption,
            ),
        )?
    };
    glue.call_method("then", (pending,), Some(&options))
}

pub(crate) fn install(
    module: &Bound<'_, PyModule>,
    utils: &Bound<'_, PyModule>,
    telethon: bool,
) -> PyResult<()> {
    let archived = if telethon {
        module.add_function(wrap_pyfunction!(modify, module)?)?;
        wrap_pyfunction!(archived_modify, module)?
    } else {
        module.add_function(wrap_pyfunction!(pyro, module)?)?;
        wrap_pyfunction!(archived_pyro, module)?
    };
    utils.setattr(
        "upload_attachment",
        module
            .getattr("_async")?
            .call_method1("coroutine", (archived,))?,
    )?;
    asynchronous(module, "upload_attachment")?;
    module.add_function(wrap_pyfunction!(attach_report, module)?)?;
    asynchronous(module, "attach_report")
}
