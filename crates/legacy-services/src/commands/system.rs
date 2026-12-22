//! Legacy diagnostic functions, parent-owned system commands and SDK restart receipts.
use super::{completed, view, Arguments::Fixed, Export, Message};
use crate::{
    annotate, export,
    helpers::asynchronous,
    insert_module, item,
    managers::{instance_services, service_error},
    messaging::{chat, optional},
    new_module,
};
use pagermaid_services::{
    diagnostics::{self, Error as DiagnosticError, Evaluation, Value},
    restart::{Receipt, Target},
    Services,
};
use pyo3::{
    exceptions::{
        PyBaseException, PyException, PyPermissionError, PyTypeError, PyValueError,
        PyZeroDivisionError,
    },
    prelude::*,
    types::{PyBool, PyDict, PyInt, PyModule, PyString, PyTuple},
};

#[cfg(test)]
mod tests;

pub(super) const EXPORTS: &[Export] = &[
    // The parent must authenticate and read the original packet. Never forward SDK input.
    Export::command("sh", "sh", Message, Message).args(Fixed("")),
    Export::command("sh_eval", "eval", Message, Message).args(Fixed("")),
    Export::command("restart", "restart", Message, Message).args(Fixed("")),
    Export::command("send_log", "send_log", Message, Message).args(Fixed("")),
];

/// Check the native Unicode length before requesting its UTF-8 representation.
/// No conversions, descriptors or methods of a plugin-supplied object are called.
pub(crate) struct DiagnosticInput(pub(crate) Result<String, DiagnosticError>);

impl Default for DiagnosticInput {
    fn default() -> Self {
        Self(Ok(String::new()))
    }
}

impl<'py> FromPyObject<'py> for DiagnosticInput {
    fn extract_bound(value: &Bound<'py, PyAny>) -> PyResult<Self> {
        let text = value
            .downcast::<PyString>()
            .map_err(|_| PyTypeError::new_err("diagnostic input must be a string"))?;
        // SDK message text can be a str subclass. The built-in descriptor reads its
        // Unicode length directly even when the subclass overrides __len__.
        let length: usize = value
            .py()
            .get_type::<PyString>()
            .call_method1("__len__", (text,))?
            .extract()?;
        if length > diagnostics::MAX_BYTES {
            return Ok(Self(Err(DiagnosticError::Limit)));
        }
        let text = text
            .to_str()
            .map_err(|_| PyValueError::new_err("invalid Unicode diagnostic input"))?;
        Ok(Self(if text.len() <= diagnostics::MAX_BYTES {
            Ok(text.to_owned())
        } else {
            Err(DiagnosticError::Limit)
        }))
    }
}

#[pyfunction(signature=(cmd, message=None))]
fn run_eval(cmd: DiagnosticInput, message: Option<&Bound<'_, PyAny>>) -> String {
    let _ = message;
    cmd.0
        .and_then(|s| diagnostics::capture(&s))
        .unwrap_or_else(DiagnosticError::report)
}

fn diagnostic_error(error: DiagnosticError) -> PyErr {
    match error {
        DiagnosticError::Expression | DiagnosticError::Command => {
            PyPermissionError::new_err(error.to_string())
        }
        DiagnosticError::Limit => PyValueError::new_err(error.to_string()),
        DiagnosticError::DivisionByZero => PyZeroDivisionError::new_err(error.to_string()),
    }
}

#[pyfunction]
fn aexec<'py>(
    py: Python<'py>,
    code: DiagnosticInput,
    event: &Bound<'py, PyAny>,
    client: &Bound<'py, PyAny>,
) -> PyResult<Py<PyAny>> {
    let _ = (event, client);
    let result = code
        .0
        .and_then(|code| diagnostics::evaluate(&code))
        .map_err(diagnostic_error)?;
    match result {
        Evaluation::Return(value) => Ok(match value {
            Value::Integer(n) => n.into_pyobject(py)?.into_any().unbind(),
            Value::Float(n) => n.into_pyobject(py)?.into_any().unbind(),
            Value::Boolean(b) => b.into_pyobject(py)?.to_owned().into_any().unbind(),
            Value::Text(text) => PyString::new(py, &text).into_any().unbind(),
            Value::None => py.None(),
        }),
        Evaluation::Expression(_) => Ok(py.None()),
        // sys.stdout is process-wide and can belong to another plugin or the protocol.
        Evaluation::Print(_) => Err(PyPermissionError::new_err(
            "direct print has no private output destination; use run_eval to capture it",
        )),
    }
}

#[pyclass]
struct MessageReceipt {
    db: Services,
    row: Receipt,
    modify: bool,
    from_self: Py<PyAny>,
    glue: Py<PyAny>,
    client: Py<PyAny>,
}

impl MessageReceipt {
    fn fetch<'py>(&self, client: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let Target { cid, mid, .. } = self.row.target;
        if self.modify {
            let kw = PyDict::new(client.py());
            kw.set_item("ids", mid)?;
            client.call_method("get_messages", (cid,), Some(&kw))
        } else {
            client.call_method1("get_messages", (cid, mid))
        }
    }

    fn edit<'py>(
        &self,
        client: &Bound<'py, PyAny>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let py = client.py();
        let target = &self.row.target;
        if message.is_none()
            || !message.getattr("id")?.eq(target.mid)?
            || !chat(message, self.modify)?.eq(target.cid)?
            || !self.from_self.bind(py).call1((message,))?.is_truthy()?
        {
            return Err(PyValueError::new_err(
                "restart message is unavailable or belongs to another sender",
            ));
        }
        let text = optional(message, if self.modify { "raw_text" } else { "text" })?;
        let caption = if self.modify {
            optional(message, "media")?.is_some()
        } else {
            text.is_none()
        };
        let body = match text {
            Some(text) => Some(text),
            None => optional(message, if self.modify { "text" } else { "caption" })?,
        };
        let body = body
            .map(|s| s.extract::<String>())
            .transpose()?
            .unwrap_or_default();
        let Some(result) = self.row.completed_body(&body, caption) else {
            return Ok(None);
        };
        // A direct SDK edit cannot fall back to a reply or turn the message into a file.
        let kw = PyDict::new(py);
        let method = if self.modify {
            kw.set_item("parse_mode", py.None())?;
            "edit_message"
        } else {
            kw.set_item(
                "parse_mode",
                py.import("pyrogram.enums")?
                    .getattr("ParseMode")?
                    .getattr("DISABLED")?,
            )?;
            if caption {
                "edit_message_caption"
            } else {
                "edit_message_text"
            }
        };
        Ok(Some(client.call_method(
            method,
            (target.cid, target.mid, result),
            Some(&kw),
        )?))
    }

    fn confirm(&self) -> PyResult<()> {
        self.db
            .confirm_restart(&self.row.target, false)
            .map_err(service_error)
    }
}

#[pymethods]
impl MessageReceipt {
    fn deliver<'py>(
        slf: &Bound<'py, Self>,
        _previous: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        let read = receipt.fetch(receipt.client.bind(py))?;
        receipt
            .glue
            .bind(py)
            .call_method1("then", (read, slf.getattr("on_message")?))
    }

    fn on_message<'py>(
        slf: &Bound<'py, Self>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let receipt = slf.borrow();
        match receipt.edit(receipt.client.bind(py), message)? {
            Some(edit) => receipt.glue.bind(py).call_method1(
                "then",
                (edit, slf.getattr("on_edited")?, slf.getattr("edit_failed")?),
            ),
            None => {
                receipt.confirm()?;
                Ok(py.None().into_bound(py))
            }
        }
    }

    fn edit_failed(&self, error: &Bound<'_, PyAny>) -> PyResult<()> {
        let (errors, name) = if self.modify {
            ("telethon.errors", "MessageNotModifiedError")
        } else {
            ("pyrogram.errors", "MessageNotModified")
        };
        if error.is_instance(&error.py().import(errors)?.getattr(name)?)? {
            return self.confirm();
        }
        Err(PyErr::from_value(error.clone()))
    }

    fn on_edited(&self, acknowledgement: &Bound<'_, PyAny>) -> PyResult<()> {
        let target = &self.row.target;
        if !acknowledgement.is_truthy()?
            || (!acknowledgement.is_instance_of::<PyBool>()
                && (!acknowledgement.getattr("id")?.eq(target.mid)?
                    || !chat(acknowledgement, self.modify)?.eq(target.cid)?))
        {
            return Err(PyValueError::new_err(
                "SDK did not confirm the restart edit",
            ));
        }
        self.confirm()
    }
}

fn completion(module: &Bound<'_, PyModule>) -> PyResult<String> {
    module
        .call_method1("lang", ("restart_complete",))?
        .extract()
}

#[pyclass]
struct ExitMessages {
    module: Py<PyModule>,
    client: Py<PyAny>,
}

impl ExitMessages {
    fn schedule_retry(&self, py: Python<'_>) -> PyResult<()> {
        let module = self.module.bind(py);
        let scheduler = module.getattr("_scheduler")?;
        if !self.client.bind(py).is(&module.getattr("_bot")?)
            || !scheduler.getattr("running")?.is_truthy()?
        {
            return Ok(());
        }
        let dt = py.import("datetime")?;
        let now = dt
            .getattr("datetime")?
            .call_method1("now", (dt.getattr("timezone")?.getattr("utc")?,))?;
        let run_at = now.call_method1("__add__", (dt.call_method1("timedelta", (0, 30))?,))?;
        let options = PyDict::new(py);
        options.set_item("id", "system.restart_receipts")?;
        options.set_item("replace_existing", true)?;
        options.set_item("run_date", run_at)?;
        options.set_item("args", (true, self.client.bind(py)))?;
        scheduler.call_method(
            "add_job",
            (module.getattr("process_exit")?, "date"),
            Some(&options),
        )?;
        Ok(())
    }
}

#[pymethods]
impl ExitMessages {
    fn retry(&self, error: &Bound<'_, PyAny>) -> PyResult<()> {
        if error.is_instance_of::<PyException>() {
            return self.schedule_retry(error.py());
        }
        if error.is_instance(&error.py().import("asyncio")?.getattr("CancelledError")?)? {
            // Shutdown may already have stopped the scheduler. The next startup
            // still owns the durable row and the caller must see its cancellation.
            let _ = self.schedule_retry(error.py());
        }
        Err(PyErr::from_value(error.clone()))
    }

    fn begin<'py>(
        slf: &Bound<'py, Self>,
        _previous: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let job = slf.borrow();
        let module = job.module.bind(py);
        if !instance_services(module)?
            .has_sdk_restart_receipts()
            .map_err(service_error)?
        {
            return Ok(py.None().into_bound(py));
        }
        let client = job.client.bind(py);
        let me = match optional(client, "me")? {
            Some(me) => me,
            None => client.call_method0("get_me")?,
        };
        module
            .getattr("_async")?
            .call_method1("then", (me, slf.getattr("on_owner")?))
    }

    fn on_owner<'py>(
        slf: &Bound<'py, Self>,
        me: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let job = slf.borrow();
        let py = me.py();
        let account = me.getattr("id")?.extract()?;
        let module = job.module.bind(py);
        let modify = module.getattr("_modify")?.is_truthy()?;
        let db = instance_services(module)?;
        let complete = completion(module)?;
        let rows = db
            .sdk_restart_receipts(account, &complete)
            .map_err(service_error)?;
        if rows.is_empty() {
            return Ok(py.None().into_bound(py));
        }
        let glue = module.getattr("_async")?;
        let asyncio = py.import("asyncio")?;
        let done = wrap_pyfunction!(completed, py)?;
        let opts = PyDict::new(py);
        // Each operation acquires the same FIFO lock before issuing get_messages.
        // A failure retains only that row. Cancelling gather cancels outstanding
        // reads/edits and never commits their receipt on the cancellation path.
        opts.set_item("context", asyncio.call_method0("Lock")?)?;
        opts.set_item("failure", slf.getattr("retry")?)?;
        let mut tasks = Vec::with_capacity(rows.len());
        for row in rows {
            let receipt = Bound::new(
                py,
                MessageReceipt {
                    db: db.clone(),
                    row,
                    modify,
                    from_self: module.getattr("from_self")?.unbind(),
                    glue: glue.clone().unbind(),
                    client: job.client.clone_ref(py),
                },
            )?;
            tasks.push(glue.call_method(
                "then",
                (py.None(), receipt.getattr("deliver")?),
                Some(&opts),
            )?);
        }
        let batch = asyncio.getattr("gather")?.call1(PyTuple::new(py, tasks)?)?;
        glue.call_method1("then", (batch, done))
    }
}

#[pyfunction(pass_module, signature=(start, _client, message=None))]
fn process_exit<'py>(
    module: &Bound<'py, PyModule>,
    start: &Bound<'py, PyAny>,
    _client: &Bound<'py, PyAny>,
    message: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let client = if _client.is_none() {
        module.getattr("_bot")?
    } else {
        _client.clone()
    };
    if let Some(message) = message {
        // Recording must also work after the SDK disconnected. Save the old
        // cid/mid immediately; delivery verifies peer and authorship on the next start.
        let modify = module.getattr("_modify")?.is_truthy()?;
        let me = optional(&client, "me")?;
        let mut account = me
            .as_ref()
            .and_then(|u| u.getattr("id").ok()?.extract::<i64>().ok())
            .filter(|id| *id > 0);
        if account.is_none() && module.call_method1("from_self", (message,))?.is_truthy()? {
            let sender = if modify {
                optional(message, "sender_id")?
            } else {
                optional(message, "from_user")?
                    .map(|u| optional(&u, "id"))
                    .transpose()?
                    .flatten()
            };
            account = sender
                .and_then(|id| id.extract::<i64>().ok())
                .filter(|id| *id > 0);
        }
        let target = Target::new(
            account,
            chat(message, modify)?.extract()?,
            message.getattr("id")?.extract()?,
        )
        .map_err(service_error)?;
        instance_services(module)?
            .remember_restart(&target, None, &completion(module)?)
            .map_err(service_error)?;
        return Ok(py.None().into_bound(py));
    }
    if !start.is_truthy()? {
        return Ok(py.None().into_bound(py));
    }
    let job = Bound::new(
        py,
        ExitMessages {
            module: module.clone().unbind(),
            client: client.unbind(),
        },
    )?;
    let lock = PyDict::new(py);
    lock.set_item("context", module.getattr("_lock")?)?;
    lock.set_item("failure", job.getattr("retry")?)?;
    lock.set_item("exceptions", py.get_type::<PyBaseException>())?;
    module
        .getattr("_async")?
        .call_method("then", (py.None(), job.getattr("begin")?), Some(&lock))
}

#[pyfunction(pass_module)]
fn restart_shutdown_hook<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.call_method1("process_exit", (false, client, message))
}

#[pyfunction(pass_module)]
fn restart_startup_hook<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.call_method1("process_exit", (true, client))
}

pub(super) fn install(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let common = match modules.get_item("pagermaid.common.system")? {
        Some(module) => module.downcast_into::<PyModule>()?,
        None => new_module(py, "pagermaid.common.system")?,
    };
    let shared = item(modules, "pagermaid.static")?;
    if !shared.hasattr("_restart_lock")? {
        shared.setattr("_restart_lock", py.import("asyncio")?.call_method0("Lock")?)?;
    }
    common.setattr(
        "_instance",
        item(modules, "pagermaid.common.plugin")?.getattr("_instance")?,
    )?;
    common.setattr("_lock", shared.getattr("_restart_lock")?)?;
    common.setattr("_modify", modify)?;
    let services = item(modules, "pagermaid.services")?;
    common.setattr("_bot", services.getattr("bot")?)?;
    common.setattr("_scheduler", services.getattr("scheduler")?)?;
    common.setattr("_async", glue)?;
    export(
        &common,
        &item(modules, "pagermaid.utils")?,
        &["lang", "from_self"],
    )?;
    common.add_function(wrap_pyfunction!(run_eval, &common)?)?;
    common.add_function(wrap_pyfunction!(aexec, &common)?)?;
    asynchronous(&common, "run_eval")?;
    asynchronous(&common, "aexec")?;
    let string = py.get_type::<PyString>();
    annotate(
        &common.getattr("run_eval")?,
        Some(("cmd", string.as_any())),
        Some(string.as_any()),
    )?;
    common.add_function(wrap_pyfunction!(process_exit, &common)?)?;
    asynchronous(&common, "process_exit")?;
    annotate(
        &common.getattr("process_exit")?,
        Some(("start", py.get_type::<PyInt>().as_any())),
        None,
    )?;
    insert_module(modules, &common)?;

    let system = view(py, modules, "system")?;
    system.setattr("_async", glue)?;
    export(
        &system,
        common.as_any(),
        &["lang", "process_exit", "run_eval"],
    )?;
    if !system.hasattr("paste_pb")? {
        if let Some(paste) = optional(common.as_any(), "paste_pb")? {
            system.setattr("paste_pb", paste)?;
        }
    }
    let message_hint = PyString::new(py, "Message");
    let callbacks = system.getattr("_command_callbacks")?;
    for spec in EXPORTS {
        annotate(
            &callbacks.get_item(spec.name)?.get_item(0)?,
            Some(("message", message_hint.as_any())),
            None,
        )?;
    }
    system.add_function(wrap_pyfunction!(restart_startup_hook, &system)?)?;
    system.add_function(wrap_pyfunction!(restart_shutdown_hook, &system)?)?;
    let phases = shared.getattr("hook_functions")?;
    // HookRunner injects the Pyro client when both SDKs are present. Install once
    // for the whole worker and switch to that provider if Modify was loaded first.
    let previous = optional(&shared, "_restart_hooks")?;
    let replace = match &previous {
        Some(pair) => pair.get_item(0)?.is_truthy()? && !modify,
        None => true,
    };
    for (index, (name, phase)) in [
        ("restart_startup_hook", "startup"),
        ("restart_shutdown_hook", "shutdown"),
    ]
    .into_iter()
    .enumerate()
    {
        asynchronous(&system, name)?;
        let callback = system.getattr(name)?;
        annotate(
            &callback,
            Some(("client", PyString::new(py, "Client").as_any())),
            None,
        )?;
        if phase == "shutdown" {
            annotate(&callback, Some(("message", message_hint.as_any())), None)?;
        }
        if replace {
            let set = phases.get_item(phase)?;
            if let Some(pair) = &previous {
                set.call_method1("discard", (pair.get_item(index + 1)?,))?;
            }
            set.call_method1("add", (system.getattr(name)?,))?;
        }
    }
    if replace {
        shared.setattr(
            "_restart_hooks",
            (
                modify,
                system.getattr("restart_startup_hook")?,
                system.getattr("restart_shutdown_hook")?,
            ),
        )?;
    }
    Ok(())
}
