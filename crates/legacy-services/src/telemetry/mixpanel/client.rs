use pyo3::{
    prelude::*,
    types::{PyDict, PyModule, PyString},
};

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

#[pyfunction(name = "__init__", text_signature = "(self, token)")]
fn initialize(instance: &Bound<'_, PyAny>, token: &Bound<'_, PyAny>) -> PyResult<()> {
    let _ = token;
    instance.setattr("is_people_set", false)
}

#[pyfunction(text_signature = "(self, endpoint, json_message)")]
fn api_call(
    instance: &Bound<'_, PyAny>,
    endpoint: &Bound<'_, PyAny>,
    json_message: &Bound<'_, PyAny>,
) {
    let _ = (instance, endpoint, json_message);
}

#[pyfunction(text_signature = "(self, distinct_id, event_name, properties)")]
fn track(
    instance: &Bound<'_, PyAny>,
    distinct_id: &Bound<'_, PyAny>,
    event_name: &Bound<'_, PyAny>,
    properties: &Bound<'_, PyAny>,
) {
    let _ = (instance, distinct_id, event_name, properties);
}

#[pyfunction(signature=(instance, distinct_id, properties, force_update=false), text_signature="(self, distinct_id, properties, force_update=False)")]
fn people_set(
    instance: &Bound<'_, PyAny>,
    distinct_id: &Bound<'_, PyAny>,
    properties: &Bound<'_, PyAny>,
    force_update: bool,
) {
    let _ = (instance, distinct_id, properties, force_update);
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let glue = module.getattr("_async")?;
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
    module.setattr("mp", mixpanel.call1(("",))?)?;
    module.setattr("Mixpanel", mixpanel)
}
