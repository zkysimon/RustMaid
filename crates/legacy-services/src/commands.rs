//! Callable views of the parent's built-ins. Registration and Telegram delivery
//! belong to the parent. SDK objects stay in the worker.

use pyo3::{
    exceptions::PyAttributeError,
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{insert_module, item, new_module};

mod guards;
mod helpers;
mod plugin;
mod profile_status;
mod system;
pub(crate) use system::DiagnosticInput;
#[cfg(test)]
mod tests;
mod update;
mod views;

#[derive(Clone, Copy)]
enum Shape {
    Message,
    ClientMessage,
    BotMessage,
    Context,
    BotContext,
}

#[derive(Clone, Copy)]
enum Arguments {
    Text,
    Parameters,
    Fixed(&'static str),
    SudoChild(&'static str),
    AptChild,
}

struct Export {
    name: &'static str,
    method: &'static str,
    pyro: Shape,
    modify: Shape,
    arguments: Arguments,
    child: bool,
}

impl Export {
    const fn command(name: &'static str, method: &'static str, pyro: Shape, modify: Shape) -> Self {
        Self {
            name,
            method,
            pyro,
            modify,
            arguments: Arguments::Text,
            child: false,
        }
    }

    const fn args(mut self, arguments: Arguments) -> Self {
        self.arguments = arguments;
        self
    }

    const fn child(mut self) -> Self {
        self.child = true;
        self
    }
}

use Arguments::{Fixed, Parameters, SudoChild};
use Shape::{BotContext, BotMessage, ClientMessage, Context, Message};

const COMMANDS: &[(&str, &[Export])] = &[
    (
        "account",
        &[
            Export::command("username", "username", ClientMessage, Context).args(Parameters),
            Export::command("name", "name", ClientMessage, Context).args(Parameters),
            Export::command("pfp", "pfp", ClientMessage, BotContext).args(Fixed("")),
            Export::command("bio", "bio", ClientMessage, BotContext),
            Export::command("rmpfp", "rmpfp", ClientMessage, BotContext),
            Export::command("profile", "profile", ClientMessage, Context).args(Parameters),
            Export::command("block_user", "block", ClientMessage, Context).args(Parameters),
            Export::command("unblock_user", "unblock", ClientMessage, Context).args(Parameters),
        ],
    ),
    (
        "avoid",
        &[
            Export::command("ghost", "ghost", Message, Message),
            Export::command("ghost_true", "ghost", ClientMessage, ClientMessage)
                .args(Fixed("true"))
                .child(),
            Export::command("ghost_false", "ghost", ClientMessage, ClientMessage)
                .args(Fixed("false"))
                .child(),
            Export::command("ghost_status", "ghost", Message, Message)
                .args(Fixed("status"))
                .child(),
            Export::command("deny", "deny", Message, Message),
            Export::command("deny_true", "deny", ClientMessage, ClientMessage)
                .args(Fixed("true"))
                .child(),
            Export::command("deny_false", "deny", ClientMessage, ClientMessage)
                .args(Fixed("false"))
                .child(),
            Export::command("deny_status", "deny", Message, Message)
                .args(Fixed("status"))
                .child(),
        ],
    ),
    (
        "backup",
        &[
            Export::command("backup", "backup", Message, Message).args(Fixed("")),
            Export::command("recovery", "recovery", Message, Message).args(Fixed("")),
        ],
    ),
    (
        "clock",
        &[Export::command("time", "time", Message, Message).args(Parameters)],
    ),
    (
        "help",
        &[
            Export::command("help_command", "help", Message, Message),
            Export::command("help_raw_command", "help_raw", Message, Message),
            Export::command("lang_change", "lang", Message, Message),
            Export::command("alias_commands", "alias", Message, Message).args(Parameters),
        ],
    ),
    (
        "message",
        &[
            Export::command("userid", "id", Message, Context).args(Fixed("")),
            Export::command("uslog", "uslog", Message, Message),
            Export::command("logging", "log", Message, Message),
            Export::command("re", "re", Message, Message),
        ],
    ),
    (
        "prune",
        &[
            Export::command("prune", "prune", ClientMessage, Context).args(Fixed("")),
            Export::command("your_prune", "yourprune", BotMessage, Message).args(Parameters),
            Export::command("delete", "del", Message, Message).args(Fixed("")),
        ],
    ),
    (
        "status",
        &[
            Export::command("sysinfo", "sysinfo", Message, Message).args(Fixed("")),
            Export::command("status", "status", Message, Message).args(Fixed("")),
            Export::command("stats", "stats", ClientMessage, ClientMessage).args(Fixed("")),
            Export::command("connection", "connection", ClientMessage, Context).args(Fixed("")),
            Export::command("ping_dc", "pingdc", Message, Message).args(Fixed("")),
            Export::command("ping", "ping", ClientMessage, BotMessage).args(Fixed("")),
        ],
    ),
    (
        "reload",
        &[Export::command("reload_plugins", "reload", Message, Message).args(Fixed(""))],
    ),
    ("system", system::EXPORTS),
    ("plugin", plugin::EXPORTS),
    (
        "sudo",
        &[
            Export::command("sudo_change", "sudo", Message, Message).args(Fixed("")),
            Export::command("sudo_on", "sudo.on", Message, Message)
                .args(Fixed(""))
                .child(),
            Export::command("sudo_off", "sudo.off", Message, Message)
                .args(Fixed(""))
                .child(),
            Export::command("sudo_add", "sudo.add", Message, Message)
                .args(SudoChild("add"))
                .child(),
            Export::command("sudo_remove", "sudo.remove", Message, Message)
                .args(SudoChild("remove"))
                .child(),
            Export::command("sudo_list", "sudo.list", ClientMessage, ClientMessage)
                .args(Fixed(""))
                .child(),
            Export::command("sudo_glist", "sudo.glist", Message, Message)
                .args(SudoChild("glist"))
                .child(),
            Export::command("sudo_gaddu", "sudo.gaddu", Message, Message)
                .args(SudoChild("gaddu"))
                .child(),
            Export::command("sudo_gdelu", "sudo.gdelu", Message, Message)
                .args(SudoChild("gdelu"))
                .child(),
            Export::command("sudo_gaddp", "sudo.gaddp", Message, Message)
                .args(SudoChild("gaddp"))
                .child(),
            Export::command("sudo_gdelp", "sudo.gdelp", Message, Message)
                .args(SudoChild("gdelp"))
                .child(),
            Export::command("sudo_uaddp", "sudo.uaddp", Message, Message)
                .args(SudoChild("uaddp"))
                .child(),
            Export::command("sudo_udelp", "sudo.udelp", Message, Message)
                .args(SudoChild("udelp"))
                .child(),
            Export::command("sudo_grename", "sudo.grename", Message, Message)
                .args(SudoChild("grename"))
                .child(),
        ],
    ),
];

fn optional_attr<'py>(
    object: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    match object.getattr(name) {
        Ok(value) => Ok((!value.is_none()).then_some(value)),
        Err(error) if error.is_instance_of::<PyAttributeError>(object.py()) => Ok(None),
        Err(error) => Err(error),
    }
}

fn sdk_arguments(message: &Bound<'_, PyAny>, prefer_parameters: bool) -> PyResult<String> {
    // Plugins may replace parameter or arguments on a real SDK message before
    // calling a built-in. Read the same field that the historical function read.
    if prefer_parameters {
        if let Some(parts) = optional_attr(message, "parameter")? {
            return Ok(parts.extract::<Vec<String>>()?.join(" "));
        }
    }
    if let Some(text) = optional_attr(message, "arguments")? {
        return text.extract();
    }
    if !prefer_parameters {
        if let Some(parts) = optional_attr(message, "parameter")? {
            return Ok(parts.extract::<Vec<String>>()?.join(" "));
        }
    }
    Ok(String::new())
}

impl Arguments {
    fn read(self, message: &Bound<'_, PyAny>) -> PyResult<String> {
        if let Self::Fixed(value) = self {
            return Ok(value.into());
        }
        let text = sdk_arguments(
            message,
            matches!(self, Self::Parameters | Self::SudoChild(_)),
        )?;
        if let Self::SudoChild(child) = self {
            // The old command matcher included the child word on the message.
            // The native registration already contains it in the handler ID.
            let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((&text, ""));
            if first.eq_ignore_ascii_case(child) {
                return Ok(rest.to_owned());
            }
        }
        Ok(text)
    }
}

#[pyfunction]
fn completed(_acknowledgement: &Bound<'_, PyAny>) {}

#[pyclass]
struct Binding {
    bridge: Py<PyAny>,
    glue: Py<PyAny>,
    finish: Py<PyAny>,
    method: &'static str,
    arguments: Arguments,
}

impl Binding {
    fn invoke<'py>(&self, message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = message.py();
        let params = PyDict::new(py);
        if matches!(self.arguments, Arguments::AptChild) {
            // A historical child command always read parameter[1:], even if
            // the importing plugin called it directly with a different first word.
            let parts = plugin::parameters(message)?;
            let tail = parts.get(1..).unwrap_or_default();
            params.set_item("arguments", tail.join(" "))?;
            params.set_item("parameters", tail)?;
            params.set_item("has_child", !parts.is_empty())?;
        } else {
            params.set_item("arguments", self.arguments.read(message)?)?;
        }
        let pending = self
            .bridge
            .bind(py)
            .getattr("wire")?
            .call_method1("framework", ("command", self.method, params))?;
        // The parent has already delivered any Telegram actions. Its receipt
        // is transport metadata, never an SDK message or a plugin return value.
        self.glue
            .bind(py)
            .call_method1("then", (pending, self.finish.bind(py)))
    }
}

#[pymethods]
impl Binding {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.bridge)?;
        visit.call(&self.glue)?;
        visit.call(&self.finish)
    }

    fn message<'py>(&self, message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.invoke(message)
    }

    fn context<'py>(&self, context: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.invoke(context)
    }

    fn client_message<'py>(
        &self,
        client: &Bound<'py, PyAny>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = client;
        self.invoke(message)
    }

    fn bot_message<'py>(
        &self,
        bot: &Bound<'py, PyAny>,
        message: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = bot;
        self.invoke(message)
    }

    fn bot_context<'py>(
        &self,
        bot: &Bound<'py, PyAny>,
        context: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = bot;
        self.invoke(context)
    }
}

impl Shape {
    fn callback<'py>(
        self,
        binding: &Bound<'py, Binding>,
        glue: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let method = match self {
            Message => "message",
            Context => "context",
            ClientMessage => "client_message",
            BotMessage => "bot_message",
            BotContext => "bot_context",
        };
        glue.call_method1("coroutine", (binding.getattr(method)?,))
    }
}

fn view<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    leaf: &str,
) -> PyResult<Bound<'py, PyModule>> {
    let path = format!("pagermaid.modules.{leaf}");
    if let Some(module) = modules.get_item(&path)? {
        return Ok(module.downcast_into()?);
    }
    let module = new_module(py, &path)?;
    insert_module(modules, &module)?;
    Ok(module)
}

pub(crate) fn install(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    bridge: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
    let scope = views::scope(py, modules)?;
    let done = wrap_pyfunction!(completed, py)?.into_any();
    let refresh = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(plugin::refresh_local, py)?,
            item(modules, "pagermaid.common.plugin")?.getattr("plugin_manager")?,
        ),
    )?;
    // The file helpers are shared. The two SDKs need distinct command scopes
    // and per-plugin CommandHandler caches on their own module objects.
    let backup_path = "pagermaid.modules.backup";
    let shared = item(modules, backup_path)?;
    let backup = new_module(py, backup_path)?;
    crate::export(
        &backup,
        &shared,
        &["make_tar_gz", "un_tar_gz", "pgm_backup_zip_name"],
    )?;
    insert_module(modules, &backup)?;
    for &(leaf, entries) in COMMANDS {
        let module = view(py, modules, leaf)?;
        let callbacks = PyDict::new(py);
        for spec in entries {
            let binding = Bound::new(
                py,
                Binding {
                    bridge: bridge.clone().unbind(),
                    glue: glue.clone().unbind(),
                    finish: if matches!(
                        spec.method,
                        "apt.install" | "apt.remove" | "apt.update" | "apt.enable" | "apt.disable"
                    ) {
                        refresh.clone()
                    } else {
                        done.clone()
                    }
                    .unbind(),
                    method: spec.method,
                    arguments: spec.arguments,
                },
            )?;
            let direct =
                (if modify { spec.modify } else { spec.pyro }).callback(&binding, &glue)?;
            direct.setattr("__module__", module.name()?)?;
            direct.setattr("__name__", spec.name)?;
            direct.setattr("__qualname__", spec.name)?;
            let handler =
                (if modify { Context } else { ClientMessage }).callback(&binding, &glue)?;
            handler.setattr("__name__", "handler")?;
            direct.setattr("handler", handler)?;
            callbacks.set_item(spec.name, (&direct, (!spec.child).then_some(spec.method)))?;
        }
        views::install(&module, &scope, &callbacks)?;
    }
    update::install(py, modules, bridge, &glue, &scope)?;
    system::install(py, modules, &glue, modify)?;
    plugin::install_helpers(py, modules, &glue, modify)?;
    helpers::install(py, modules, &glue, modify)?;
    guards::install(py, modules, &glue, modify)?;
    profile_status::install(py, modules, &glue, modify)
}
