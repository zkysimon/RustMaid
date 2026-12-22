use pyo3::{
    exceptions::{PyException, PyRecursionError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyModule, PyString},
};

use super::allowed;
use crate::{class, sdk_types::method, set_annotated_init};

#[pyfunction(pass_module, name = "default", text_signature = "($module, self, obj)")]
fn serialize<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    obj: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if obj.is_instance(&module.getattr("datetime")?.getattr("datetime")?)? {
        obj.call_method1("strftime", ("%Y-%m-%dT%H:%M:%S",))
    } else {
        module
            .getattr("json")?
            .getattr("JSONEncoder")?
            .call_method1("default", (instance, obj))
    }
}

#[pyfunction(
    pass_module,
    name = "__init__",
    text_signature = "($module, self, token)"
)]
fn initialize(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    token: &Bound<'_, PyAny>,
) -> PyResult<()> {
    instance.setattr("_token", token)?;
    instance.setattr("_serializer", module.getattr("DatetimeSerializer")?)?;
    instance.setattr("_request", module.getattr("request")?)?;
    instance.setattr("api_host", "api.mixpanel.com")?;
    instance.setattr("is_people_set", false)?;
    instance.setattr(
        "_people_lock",
        module.py().import("asyncio")?.call_method0("Lock")?,
    )
}

#[pyfunction(pass_module, name = "_now")]
fn now<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("time")?.call_method0("time")
}

#[pyfunction(pass_module, name = "_make_insert_id")]
fn make_insert_id<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module
        .getattr("uuid")?
        .call_method0("uuid4")?
        .getattr("hex")
}

#[pyfunction(signature=(data, cls=None))]
fn json_dumps<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyAny>,
    cls: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let kwargs = PyDict::new(py);
    kwargs.set_item("separators", (",", ":"))?;
    kwargs.set_item("cls", cls)?;
    py.import("json")?
        .call_method("dumps", (data,), Some(&kwargs))
}

fn private_field(key: &str) -> bool {
    let label: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "session",
        "sessionstring",
        "authkey",
        "apikey",
        "apihash",
        "cookie",
        "authorization",
        "token",
        "credentials",
        "text",
        "caption",
        "content",
        "body",
        "message",
        "headers",
    ]
    .iter()
    .any(|suffix| label.ends_with(suffix))
        || matches!(
            label.as_str(),
            "msg"
                | "arguments"
                | "parameter"
                | "request"
                | "response"
                | "excinfo"
                | "traceback"
                | "sessionid"
                | "sessionkey"
                | "sessionfile"
                | "phonecodehash"
                | "authheader"
                | "pwd"
                | "payload"
                | "sessiondata"
                | "args"
                | "messageraw"
                | "otp"
                | "phonecode"
        )
}

// Unknown string properties are categorical metrics, not a channel for free
// text or opaque session blobs. Check string elements inside arrays too; the
// JSON decoder checks nested objects separately via object_pairs_hook.
fn metric_values(key: &str, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    let mut pending = vec![value.clone()];
    while let Some(value) = pending.pop() {
        if let Ok(list) = value.downcast::<PyList>() {
            pending.extend(list.iter());
        } else if let Ok(string) = value.downcast::<PyString>() {
            let text = string.to_str()?;
            let valid = match key {
                // The caller explicitly labels events; the profile hook supplies
                // the opt-in account's first name. Both may contain spaces.
                "event" | "$first_name" => {
                    text.chars().count() <= 128 && !text.chars().any(char::is_control)
                }
                _ => {
                    text.len() <= 64
                        && text.chars().all(|c| {
                            c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '+' | '@')
                        })
                }
            };
            if !valid {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

// Preserve caller-supplied metric properties and the original JSON encoding.
// Check the raw entry point too: callers can bypass track() and people_set().
#[pyfunction(pass_module)]
fn check_fields<'py>(
    module: &Bound<'py, PyModule>,
    pairs: &Bound<'py, PyList>,
) -> PyResult<Bound<'py, PyDict>> {
    let object = PyDict::new(module.py());
    for pair in pairs {
        let (key, value): (String, Bound<'py, PyAny>) = pair.extract()?;
        let private = if matches!(key.as_str(), "token" | "$token") {
            !value.eq(module.getattr("_credential")?)?
        } else {
            private_field(&key) || !metric_values(&key, &value)?
        };
        // object_pairs_hook sees all nested objects, including fields that a
        // later duplicate key could otherwise hide while the raw JSON is sent.
        if private || object.contains(&key)? {
            return Err(PyValueError::new_err(
                "private or ambiguous telemetry field",
            ));
        }
        object.set_item(key, value)?;
    }
    Ok(object)
}

fn publishable(module: &Bound<'_, PyModule>, json_message: &Bound<'_, PyAny>) -> PyResult<bool> {
    let py = module.py();
    if !json_message.is_instance_of::<PyString>() {
        return Ok(false);
    }
    match module.call_method1("_decode_record", (json_message,)) {
        Ok(data) => Ok(data.is_instance_of::<PyDict>()
            || data
                .downcast::<PyList>()
                .is_ok_and(|batch| batch.iter().all(|row| row.is_instance_of::<PyDict>()))),
        Err(err)
            if err.is_instance_of::<PyValueError>(py)
                || err.is_instance_of::<PyRecursionError>(py) =>
        {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

#[pyfunction(pass_module)]
fn request_finished(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    start: f64,
    _result: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let end = instance.call_method0("_now")?.extract::<f64>()?;
    module
        .getattr("logs")?
        .call_method1("debug", ("Mixpanel request took %s seconds", end - start))?;
    Ok(())
}

#[pyfunction(
    pass_module,
    text_signature = "($module, self, endpoint, json_message)"
)]
fn api_call<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    endpoint: &Bound<'py, PyAny>,
    json_message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let none = py.None().into_bound(py);
    if !allowed(module, instance)? {
        return Ok(none);
    }
    let path = match endpoint.extract::<&str>().ok() {
        Some("events") => "track",
        Some("people") => "engage",
        _ => return Ok(none),
    };
    if !publishable(module, json_message)? {
        return Ok(none);
    }
    let form = PyDict::new(py);
    form.set_item("data", json_message)?;
    form.set_item("verbose", 1)?;
    form.set_item("ip", 0)?;
    let options = PyDict::new(py);
    options.set_item("data", form)?;
    options.set_item("timeout", 10.0)?;
    let host = instance.getattr("api_host")?;
    let url = format!("https://{host}/{path}");
    let start = instance.call_method0("_now")?.extract::<f64>()?;
    let pending = instance
        .getattr("_request")
        .and_then(|request| request.call_method("post", (url,), Some(&options)));
    let done = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(request_finished, module)?, instance, start),
    )?;
    match pending {
        Ok(pending) => module
            .getattr("_async")?
            .call_method1("then", (pending, &done, &done)),
        Err(error) if error.is_instance_of::<PyException>(py) => done.call1((none,)),
        Err(error) => Err(error),
    }
}

fn encode<'py>(
    instance: &Bound<'py, PyAny>,
    record: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let options = PyDict::new(instance.py());
    options.set_item("cls", instance.getattr("_serializer")?)?;
    instance.call_method("json_dumps", (record,), Some(&options))
}

#[pyfunction(
    pass_module,
    text_signature = "($module, self, distinct_id, event_name, properties)"
)]
fn track<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    distinct_id: &Bound<'py, PyAny>,
    event_name: &Bound<'py, PyAny>,
    properties: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !allowed(module, instance)? {
        return Ok(py.None().into_bound(py));
    }
    let all = PyDict::new(py);
    all.set_item("token", instance.getattr("_token")?)?;
    all.set_item("distinct_id", distinct_id)?;
    all.set_item("time", instance.call_method0("_now")?)?;
    all.set_item("$insert_id", instance.call_method0("_make_insert_id")?)?;
    all.set_item("mp_lib", "python")?;
    all.set_item("$lib_version", "4.10.0")?;
    if properties.is_truthy()? {
        all.call_method1("update", (properties,))?;
    }
    let event = PyDict::new(py);
    event.set_item("event", event_name)?;
    event.set_item("properties", all)?;
    instance.call_method1("api_call", ("events", encode(instance, &event)?))
}

#[pyfunction]
fn profile_sent<'py>(
    instance: &Bound<'py, PyAny>,
    response: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    instance.setattr("is_people_set", true)?;
    Ok(response)
}

#[pyfunction(pass_module)]
fn send_profile<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    distinct_id: &Bound<'py, PyAny>,
    properties: &Bound<'py, PyAny>,
    force_update: bool,
    _locked: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !allowed(module, instance)?
        || (!force_update && instance.getattr("is_people_set")?.is_truthy()?)
    {
        return Ok(py.None().into_bound(py));
    }
    let record = PyDict::new(py);
    record.set_item("$token", instance.getattr("_token")?)?;
    record.set_item("$time", instance.call_method0("_now")?)?;
    record.set_item("$distinct_id", distinct_id)?;
    record.set_item("$set", properties)?;
    let encoded = encode(instance, &record)?;
    // A suppressed profile must leave a subsequent safe update eligible.
    if !publishable(module, &encoded)? {
        return Ok(py.None().into_bound(py));
    }
    let pending = instance.call_method1("api_call", ("people", encoded))?;
    let done = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(profile_sent, module)?, instance),
    )?;
    module
        .getattr("_async")?
        .call_method1("then", (pending, done))
}

#[pyfunction(pass_module, signature=(instance, distinct_id, properties, force_update=false), text_signature="($module, self, distinct_id, properties, force_update=False)")]
fn people_set<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
    distinct_id: &Bound<'py, PyAny>,
    properties: &Bound<'py, PyAny>,
    force_update: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if !allowed(module, instance)? {
        return Ok(py.None().into_bound(py));
    }
    let write = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(send_profile, module)?,
            instance,
            distinct_id,
            properties,
            force_update,
        ),
    )?;
    let options = PyDict::new(py);
    options.set_item("context", instance.getattr("_people_lock")?)?;
    module
        .getattr("_async")?
        .call_method("then", (py.None(), write), Some(&options))
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let glue = module.getattr("_async")?;
    let decode = PyDict::new(py);
    decode.set_item("object_pairs_hook", wrap_pyfunction!(check_fields, module)?)?;
    module.setattr(
        "_decode_record",
        py.import("functools")?.call_method(
            "partial",
            (module.getattr("json")?.getattr("loads")?,),
            Some(&decode),
        )?,
    )?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    attrs.set_item(
        "default",
        method(&glue, &wrap_pyfunction!(serialize, module)?, false)?,
    )?;
    let serializer = class(
        py,
        "DatetimeSerializer",
        &module.getattr("json")?.getattr("JSONEncoder")?,
        &attrs,
    )?;
    module.setattr("DatetimeSerializer", serializer)?;

    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    let builtin = py.import("builtins")?;
    let staticmethod = builtin.getattr("staticmethod")?;
    attrs.set_item(
        "_now",
        staticmethod.call1((wrap_pyfunction!(now, module)?,))?,
    )?;
    attrs.set_item(
        "_make_insert_id",
        staticmethod.call1((wrap_pyfunction!(make_insert_id, module)?,))?,
    )?;
    let dumps = glue.call_method1("function_adapter", (wrap_pyfunction!(json_dumps, module)?,))?;
    attrs.set_item("json_dumps", staticmethod.call1((dumps,))?)?;
    for (name, raw) in [
        ("api_call", wrap_pyfunction!(api_call, module)?),
        ("track", wrap_pyfunction!(track, module)?),
        ("people_set", wrap_pyfunction!(people_set, module)?),
    ] {
        attrs.set_item(name, method(&glue, &raw, true)?)?;
    }
    let mixpanel = class(py, "Mixpanel", &builtin.getattr("object")?, &attrs)?;
    set_annotated_init(
        &mixpanel,
        &glue,
        wrap_pyfunction!(initialize, module)?.as_any(),
        ("token", &py.get_type::<PyString>().into_any()),
    )?;
    module.setattr(
        "mp",
        mixpanel.call1((module.getattr("Config")?.getattr("MIXPANEL_API")?,))?,
    )?;
    module.setattr("Mixpanel", mixpanel)
}
