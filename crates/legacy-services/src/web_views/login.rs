//! Legacy login initialization for the account already owned by the Rust parent.
//! The merged Python package forwarded both plugin dialects to this Pyrogram module.
use pyo3::{
    exceptions::{PyBaseException, PyRuntimeError, PySystemExit},
    prelude::*,
    types::{PyDict, PyModule, PyString},
};

use crate::{
    class, export, insert_module, item, new_module,
    sdk_types::{constructor, method},
};

const MODULE: &str = "pagermaid.web.api.web_login";

#[pyfunction(pass_module)]
fn get_web_login<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("web_login_html")
}

#[pyfunction(name = "__init__", text_signature = "(self)")]
fn new_login(instance: &Bound<'_, PyAny>) -> PyResult<()> {
    instance.setattr("is_authorized", false)?;
    instance.setattr("need_password", false)?;
    instance.setattr("password_hint", "")?;
    instance.setattr(
        "_lock",
        instance.py().import("asyncio")?.call_method0("Lock")?,
    )
}

#[pyfunction(pass_module)]
fn has_login(module: &Bound<'_, PyModule>) -> PyResult<bool> {
    Ok(!module.getattr("bot")?.getattr("me")?.is_none())
}

#[pyfunction]
fn discard(_value: &Bound<'_, PyAny>) {}

fn discard_after<'py>(
    module: &Bound<'py, PyModule>,
    pending: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    module.call_method1("_then", (pending, wrap_pyfunction!(discard, module)?))
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn connect<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let bot = module.getattr("bot")?;
    if bot.getattr("is_connected")?.is_truthy()? {
        return Ok(py.None().into_bound(py));
    }
    let assign = py.import("functools")?.call_method1(
        "partial",
        (
            py.import("builtins")?.getattr("setattr")?,
            instance,
            "is_authorized",
        ),
    )?;
    module.call_method1("_then", (bot.call_method0("connect")?, assign))
}

#[pyfunction(pass_module)]
fn initialize<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let bot = module.getattr("bot")?;
    if bot.getattr("is_connected")?.is_truthy()? && !bot.getattr("is_initialized")?.is_truthy()? {
        return discard_after(module, bot.call_method0("initialize")?);
    }
    Ok(module.py().None().into_bound(module.py()))
}

#[pyfunction(pass_module)]
fn loaded(module: &Bound<'_, PyModule>, _value: &Bound<'_, PyAny>) -> PyResult<()> {
    module
        .getattr("logs")?
        .call_method1("info", (module.call_method1("lang", ("start",))?,))?;
    Ok(())
}

#[pyfunction(pass_module)]
fn init_bot<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let me = module.getattr("bot")?.getattr("me")?;
    let label = module.call_method1("lang", ("save_id",))?;
    let first_name = me.getattr("first_name")?;
    let id = me.getattr("id")?;
    module
        .getattr("logs")?
        .call_method1("info", (format!("{label} {first_name}({id})"),))?;
    module.call_method1(
        "_then",
        (
            module.call_method0("load_all")?,
            wrap_pyfunction!(loaded, module)?,
        ),
    )
}

// These continuations run on the caller's asyncio task. Holding the lock across
// all SDK calls and plugin hooks lets a queued caller retry a failed initialization.
#[pyclass]
struct LoginCall {
    module: Py<PyModule>,
    login: Py<PyAny>,
}

impl LoginCall {
    fn bind<'py>(
        module: &Bound<'py, PyModule>,
        instance: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, Self>> {
        Bound::new(
            module.py(),
            Self {
                module: module.clone().unbind(),
                login: instance.clone().unbind(),
            },
        )
    }
}

#[pymethods]
impl LoginCall {
    fn start_if_needed<'py>(
        &self,
        py: Python<'py>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let login = self.login.bind(py);
        if login.call_method0("has_login")?.is_truthy()? {
            return Ok(py.None().into_bound(py));
        }
        discard_after(self.module.bind(py), login.call_method0("_start_session")?)
    }

    fn connected<'py>(
        slf: &Bound<'py, Self>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let call = slf.borrow();
        if !call.login.bind(py).getattr("is_authorized")?.is_truthy()? {
            return Ok(py.None().into_bound(py));
        }
        // As in the reference, connect errors precede rollback. From fetch
        // through plugin startup, cancellation and bot-account exit also roll back.
        let kwargs = PyDict::new(py);
        kwargs.set_item("exceptions", py.get_type::<PyBaseException>())?;
        call.module.bind(py).call_method(
            "_then",
            (py.None(), slf.getattr("fetch")?, slf.getattr("rollback")?),
            Some(&kwargs),
        )
    }

    fn fetch<'py>(
        slf: &Bound<'py, Self>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let call = slf.borrow();
        let module = call.module.bind(py);
        let bot = module.getattr("bot")?;
        let then = module.getattr("_then")?;
        let mut pending = bot.getattr("storage")?.call_method0("is_bot")?;
        for next in [
            "takeout",
            "get_state",
            "get_me",
            "initialize_user",
            "load_plugins",
        ] {
            pending = then.call1((pending, slf.getattr(next)?))?;
        }
        discard_after(module, pending)
    }

    fn takeout<'py>(
        slf: &Bound<'py, Self>,
        stored_bot: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let call = slf.borrow();
        let module = call.module.bind(py);
        let bot = module.getattr("bot")?;
        if stored_bot.is_truthy()? || !bot.getattr("takeout")?.is_truthy()? {
            return Ok(py.None().into_bound(py));
        }
        let pending = bot.call_method1("invoke", (module.call_method0("InitTakeoutSession")?,))?;
        module.call_method1("_then", (pending, slf.getattr("set_takeout_id")?))
    }

    fn set_takeout_id(&self, py: Python<'_>, takeout: &Bound<'_, PyAny>) -> PyResult<()> {
        self.module
            .bind(py)
            .getattr("bot")?
            .setattr("takeout_id", takeout.getattr("id")?)
    }

    fn get_state<'py>(
        &self,
        py: Python<'py>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let module = self.module.bind(py);
        module
            .getattr("bot")?
            .call_method1("invoke", (module.call_method0("GetState")?,))
    }

    fn get_me<'py>(
        &self,
        py: Python<'py>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.module.bind(py).getattr("bot")?.call_method0("get_me")
    }

    fn initialize_user<'py>(
        &self,
        py: Python<'py>,
        user: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.module.bind(py).getattr("bot")?.setattr("me", user)?;
        if user.getattr("is_bot")?.is_truthy()? {
            return Err(PySystemExit::new_err(0));
        }
        self.login.bind(py).call_method0("initialize")
    }

    fn load_plugins<'py>(
        &self,
        py: Python<'py>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.login.bind(py).call_method0("init_bot")
    }

    fn rollback(&self, py: Python<'_>, error: &Bound<'_, PyAny>) -> PyResult<()> {
        let module = self.module.bind(py);
        if error.is_instance(&module.getattr("Unauthorized")?)? {
            self.login.bind(py).setattr("is_authorized", false)?;
        }
        module.getattr("bot")?.setattr("me", py.None())?;
        Err(PyErr::from_value(error.clone()))
    }

    fn finished<'py>(
        &self,
        py: Python<'py>,
        _value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let login = self.login.bind(py);
        if !login.call_method0("has_login")?.is_truthy()? {
            return Err(PyRuntimeError::new_err(
                "Telegram session is not authorized",
            ));
        }
        login.setattr("need_password", false)?;
        login.setattr("password_hint", "")?;
        let reply = PyDict::new(py);
        reply.set_item("status", 0)?;
        reply.set_item("msg", "登录成功")?;
        Ok(reply)
    }
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn init<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let call = LoginCall::bind(module, instance)?;
    let options = PyDict::new(py);
    options.set_item("context", instance.getattr("_lock")?)?;
    module.call_method(
        "_then",
        (py.None(), call.getattr("start_if_needed")?),
        Some(&options),
    )
}

#[pyfunction(
    pass_module,
    name = "_start_session",
    text_signature = "($module, self)"
)]
fn start_session<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let call = LoginCall::bind(module, instance)?;
    module.call_method1(
        "_then",
        (
            instance.call_method0("connect")?,
            call.getattr("connected")?,
        ),
    )
}

#[pyfunction(pass_module, name = "_finish", text_signature = "($module, self)")]
fn finish<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    instance.setattr("is_authorized", true)?;
    let call = LoginCall::bind(module, instance)?;
    module.call_method1(
        "_then",
        (
            instance.call_method0("_start_session")?,
            call.getattr("finished")?,
        ),
    )
}

#[pyfunction(name = "_password_required", text_signature = "(self, error, retry)")]
fn password_required<'py>(
    instance: &Bound<'py, PyAny>,
    error: &Bound<'py, PyAny>,
    retry: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyDict>> {
    let py = instance.py();
    instance.setattr("need_password", true)?;
    let hint = error.getattr("hint")?;
    let hint = if hint.is_truthy()? {
        hint
    } else {
        PyString::new(py, "").into_any()
    };
    let retry = retry.is_truthy()?;
    if !retry {
        instance.setattr("password_hint", &hint)?;
    }
    let reply = PyDict::new(py);
    reply.set_item("status", 2)?;
    reply.set_item(
        "msg",
        if retry {
            "密码错误"
        } else {
            "需要密码"
        },
    )?;
    reply.set_item("content", hint)?;
    Ok(reply)
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<()> {
    // Keep the module, class and singleton together even when the first
    // plugin imported in a worker is a Modify plugin.
    if let Some(module) = shared.get_item(MODULE)? {
        return modules.set_item(MODULE, module);
    }
    let py = modules.py();
    let module = new_module(py, MODULE)?;
    module.setattr("bot", bridge.getattr("pyro")?)?;
    export(
        &module,
        &item(modules, "pagermaid.utils")?,
        &["lang", "logs"],
    )?;
    export(
        &module,
        &item(modules, "pagermaid.common.reload")?,
        &["load_all"],
    )?;
    module.setattr(
        "Unauthorized",
        py.import("pyrogram.errors")?.getattr("Unauthorized")?,
    )?;
    module.setattr(
        "GetState",
        py.import("pyrogram.raw.functions.updates")?
            .getattr("GetState")?,
    )?;
    module.setattr(
        "InitTakeoutSession",
        py.import("pyrogram.raw.functions.account")?
            .getattr("InitTakeoutSession")?,
    )?;
    module.setattr("_then", glue.getattr("then")?)?;

    // Both dialects share this module and its import-time copy of the page.
    let html = item(modules, "pagermaid.web.html")?;
    module.setattr("web_login_html", html.call_method0("get_web_login_html")?)?;
    module.setattr(
        "get_web_login",
        glue.call_method1("coroutine", (wrap_pyfunction!(get_web_login, &module)?,))?,
    )?;

    let fields = PyDict::new(py);
    fields.set_item("__module__", MODULE)?;
    fields.set_item("password", (py.get_type::<PyString>(), py.Ellipsis()))?;
    let user_model =
        py.import("pydantic")?
            .call_method("create_model", ("UserModel",), Some(&fields))?;
    module.setattr("UserModel", user_model)?;

    let attrs = PyDict::new(py);
    attrs.set_item("__module__", MODULE)?;
    let qualify = |function: Bound<'py, PyAny>| -> PyResult<Bound<'py, PyAny>> {
        let name = function.getattr("__name__")?;
        function.setattr("__qualname__", format!("WebLogin.{name}"))?;
        Ok(function)
    };
    attrs.set_item(
        "__init__",
        qualify(constructor(glue, &wrap_pyfunction!(new_login, &module)?)?)?,
    )?;
    for (func, asynchronous) in [
        (wrap_pyfunction!(connect, &module)?, true),
        (wrap_pyfunction!(init, &module)?, true),
        (wrap_pyfunction!(start_session, &module)?, true),
        (wrap_pyfunction!(finish, &module)?, true),
        (wrap_pyfunction!(password_required, &module)?, false),
    ] {
        let callable = qualify(method(glue, &func, asynchronous)?)?;
        attrs.set_item(func.getattr("__name__")?, callable)?;
    }
    let builtins = py.import("builtins")?;
    for (func, adapter) in [
        (wrap_pyfunction!(has_login, &module)?, "function_adapter"),
        (wrap_pyfunction!(initialize, &module)?, "coroutine"),
        (wrap_pyfunction!(init_bot, &module)?, "coroutine"),
    ] {
        let callable = qualify(glue.call_method1(adapter, (&func,))?)?;
        attrs.set_item(
            func.getattr("__name__")?,
            builtins.call_method1("staticmethod", (callable,))?,
        )?;
    }
    let login_type = class(py, "WebLogin", &builtins.getattr("object")?, &attrs)?;
    module.setattr("web_login", login_type.call0()?)?;
    module.setattr("WebLogin", login_type)?;
    insert_module(modules, &module)?;
    shared.set_item(MODULE, module)
}
