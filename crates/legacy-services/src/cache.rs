use std::{collections::HashMap, time::Instant};

use pyo3::{
    prelude::*,
    types::{PyDict, PyModule, PyTuple},
};

use crate::new_module;

type Key = Vec<(String, String)>;

#[pyclass]
struct Cached {
    function: Py<PyAny>,
    signature: Py<PyAny>,
    glue: Py<PyAny>,
    ttl: f64,
    entries: HashMap<Key, (Instant, Py<PyAny>)>,
}

#[pymethods]
impl Cached {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.function)?;
        visit.call(&self.signature)?;
        visit.call(&self.glue)?;
        for (_, value) in self.entries.values() {
            visit.call(value)?;
        }
        Ok(())
    }

    #[pyo3(signature=(*args, **kwargs))]
    fn __call__<'py>(
        slf: &Bound<'py, Self>,
        args: &Bound<'py, PyTuple>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let cache = slf.borrow();
        let bound = cache.signature.bind(py).call_method("bind", args, kwargs)?;
        bound.call_method0("apply_defaults")?;
        let args_by_name = bound.getattr("arguments")?;
        let mut key = Key::new();
        for entry in args_by_name.call_method0("items")?.try_iter()? {
            let entry = entry?;
            key.push((
                entry.get_item(0)?.extract()?,
                entry.get_item(1)?.str()?.extract()?,
            ));
        }
        if let Some((stored, value)) = cache.entries.get(&key) {
            if stored.elapsed().as_secs_f64() <= cache.ttl {
                return Ok(value.clone_ref(py).into_bound(py));
            }
        }
        let function = cache.function.bind(py).clone();
        let glue = cache.glue.bind(py).clone();
        drop(cache);
        let future = function.call(args, kwargs)?;
        let save = py
            .import("functools")?
            .call_method1("partial", (slf.getattr("save")?, key))?;
        glue.call_method1("then", (future, save))
    }

    fn save<'py>(&mut self, key: Key, value: Bound<'py, PyAny>) -> Bound<'py, PyAny> {
        if self.ttl >= 0.0 {
            self.entries
                .retain(|_, (time, _)| time.elapsed().as_secs_f64() <= self.ttl);
            self.entries
                .insert(key, (Instant::now(), value.clone().unbind()));
            if self.entries.len() > 4096 {
                if let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (time, _))| *time)
                    .map(|(key, _)| key.clone())
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        value
    }
}

#[pyfunction(pass_module)]
fn wrap<'py>(
    module: &Bound<'py, PyModule>,
    ttl: f64,
    function: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let signature = py
        .import("inspect")?
        .call_method1("signature", (function,))?;
    let glue = module.getattr("_async")?;
    let cached = Py::new(
        py,
        Cached {
            function: function.clone().unbind(),
            signature: signature.unbind(),
            ttl,
            glue: glue.clone().unbind(),
            entries: HashMap::new(),
        },
    )?;
    let wrapper = glue.call_method1("coroutine", (cached,))?;
    py.import("functools")?
        .call_method1("update_wrapper", (wrapper, function))
}

#[pyfunction(pass_module, signature=(ttl=None))]
fn cache<'py>(
    module: &Bound<'py, PyModule>,
    ttl: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let seconds: f64 = match ttl {
        Some(value) if value.hasattr("total_seconds")? => {
            value.call_method0("total_seconds")?.extract()?
        }
        Some(value) => value.extract()?,
        None => 900.0,
    };
    py.import("functools")?
        .call_method1("partial", (wrap_pyfunction!(wrap, module)?, seconds))
}

pub(crate) fn module<'py>(
    py: Python<'py>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.common.cache")?;
    module.setattr("_async", glue)?;
    let fields = PyDict::new(py);
    fields.set_item("__module__", "pagermaid.common.cache")?;
    fields.set_item(
        "value",
        (py.import("typing")?.getattr("Any")?, py.Ellipsis()),
    )?;
    let time = py
        .import("typing")?
        .getattr("Optional")?
        .get_item(py.import("datetime")?.getattr("datetime")?)?;
    fields.set_item("time", (time, py.Ellipsis()))?;
    module.setattr(
        "Cache",
        py.import("pydantic")?
            .getattr("create_model")?
            .call(("Cache",), Some(&fields))?,
    )?;
    module.add_function(wrap_pyfunction!(cache, &module)?)?;
    crate::function_exports(&module, glue, &["cache"])?;
    let api = module.getattr("cache")?;
    let inspect = py.import("inspect")?;
    let signature = inspect.call_method1("signature", (&api,))?;
    let parameter = signature.getattr("parameters")?.get_item("ttl")?;
    let default = PyDict::new(py);
    default.set_item(
        "default",
        py.import("datetime")?.call_method1("timedelta", (0, 900))?,
    )?;
    let parameters = PyDict::new(py);
    parameters.set_item(
        "parameters",
        (parameter.call_method("replace", (), Some(&default))?,),
    )?;
    api.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&parameters))?,
    )?;
    Ok(module)
}
