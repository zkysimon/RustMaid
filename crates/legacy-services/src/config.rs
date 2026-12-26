use std::{fs, io::ErrorKind, path::Path};

use pyo3::{
    exceptions::{PyFileNotFoundError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyModule},
};

use crate::{class, item, new_module};

const TEMPLATE: &str = include_str!("../../../config.gen.yml");
const DEFAULT_ID: i64 = 21724;
const DEFAULT_HASH: &str = "3e0cb5efcd52300aec5994fdfc5bdc16";

fn mapping<'py>(py: Python<'py>, source: &str, name: &str) -> PyResult<Bound<'py, PyDict>> {
    let value = py.import("yaml")?.call_method1("safe_load", (source,))?;
    if value.is_none() {
        return Ok(PyDict::new(py));
    }
    value
        .downcast_into()
        .map_err(|_| PyTypeError::new_err(format!("expected a YAML mapping in {name}")))
}

fn read(path: &Path) -> PyResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn catalog<'py>(py: Python<'py>, root: &Path, language: &str) -> PyResult<Bound<'py, PyDict>> {
    if language.is_empty()
        || !language
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(PyFileNotFoundError::new_err(
            "invalid language catalog name",
        ));
    }
    let file = root
        .join("languages/built-in")
        .join(format!("{language}.yml"));
    if let Some(text) = read(&file)? {
        return mapping(py, &text, language);
    }
    if language == "custom" {
        if let Some(text) = read(&root.join("languages/custom.yml"))? {
            return mapping(py, &text, language);
        }
    }
    let defaults = match language {
        "en" => include_str!("../../../languages/built-in/en.yml"),
        "zh-cn" => include_str!("../../../languages/built-in/zh-cn.yml"),
        "zh-tw" => include_str!("../../../languages/built-in/zh-tw.yml"),
        "ja" => include_str!("../../../languages/built-in/ja.yml"),
        _ => return Err(PyFileNotFoundError::new_err(file)),
    };
    mapping(py, defaults, language)
}

#[pyfunction(signature = (val, default=false))]
fn strtobool(val: &Bound<'_, PyAny>, default: bool) -> PyResult<bool> {
    Ok(match val.str()?.to_str()?.to_ascii_lowercase().as_str() {
        "y" | "yes" | "t" | "true" | "on" | "1" => true,
        "n" | "no" | "f" | "false" | "off" | "0" => false,
        _ => default,
    })
}

#[pyfunction(pass_module)]
fn merge_config<'py>(
    module: &Bound<'py, PyModule>,
    other: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    module.getattr("config")?.call_method1("update", (other,))?;
    Ok(module.clone())
}

fn historical_mapping(module: &Bound<'_, PyModule>) -> PyResult<()> {
    // The historical package exported both Config and config["key"]. Bind
    // these methods to this instance's actual YAML dictionary.
    let py = module.py();
    let methods = PyDict::new(py);
    let attrgetter = py.import("operator")?.getattr("attrgetter")?;
    let property = py.import("builtins")?.getattr("property")?;
    for name in [
        "__getitem__",
        "__setitem__",
        "__delitem__",
        "__contains__",
        "__iter__",
        "__len__",
        "__reversed__",
        "__or__",
        "__ror__",
        "get",
        "items",
        "keys",
        "values",
        "copy",
        "clear",
        "pop",
        "popitem",
        "setdefault",
        "update",
        "fromkeys",
    ] {
        let target = attrgetter.call1((format!("config.{name}"),))?;
        methods.set_item(name, property.call1((target,))?)?;
    }
    methods.set_item("__ior__", wrap_pyfunction!(merge_config, module)?)?;
    let ty = class(
        py,
        "ConfigModule",
        py.get_type::<PyModule>().as_any(),
        &methods,
    )?;
    py.import("collections.abc")?
        .getattr("MutableMapping")?
        .call_method1("register", (&ty,))?;
    module.setattr("__class__", ty)
}

fn settings<'py>(
    py: Python<'py>,
    root: &Path,
    raw: &Bound<'py, PyDict>,
    defaults: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let effective = defaults.copy()?;
    // Historical SDK attributes stay available without exposing unused options in new instances.
    for (key, value) in [
        ("application_region", "China"),
        ("application_tts", "zh-CN"),
        ("start_form", "%m/%d %H:%M"),
        ("http_addr", ""),
        ("http_port", ""),
    ] {
        effective.call_method1("setdefault", (key, value))?;
    }
    effective.call_method1("update", (raw,))?;
    let env = py.import("os")?.getattr("environ")?;
    let values = PyDict::new(py);
    let builtins = py.import("builtins")?;
    let option = |env_name: &str, key: &str| {
        env.call_method1("get", (env_name, effective.call_method1("get", (key,))?))
    };
    values.set_item("DEFAULT_API_ID", DEFAULT_ID)?;
    values.set_item("DEFAULT_API_HASH", DEFAULT_HASH)?;
    let id = env.call_method1("get", ("API_ID", raw.call_method1("get", ("api_id",))?))?;
    let id = builtins.call_method1("int", (id,));
    let hash = env.call_method1("get", ("API_HASH", raw.call_method1("get", ("api_hash",))?))?;
    if let Ok(id) = id {
        if hash.is_truthy()? {
            values.set_item("API_ID", id)?;
            values.set_item("API_HASH", hash)?;
        }
    }
    if !values.contains("API_ID")? {
        values.set_item("API_ID", DEFAULT_ID)?;
        values.set_item("API_HASH", DEFAULT_HASH)?;
    }
    values.set_item(
        "STRING_SESSION",
        env.call_method1("get", ("STRING_SESSION",))?,
    )?;
    for (attr, key, var, fallback) in [
        ("DEBUG", "debug", "PGM_DEBUG", false),
        ("QRCODE_LOGIN", "qrcode_login", "QRCODE_LOGIN", false),
        ("WEB_LOGIN", "web_login", "WEB_LOGIN", false),
        ("LOG", "log", "PGM_LOG", false),
        ("IPV6", "ipv6", "PGM_IPV6", false),
        ("SILENT", "silent", "PGM_PGM_SILENT", true),
        ("USE_PB", "use_pb", "PGM_USE_PB", true),
    ] {
        values.set_item(attr, strtobool(&option(var, key)?, fallback)?)?;
    }
    for (attr, key, var) in [
        ("LANGUAGE", "application_language", "PGM_LANGUAGE"),
        ("REGION", "application_region", "PGM_REGION"),
        ("TIME_ZONE", "timezone", "PGM_TIME_ZONE"),
        ("TTS", "application_tts", "PGM_TTS"),
        ("TIME_FORM", "time_form", "PGM_TIME_FORM"),
        ("DATE_FORM", "date_form", "PGM_DATE_FORM"),
        ("START_FORM", "start_form", "PGM_START_FORM"),
        ("PROXY_ADDRESS", "proxy_addr", "PGM_PROXY_ADDRESS"),
        ("PROXY_PORT", "proxy_port", "PGM_PROXY_PORT"),
        ("PROXY_HTTP_ADDRESS", "http_addr", "PGM_PROXY_HTTP_ADDRESS"),
        ("PROXY_HTTP_PORT", "http_port", "PGM_PROXY_HTTP_PORT"),
        ("GIT_SOURCE", "git_source", "PGM_GIT_SOURCE"),
    ] {
        values.set_item(attr, option(var, key)?)?;
    }
    let log_id = option("PGM_LOG_ID", "log_chatid")?;
    if !log_id.is_truthy()? {
        values.set_item("LOG_ID", "me")?;
    } else if let Ok(id) = log_id.str()?.to_str()?.trim().parse::<i64>() {
        values.set_item("LOG_ID", id)?;
    } else {
        values.set_item("LOG_ID", log_id)?;
    }
    values.set_item("ALLOW_ANALYTIC", false)?;
    values.set_item("ERROR_REPORT", false)?;
    values.set_item("MIXPANEL_API", "")?;
    values.set_item("SENTRY_API", "")?;
    values.set_item("PROXY", py.None())?;
    for (scheme, host_key, port_key) in [
        ("socks5", "PROXY_ADDRESS", "PROXY_PORT"),
        ("http", "PROXY_HTTP_ADDRESS", "PROXY_HTTP_PORT"),
    ] {
        let host = item(&values, host_key)?;
        let port = item(&values, port_key)?;
        if host.is_truthy()? && port.is_truthy()? {
            let proxy = PyDict::new(py);
            proxy.set_item("scheme", scheme)?;
            proxy.set_item("hostname", host)?;
            proxy.set_item("port", builtins.call_method1("int", (port,))?)?;
            values.set_item("PROXY", proxy)?;
            break;
        }
    }

    let web = effective
        .get_item("web_interface")?
        .filter(|v| !v.is_none())
        .unwrap_or_else(|| PyDict::new(py).into_any())
        .downcast_into::<PyDict>()?;
    values.set_item("web_interface", &web)?;
    for (attr, key, default) in [
        ("WEB_ENABLE", "enable", "False"),
        ("WEB_HOST", "host", "127.0.0.1"),
        ("WEB_SECRET_KEY", "secret_key", "secret_key"),
        ("WEB_PORT", "port", "3333"),
    ] {
        let val = env.call_method1("get", (attr, web.call_method1("get", (key, default))?))?;
        match attr {
            "WEB_ENABLE" => values.set_item(attr, strtobool(&val, false)?)?,
            "WEB_PORT" => values.set_item(attr, builtins.call_method1("int", (val,))?)?,
            _ => values.set_item(attr, val)?,
        }
    }
    let secure = env.call_method1(
        "get",
        (
            "WEB_SECURE_COOKIES",
            web.call_method1("get", ("secure_cookies", false))?,
        ),
    )?;
    values.set_item("WEB_SECURE_COOKIES", strtobool(&secure, false)?)?;
    values.set_item(
        "WEB_ORIGINS",
        web.call_method1("get", ("origins", PyList::new(py, ["*"])?))?,
    )?;
    let sources = PyDict::new(py);
    sources.set_item("pyro", "https://v2.xtaolabs.com/")?;
    sources.set_item("modify", "https://v1.xtaolabs.com/")?;
    if let Some(custom) = effective
        .get_item("plugin_sources")?
        .filter(|v| !v.is_none())
    {
        sources.call_method1("update", (custom,))?;
    }
    values.set_item("PLUGIN_SOURCES", sources)?;
    let repo = raw
        .call_method1("get", ("git_ssh", ""))?
        .str()?
        .to_str()?
        .to_ascii_lowercase();
    let repo = repo.trim_end_matches('/').trim_end_matches(".git");
    let source: String = item(&values, "GIT_SOURCE")?.extract()?;
    let rewritten = source.replace(
        "TeamPGM/PagerMaid_Plugins/",
        "TeamPGM/PagerMaid_Plugins_Pyro/",
    );
    let mut migrated = None;
    if rewritten != source && !repo.ends_with("/pagermaid-modify") {
        if repo.ends_with("/pagermaid-pyro") {
            migrated = Some(source);
            values.set_item("GIT_SOURCE", rewritten)?;
        } else {
            migrated = Some(rewritten);
        }
    }
    values.set_item("PLUGIN_MIGRATED_SOURCE", migrated)?;
    values.set_item(
        "PLUGIN_DEFAULT_DIALECT",
        if repo.ends_with("/pagermaid-modify") {
            "modify"
        } else {
            "pyro"
        },
    )?;
    values.set_item(
        "PLUGIN_DIALECTS",
        effective
            .get_item("plugin_dialects")?
            .filter(|v| !v.is_none())
            .unwrap_or_else(|| PyDict::new(py).into_any()),
    )?;

    let health = item(defaults, "health")?
        .downcast_into::<PyDict>()?
        .copy()?;
    for (key, value) in [
        ("probe_interval", 60),
        ("probe_timeout", 15),
        ("probe_failures", 3),
    ] {
        health.set_item(key, value)?;
    }
    if let Some(custom) = effective.get_item("health")?.filter(|v| !v.is_none()) {
        health.call_method1("update", (custom.downcast::<PyDict>()?,))?;
    }
    for key in [
        "watchdog_timeout",
        "shutdown_timeout",
        "callback_timeout",
        "command_timeout",
        "probe_interval",
        "probe_timeout",
        "probe_failures",
    ] {
        let raw = item(&health, key)?;
        let number: f64 = builtins.call_method1("float", (&raw,))?.extract()?;
        if raw.is_instance_of::<pyo3::types::PyBool>()
            || !number.is_finite()
            || number < 0.0
            || (key == "probe_timeout" && number == 0.0)
            || (key == "probe_failures" && (number < 1.0 || number.fract() != 0.0))
        {
            return Err(PyValueError::new_err(format!("invalid health.{key}")));
        }
        if key == "probe_failures" {
            health.set_item(key, builtins.call_method1("int", (number,))?)?;
        } else {
            health.set_item(key, number)?;
        }
    }
    values.set_item("HEALTH", health)?;

    let english = catalog(py, root, "en")?;
    let lang: String = item(&values, "LANGUAGE")?.extract()?;
    let selected = if lang == "en" {
        english.copy()?
    } else {
        catalog(py, root, &lang).or_else(|_| english.copy())?
    };
    values.set_item("lang_default_dict", english)?;
    values.set_item("lang_dict", selected)?;
    let aliases = match read(&root.join("data/alias.json"))? {
        Some(text) => py
            .import("json")?
            .call_method1("loads", (text,))
            .ok()
            .and_then(|v| v.downcast_into::<PyDict>().ok()),
        None => None,
    };
    values.set_item("alias_dict", aliases.unwrap_or_else(|| PyDict::new(py)))?;
    Ok(values)
}

/// Update the shared Config object in place so imported references remain valid.
pub fn set_language(shared: &Bound<'_, PyDict>, root: &Path, name: &str) -> PyResult<()> {
    let Some(modules) = shared.get_item("_legacy_service_modules")? else {
        return Ok(());
    };
    let module = modules.get_item("pagermaid.config")?;
    let cfg = module.getattr("Config")?;
    let py = shared.py();
    let table = catalog(py, root, name).or_else(|_| catalog(py, root, "en"))?;
    let active = cfg.getattr("lang_dict")?.downcast_into::<PyDict>()?;
    active.clear();
    active.call_method1("update", (table,))?;
    cfg.setattr("LANGUAGE", name)?;
    module
        .getattr("config")?
        .set_item("application_language", name)
}

pub(crate) fn build<'py>(py: Python<'py>, root: &Path) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.config")?;
    let file = root.join("data/config.yml");
    let defaults = mapping(py, TEMPLATE, "config.gen.yml")?;
    let text = match read(&file)? {
        Some(text) => Some(text),
        None => read(&root.join("config.yml"))?,
    };
    let raw = match text {
        Some(text) => mapping(py, &text, "config.yml")?,
        None => defaults.copy()?,
    };
    let attrs = settings(py, root, &raw, &defaults)?;
    // Older plugins also read these settings through the mapping API.
    for (key, attr) in [
        ("log_chatid", "LOG_ID"),
        ("allow_analytic", "ALLOW_ANALYTIC"),
        ("error_report", "ERROR_REPORT"),
        ("mixpanel_api", "MIXPANEL_API"),
        ("sentry_api", "SENTRY_API"),
    ] {
        if raw.contains(key)? {
            raw.set_item(key, item(&attrs, attr)?)?;
        }
    }
    attrs.set_item("__module__", "pagermaid.config")?;
    let config = class(
        py,
        "Config",
        &py.import("builtins")?.getattr("object")?,
        &attrs,
    )?;
    module.setattr("Config", config)?;
    module.setattr("config", &raw)?;
    let path = py.import("pathlib")?.getattr("Path")?;
    module.setattr("DATA_PATH", path.call1((root.join("data"),))?)?;
    module.setattr("CONFIG_PATH", path.call1((file,))?)?;
    module.add_function(wrap_pyfunction!(strtobool, &module)?)?;
    historical_mapping(&module)?;
    Ok(module)
}
