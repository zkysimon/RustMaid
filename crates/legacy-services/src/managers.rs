//! Instance-scoped legacy management modules. The host owns live generations.
//! Catalog mutations only publish files; only the host's reload hook can replace
//! a running generation.
mod alias;
mod attachment;
mod groups;
mod models;
mod plugins;
mod remotes;
mod status;
mod versions;

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use pagermaid_catalog::{Catalog, CatalogSource};
use pagermaid_services::Services;
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyCFunction, PyDict, PyList, PyModule},
};
use tokio::runtime::Runtime;

use crate::{class, item, new_module};

#[pyclass]
struct Instance {
    root: PathBuf,
    local: OnceLock<Catalog>,
    services: OnceLock<Services>,
    catalog: Mutex<Option<(Vec<CatalogSource>, Catalog)>>,
}

#[pyclass(frozen)]
struct PluginSettings {
    instance: Py<Instance>,
    owner: String,
}

#[pymethods]
impl PluginSettings {
    fn get_plugin_setting(&self, py: Python<'_>, key: &str) -> PyResult<Option<String>> {
        let db = self.instance.borrow(py).services()?.clone();
        py.allow_threads(|| db.plugin_setting(&self.owner, key))
            .map_err(service_error)
    }
}

/// The loader supplies the installed plugin ID when it creates this services view.
pub fn bind_plugin_settings(
    services: &Bound<'_, PyAny>,
    shared: &Bound<'_, PyDict>,
    owner: &str,
) -> PyResult<()> {
    let scoped = Bound::new(
        services.py(),
        PluginSettings {
            instance: item(shared, "_management_instance")?.extract()?,
            owner: owner.to_owned(),
        },
    )?;
    services.setattr("get_plugin_setting", scoped.getattr("get_plugin_setting")?)
}

#[pymethods]
impl Instance {
    fn command_prefix(&self, text: &str) -> PyResult<Option<String>> {
        Ok(self
            .services()?
            .prefixes()
            .map_err(service_error)?
            .into_iter()
            .filter(|prefix| text.starts_with(prefix.as_str()))
            .max_by_key(|prefix| prefix.len()))
    }
}

impl Instance {
    fn local(&self) -> PyResult<Catalog> {
        if let Some(catalog) = self.local.get() {
            return Ok(catalog.clone());
        }
        let catalog = Catalog::with_sources(
            &self.root,
            vec![CatalogSource::new(
                pagermaid_catalog::Dialect::Pyro,
                pagermaid_catalog::PYRO_SOURCE,
            )
            .map_err(service_error)?],
        )
        .map_err(service_error)?;
        let _ = self.local.set(catalog);
        Ok(self.local.get().expect("initialized local catalog").clone())
    }

    fn services(&self) -> PyResult<&Services> {
        if let Some(service) = self.services.get() {
            return Ok(service);
        }
        let service = Services::open(self.root.join("data")).map_err(service_error)?;
        let _ = self.services.set(service);
        Ok(self.services.get().expect("initialized services"))
    }

    fn catalog(&self, sources: Vec<CatalogSource>) -> PyResult<Catalog> {
        let mut cache = self
            .catalog
            .lock()
            .map_err(|_| PyRuntimeError::new_err("catalog cache is poisoned"))?;
        if let Some((cached, catalog)) = &*cache {
            if *cached == sources {
                return Ok(catalog.clone());
            }
        }
        let catalog = Catalog::with_sources(&self.root, sources.clone()).map_err(service_error)?;
        *cache = Some((sources, catalog.clone()));
        Ok(catalog)
    }
}

fn instance<'py>(module: &Bound<'py, PyModule>) -> PyResult<PyRef<'py, Instance>> {
    module.getattr("_instance")?.extract()
}

pub(crate) fn instance_services(module: &Bound<'_, PyModule>) -> PyResult<Services> {
    Ok(instance(module)?.services()?.clone())
}

pub(crate) fn service_error(error: anyhow::Error) -> PyErr {
    if error.is::<pagermaid_services::InvalidInput>() {
        PyValueError::new_err(error.to_string())
    } else {
        PyRuntimeError::new_err(format!("{error:#}"))
    }
}

// A synchronous v1 method can be called from an SDK loop or a Tokio thread.
// Submit the I/O to a separate runtime and release the GIL while it runs.
fn run<T: Send + 'static>(
    py: Python<'_>,
    operation: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> PyResult<T> {
    static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    let rt = RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    rt.spawn(async move {
        let _ = send.send(operation.await);
    });
    py.allow_threads(move || receive.recv())
        .map_err(|_| PyRuntimeError::new_err("catalog worker stopped"))?
        .map_err(service_error)
}

#[derive(Clone, Copy)]
enum Call {
    Method,
    Static,
    Property,
    Async,
    AsyncStatic,
    Threaded,
}

fn wrapper<'py>(
    module: &Bound<'py, PyModule>,
    name: &str,
    function: Bound<'py, PyCFunction>,
    kind: Call,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let glue = module.getattr("_async")?;
    let signature = py
        .import("inspect")?
        .call_method1("signature", (&function,))?;
    let real = if matches!(kind, Call::Threaded) {
        py.import("functools")?.call_method1(
            "partial",
            (py.import("asyncio")?.getattr("to_thread")?, &function),
        )?
    } else {
        function.into_any()
    };
    let async_call = matches!(kind, Call::Async | Call::AsyncStatic | Call::Threaded);
    let wrapped = glue.call_method1(
        if async_call {
            "coroutine"
        } else {
            "function_adapter"
        },
        (real,),
    )?;
    let params = PyList::empty(py);
    for param in signature
        .getattr("parameters")?
        .call_method0("values")?
        .try_iter()?
    {
        let param = param?;
        if param.getattr("name")?.extract::<String>()? == "this" {
            let kw = PyDict::new(py);
            kw.set_item("name", "self")?;
            params.append(param.call_method("replace", (), Some(&kw))?)?;
        } else {
            params.append(param)?;
        }
    }
    let kw = PyDict::new(py);
    kw.set_item("parameters", params)?;
    wrapped.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&kw))?,
    )?;
    wrapped.setattr("__name__", name)?;
    wrapped.setattr("__module__", module.name()?)?;
    Ok(wrapped)
}

fn bind(
    module: &Bound<'_, PyModule>,
    owner: &Bound<'_, PyAny>,
    name: &str,
    func: Bound<'_, PyCFunction>,
    kind: Call,
) -> PyResult<()> {
    let py = module.py();
    let callback = wrapper(module, name, func, kind)?;
    let value = match kind {
        Call::Static | Call::AsyncStatic => py
            .import("builtins")?
            .call_method1("staticmethod", (callback,))?,
        Call::Property => py
            .import("builtins")?
            .call_method1("property", (callback,))?,
        _ => callback,
    };
    owner.setattr(name, value)
}

fn plain_class<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    let ty = class(py, name, &py.import("builtins")?.getattr("object")?, &attrs)?;
    module.setattr(name, &ty)?;
    Ok(ty)
}

pub(crate) fn install(
    py: Python<'_>,
    root: &Path,
    dialect: &str,
    modules: &Bound<'_, PyDict>,
    shared: &Bound<'_, PyDict>,
) -> PyResult<()> {
    let selected = root.canonicalize()?;
    if let Some(existing) = shared.get_item("_management_instance")? {
        if existing.extract::<PyRef<'_, Instance>>()?.root != selected {
            return Err(PyValueError::new_err(
                "manager context belongs to another instance",
            ));
        }
    }
    let cache_key = format!("_management_views_{dialect}");
    if let Some(views) = shared.get_item(&cache_key)? {
        return modules.call_method1("update", (views,)).map(|_| ());
    }
    let state = match shared.get_item("_management_instance")? {
        Some(existing) => existing,
        None => {
            let obj = Bound::new(
                py,
                Instance {
                    root: selected,
                    local: OnceLock::new(),
                    services: OnceLock::new(),
                    catalog: Mutex::new(None),
                },
            )?
            .into_any();
            shared.set_item("_management_instance", &obj)?;
            obj
        }
    };
    let views = PyDict::new(py);
    for name in ["plugin", "alias", "ignore", "status"] {
        let module = new_module(py, &format!("pagermaid.common.{name}"))?;
        module.setattr("_instance", &state)?;
        module.setattr(
            "_async",
            item(modules, "pagermaid.static")?.getattr("_async")?,
        )?;
        module.setattr(
            "Config",
            item(modules, "pagermaid.config")?.getattr("Config")?,
        )?;
        module.setattr("_dialect", dialect)?;
        match name {
            "plugin" => plugins::install(&module, modules, shared)?,
            "alias" => alias::install(&module, modules)?,
            "ignore" => groups::install(&module, modules)?,
            "status" => status::install(&module, modules)?,
            _ => unreachable!(),
        }
        views.set_item(module.name()?, module)?;
    }
    modules.call_method1("update", (&views,))?;
    shared.set_item(cache_key, views)
}

#[cfg(test)]
mod scoped_settings_tests {
    use super::*;

    #[test]
    fn plugin_views_read_only_their_bound_settings_and_observe_edits() -> PyResult<()> {
        let root = tempfile::tempdir()?;
        let db = Services::open(root.path().join("data")).map_err(service_error)?;
        db.set_plugin_setting("one", "color", Some("red"))
            .map_err(service_error)?;
        db.set_plugin_setting("two", "color", Some("blue"))
            .map_err(service_error)?;
        Python::with_gil(|py| {
            let shared = PyDict::new(py);
            shared.set_item(
                "_management_instance",
                Bound::new(
                    py,
                    Instance {
                        root: root.path().to_path_buf(),
                        local: OnceLock::new(),
                        services: OnceLock::from(db.clone()),
                        catalog: Mutex::new(None),
                    },
                )?,
            )?;
            let view = |owner| -> PyResult<_> {
                let module = PyModule::new(py, "pagermaid.services")?;
                bind_plugin_settings(module.as_any(), &shared, owner)?;
                module.getattr("get_plugin_setting")
            };
            let one = view("one")?;
            let two = view("two")?;
            assert_eq!(one.call1(("color",))?.extract::<String>()?, "red");
            assert_eq!(two.call1(("color",))?.extract::<String>()?, "blue");
            assert!(one.call1(("unset",))?.is_none());
            assert!(one.call1(("two", "color")).is_err());
            db.set_plugin_setting("one", "color", Some("green"))
                .map_err(service_error)?;
            assert_eq!(one.call1(("color",))?.extract::<String>()?, "green");
            Ok(())
        })
    }
}
