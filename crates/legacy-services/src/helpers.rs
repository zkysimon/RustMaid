use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use pyo3::{
    exceptions::{PyFileNotFoundError, PyModuleNotFoundError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyModule, PyTuple},
};

use crate::{export, insert_module, item, new_module};

#[pyfunction(pass_module)]
fn lang<'py>(
    module: &Bound<'py, PyModule>,
    text: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let cfg = module.getattr("Config")?;
    let selected = cfg.getattr("lang_dict")?.downcast_into::<PyDict>()?;
    if let Some(value) = selected.get_item(text)? {
        return Ok(value);
    }
    cfg.getattr("lang_default_dict")?
        .call_method1("get", (text, text))
}

#[pyfunction(pass_module, signature=(command, disallow_alias=false))]
fn alias_command<'py>(
    module: &Bound<'py, PyModule>,
    command: Bound<'py, PyAny>,
    disallow_alias: bool,
) -> PyResult<Bound<'py, PyAny>> {
    if disallow_alias {
        return Ok(command);
    }
    module
        .getattr("Config")?
        .getattr("alias_dict")?
        .call_method1("get", (&command, &command))
}

#[pyfunction]
fn safe_remove(py: Python<'_>, name: &Bound<'_, PyAny>) -> PyResult<()> {
    match py.import("os")?.call_method1("remove", (name,)) {
        Ok(_) => Ok(()),
        Err(err) if err.is_instance_of::<PyFileNotFoundError>(py) => Ok(()),
        Err(err) => Err(err),
    }
}

#[pyfunction(pass_module)]
fn clear_emojis<'py>(module: &Bound<'py, PyModule>, target: &str) -> PyResult<Bound<'py, PyAny>> {
    let expression = if let Ok(value) = module.getattr("_emoji_pattern") {
        value
    } else {
        let py = module.py();
        let re = py.import("re")?;
        let escape = re.getattr("escape")?;
        let keys = include_str!("../../../pagermaid/_legacy_emoji.txt")
            .lines()
            .skip_while(|line| !line.is_empty())
            .skip(1);
        let alternatives: Vec<String> = keys
            .filter(|key| !key.is_empty())
            .map(|key| escape.call1((key,))?.extract())
            .collect::<PyResult<_>>()?;
        let pattern = re.call_method1("compile", (alternatives.join("|"),))?;
        module.setattr("_emoji_pattern", &pattern)?;
        pattern
    };
    expression.call_method1("sub", ("", target))
}

#[pyfunction(signature=(package, version="", alias=""))]
fn pip_install(py: Python<'_>, package: &str, version: &str, alias: &str) -> PyResult<bool> {
    // Legacy image plugins install the Pillow distribution and import it as PIL.
    let module = match alias {
        "" if package.eq_ignore_ascii_case("pillow") => "PIL",
        "" => package,
        name => name,
    };
    let util = py.import("importlib.util")?;
    let available = || match util.call_method1("find_spec", (module,)) {
        Ok(result) => Ok(!result.is_none()),
        Err(err) if err.is_instance_of::<PyModuleNotFoundError>(py) => Ok(false),
        Err(err) => Err(err),
    };
    if available()? {
        return Ok(true);
    }
    if package.trim().is_empty() || package.starts_with('-') {
        return Err(PyValueError::new_err("expected a distribution name"));
    }
    let args = PyList::new(py, ["--".to_owned(), format!("{package}{version}")])?;
    if crate::packages::install_package(py, &args, None)? != 0 {
        return Ok(false);
    }
    py.import("importlib")?.call_method0("invalidate_caches")?;
    available()
}

#[pyfunction(pass_module, signature=(command, pass_error=true))]
fn execute<'py>(
    module: &Bound<'py, PyModule>,
    command: &Bound<'py, PyAny>,
    pass_error: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let shell = command.is_instance_of::<pyo3::types::PyString>();
    let parts = if shell {
        PyTuple::new(py, [command])?.into_any()
    } else {
        command.clone()
    };
    let args = py
        .import("builtins")?
        .call_method1("tuple", (parts,))?
        .downcast_into::<PyTuple>()?;
    if args.is_empty() {
        return Err(PyValueError::new_err("empty command"));
    }
    let asyncio = py.import("asyncio")?;
    let kwargs = PyDict::new(py);
    let pipe = asyncio.getattr("subprocess")?.getattr("PIPE")?;
    for stream in ["stdout", "stderr", "stdin"] {
        kwargs.set_item(stream, &pipe)?;
    }
    let method = if shell {
        "create_subprocess_shell"
    } else {
        "create_subprocess_exec"
    };
    let pending = asyncio.call_method(method, args, Some(&kwargs))?;
    let glue = module.getattr("_async")?;
    let communicate = py
        .import("operator")?
        .call_method1("methodcaller", ("communicate",))?;
    let output = glue.call_method1("then", (pending, communicate))?;
    let decode = py
        .import("functools")?
        .call_method1("partial", (module.getattr("_decode")?, pass_error))?;
    glue.call_method1("then", (output, decode))
}

#[pyfunction(name = "_decode")]
fn decode(pass_error: bool, output: &Bound<'_, PyAny>) -> PyResult<String> {
    let count = if pass_error { 2 } else { 1 };
    let decode_all = |encoding: &str| -> PyResult<String> {
        let mut text = String::new();
        for i in 0..count {
            let stream = output
                .get_item(i)?
                .call_method1("decode", (encoding,))?
                .call_method0("strip")?;
            text.push_str(stream.extract::<&str>()?);
        }
        Ok(text)
    };
    match decode_all("utf-8") {
        Err(err) if err.is_instance_of::<pyo3::exceptions::PyUnicodeDecodeError>(output.py()) => {
            decode_all("gbk")
        }
        result => result,
    }
}

#[pyfunction(pass_module, name = "__list_plugins")]
fn list_plugins(module: &Bound<'_, PyModule>) -> PyResult<Vec<String>> {
    let path: PathBuf = module.getattr("_plugins")?.extract()?;
    let mut names = Vec::new();
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(names),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let name = if path.is_dir() && path.join("__init__.py").is_file() {
            path.file_name()
        } else if path.extension().is_some_and(|ext| ext == "py") && path.is_file() {
            path.file_stem()
        } else {
            None
        };
        if let Some(name) = name
            .and_then(|n| n.to_str())
            .filter(|n| !n.starts_with(['.', '_']) && !n.contains('.'))
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[pyfunction]
fn reloaded(_receipt: &Bound<'_, PyAny>) {}

#[pyfunction(pass_module)]
fn load_all<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("_runtime")?.call_method0("load_all")
}

#[pyfunction(pass_module)]
fn reload_all<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    if let Some(runtime) = module.dict().get_item("_runtime")? {
        if runtime.getattr("in_lifecycle")?.is_truthy()? {
            return Ok(module.py().None().into_bound(module.py()));
        }
    }
    let bridge = module.getattr("_bridge")?;
    if bridge.hasattr("reload_all")? {
        return bridge.call_method0("reload_all");
    }
    let py = module.py();
    if !bridge.hasattr("wire")? {
        return Err(pyo3::exceptions::PyRuntimeError::new_err(
            "reload needs the worker's active host dispatch",
        ));
    }
    let params = PyDict::new(py);
    params.set_item("notify", false)?;
    let pending = bridge
        .getattr("wire")?
        .call_method1("framework", ("command", "reload", params))?;
    module
        .getattr("_async")?
        .call_method1("then", (pending, wrap_pyfunction!(reloaded, py)?))
}

pub(crate) fn asynchronous(module: &Bound<'_, PyModule>, name: &str) -> PyResult<()> {
    let wrapper = module
        .getattr("_async")?
        .call_method1("coroutine", (module.getattr(name)?,))?;
    module.setattr(name, wrapper)
}

pub(crate) fn shared<'py>(
    py: Python<'py>,
    sqlite: &Bound<'py, PyModule>,
    config: &Bound<'py, PyModule>,
    logs: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Vec<Bound<'py, PyModule>>> {
    let settings = new_module(py, "pagermaid.utils._config_utils")?;
    settings.setattr("Config", config.getattr("Config")?)?;
    settings.add_function(wrap_pyfunction!(lang, &settings)?)?;
    settings.add_function(wrap_pyfunction!(alias_command, &settings)?)?;
    let path = new_module(py, "pagermaid.utils._path")?;
    path.add_function(wrap_pyfunction!(safe_remove, &path)?)?;
    let sub = crate::subscriptions::module(py, glue, &sqlite.getattr("sqlite")?)?;
    let sessions = crate::session_files::module(
        py,
        &config.getattr("DATA_PATH")?,
        &config.getattr("Config")?,
        &path.getattr("safe_remove")?,
        glue,
    )?;
    let process = new_module(py, "pagermaid.utils._eval")?;
    process.setattr("_async", glue)?;
    process.add_function(wrap_pyfunction!(decode, &process)?)?;
    process.add_function(wrap_pyfunction!(execute, &process)?)?;
    asynchronous(&process, "execute")?;
    process.add_function(wrap_pyfunction!(pip_install, &process)?)?;
    let logger = new_module(py, "pagermaid.utils._log")?;
    logger.setattr("logs", logs)?;
    let emoji = new_module(py, "pagermaid._legacy")?;
    emoji.add_function(wrap_pyfunction!(clear_emojis, &emoji)?)?;

    for (module, names) in [
        (&settings, &["lang", "alias_command"][..]),
        (&path, &["safe_remove"]),
        (&process, &["pip_install"]),
        (&emoji, &["clear_emojis"]),
    ] {
        crate::function_exports(module, glue, names)?;
    }
    Ok(vec![
        settings,
        sessions,
        path,
        sub,
        process,
        logger,
        emoji,
        crate::cache::module(py, glue)?,
        crate::packages::module(py, glue)?,
    ])
}

pub(crate) fn add_views<'py>(
    py: Python<'py>,
    root: &Path,
    modules: &Bound<'py, PyDict>,
    services: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let utils = new_module(py, "pagermaid.utils")?;
    for (name, attrs) in [
        (
            "pagermaid.utils._config_utils",
            &["lang", "alias_command"][..],
        ),
        ("pagermaid.utils._eval", &["pip_install", "execute"][..]),
        (
            "pagermaid.utils._package",
            &[
                "package_install_command",
                "package_install_shell_command",
                "install_package",
            ][..],
        ),
        ("pagermaid.utils._path", &["safe_remove"][..]),
        ("pagermaid._legacy", &["clear_emojis"][..]),
        ("pagermaid.utils._sub", &["Sub"][..]),
        (
            "pagermaid.utils._session_manager",
            &["SessionConvert", "SessionFileManager", "TDSession"][..],
        ),
    ] {
        export(&utils, &item(modules, name)?, attrs)?;
    }
    export(&utils, services, &["client", "logs"])?;
    utils.setattr("Message", message)?;
    utils.setattr(
        "Config",
        item(modules, "pagermaid.config")?.getattr("Config")?,
    )?;
    let legacy = new_module(py, "pagermaid.single_utils")?;
    export(&legacy, &utils, &["safe_remove", "Message"])?;
    legacy.setattr("sqlite", services.getattr("sqlite")?)?;
    let sub = new_module(py, "pagermaid.sub_utils")?;
    sub.setattr("Sub", utils.getattr("Sub")?)?;
    let all = new_module(py, "pagermaid.modules")?;
    export(&all, &utils, &["lang", "logs"])?;
    all.setattr("_plugins", root.join("plugins"))?;
    all.add_function(wrap_pyfunction!(list_plugins, &all)?)?;
    crate::function_exports(
        &all,
        &item(modules, "pagermaid.static")?.getattr("_async")?,
        &["__list_plugins"],
    )?;
    all.setattr("plugin_list", list_plugins(&all)?)?;
    let reload = new_module(py, "pagermaid.common.reload")?;
    reload.setattr("_bridge", item(modules, "pagermaid")?.getattr("_bridge")?)?;
    reload.setattr(
        "_async",
        item(modules, "pagermaid.static")?.getattr("_async")?,
    )?;
    reload.add_function(wrap_pyfunction!(load_all, &reload)?)?;
    asynchronous(&reload, "load_all")?;
    reload.add_function(wrap_pyfunction!(reload_all, &reload)?)?;
    asynchronous(&reload, "reload_all")?;
    for module in [&utils, &legacy, &sub, &all, &reload] {
        insert_module(modules, module)?;
    }
    crate::messaging::add(py, modules, services, &utils, modify)
}
