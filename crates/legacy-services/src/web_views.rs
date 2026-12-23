//! In-process legacy Web imports. HTML getters read templates synchronously.
//! Instance queries use the existing worker wire. Management views forward
//! their bound Web request to the running parent's protected HTTP routes.
//! WebLogin initializes the canonical SDK view of that same account.

use std::path::Path;

use pyo3::{
    exceptions::PyException,
    prelude::*,
    types::{PyDict, PyList, PyString},
};

use crate::{annotate, commands::DiagnosticInput, insert_module, item, new_module};
use pagermaid_services::diagnostics;

mod account_login;
mod auth;
mod html;
mod login;
mod management;
pub use management::WebChange;
mod pages;
mod routes;
#[cfg(test)]
mod tests;

fn success<'py>(data: &Bound<'py, PyDict>, message: &str) -> PyResult<Bound<'py, PyDict>> {
    let reply = PyDict::new(data.py());
    reply.set_item("status", 0)?;
    reply.set_item("msg", message)?;
    reply.set_item("data", data)?;
    Ok(reply)
}

fn sorted_rows<'py>(values: &Bound<'py, PyList>, key: &str) -> PyResult<Bound<'py, PyDict>> {
    let py = values.py();
    let mut rows = Vec::with_capacity(values.len());
    for value in values {
        let row = value.downcast_into::<PyDict>()?.copy()?;
        let name = item(&row, key)?.extract::<String>()?;
        if key == "command" && row.get_item("use")?.is_none_or(|value| value.is_none()) {
            if let Some(description) = row
                .get_item("description")?
                .filter(|value| value.is_instance_of::<PyString>())
            {
                row.set_item("use", description)?;
            }
        }
        rows.push((name, row));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let data = PyDict::new(py);
    data.set_item("total", rows.len())?;
    data.set_item(
        "rows",
        PyList::new(py, rows.into_iter().map(|(_, row)| row))?,
    )?;
    success(&data, "ok")
}

#[pyfunction]
fn help_rows(values: &Bound<'_, PyList>) -> PyResult<Py<PyDict>> {
    Ok(sorted_rows(values, "command")?.unbind())
}

#[pyfunction]
fn plugin_rows(values: &Bound<'_, PyList>) -> PyResult<Py<PyDict>> {
    let py = values.py();
    let plugins = PyList::empty(py);
    for row in values {
        let row = row.downcast_into::<PyDict>()?;
        if row
            .get_item("family")?
            .map(|family| family.eq("legacy"))
            .transpose()?
            .unwrap_or(false)
            && row.contains("version")?
        {
            let model = PyDict::new(py);
            for key in ["name", "status", "installed", "version"] {
                model.set_item(key, item(&row, key)?)?;
            }
            plugins.append(model)?;
        } else {
            plugins.append(row)?;
        }
    }
    Ok(sorted_rows(&plugins, "name")?.unbind())
}

#[pyfunction]
fn alias_rows(aliases: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
    let py = aliases.py();
    let rows = PyList::empty(py);
    for (command, alias) in aliases.iter() {
        let row = PyDict::new(py);
        row.set_item("command", command)?;
        row.set_item("alias", alias)?;
        rows.append(row)?;
    }
    let data = PyDict::new(py);
    data.set_item("items", rows)?;
    Ok(success(&data, "ok")?.unbind())
}

#[pyfunction]
fn preview(message: &str, aliases: &Bound<'_, PyDict>) -> PyResult<Py<PyDict>> {
    let (command, rest) = message.split_at(message.find(' ').unwrap_or(message.len()));
    let result = match aliases.get_item(command)? {
        Some(alias) => format!("{}{rest}", alias.extract::<String>()?),
        None => message.to_owned(),
    };
    let data = PyDict::new(aliases.py());
    data.set_item("new_msg", result)?;
    Ok(success(&data, "测试成功")?.unbind())
}

#[pyfunction]
fn group_rows(groups: &Bound<'_, PyList>) -> PyResult<Py<PyDict>> {
    let data = PyDict::new(groups.py());
    data.set_item("groups", groups)?;
    Ok(success(&data, "ok")?.unbind())
}

#[pyfunction]
fn group_failure(error: &Bound<'_, PyAny>) -> PyResult<Py<PyDict>> {
    let reply = PyDict::new(error.py());
    reply.set_item("status", -100)?;
    reply.set_item("msg", "获取群组列表失败")?;
    Ok(reply.unbind())
}

/// These are in-process plugin imports. routes::install has its own explicit route list.
fn diagnostic_stream<'py>(
    py: Python<'py>,
    input: DiagnosticInput,
    read: fn(&str) -> Result<String, diagnostics::Error>,
) -> PyResult<Bound<'py, PyAny>> {
    if input.0.as_deref() == Ok("") {
        return Ok(PyString::new(py, "无效命令").into_any());
    }
    let output = input
        .0
        .and_then(|s| read(&s))
        .unwrap_or_else(diagnostics::Error::report);
    // split (rather than lines) also yields the historical final blank chunk after print.
    let chunks = PyList::empty(py);
    for line in output.split('\n') {
        chunks.append(format!("{line}\n"))?;
    }
    py.import("starlette.responses")?
        .call_method1("StreamingResponse", (chunks.try_iter()?,))
}

#[pyclass(frozen)]
struct Views {
    bridge: Py<PyAny>,
    glue: Py<PyAny>,
}

impl Views {
    fn query<'py>(&self, py: Python<'py>, method: &str) -> PyResult<Bound<'py, PyAny>> {
        self.bridge
            .bind(py)
            .getattr("wire")?
            .call_method1("framework", ("query", method, PyDict::new(py)))
    }

    fn mapped<'py>(
        &self,
        py: Python<'py>,
        method: &str,
        format: Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.glue
            .bind(py)
            .call_method1("then", (self.query(py, method)?, format))
    }
}

#[pymethods]
impl Views {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.bridge)?;
        visit.call(&self.glue)
    }

    #[pyo3(signature=(cmd=DiagnosticInput::default()), text_signature="($self, cmd='')")]
    fn run_cmd<'py>(&self, py: Python<'py>, cmd: DiagnosticInput) -> PyResult<Bound<'py, PyAny>> {
        diagnostic_stream(py, cmd, diagnostics::capture)
    }

    #[pyo3(signature=(cmd=DiagnosticInput::default()), text_signature="($self, cmd='')")]
    fn run_sh<'py>(&self, py: Python<'py>, cmd: DiagnosticInput) -> PyResult<Bound<'py, PyAny>> {
        diagnostic_stream(py, cmd, diagnostics::shell)
    }

    fn status<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.query(py, "status")
    }

    fn runtime_health<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.query(py, "health")
    }

    fn get_help<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.mapped(py, "help", wrap_pyfunction!(help_rows, py)?.into_any())
    }

    fn get_local_plugins<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.mapped(py, "plugins", wrap_pyfunction!(plugin_rows, py)?.into_any())
    }

    fn get_command_alias<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.mapped(py, "aliases", wrap_pyfunction!(alias_rows, py)?.into_any())
    }

    fn test_command_alias<'py>(
        &self,
        py: Python<'py>,
        message: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let format = py
            .import("functools")?
            .call_method1("partial", (wrap_pyfunction!(preview, py)?, message))?;
        self.mapped(py, "aliases", format)
    }

    fn get_ignore_group_list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // The original handler converts ordinary group-list failures to status -100.
        match self.query(py, "groups") {
            Ok(pending) => self.glue.bind(py).call_method1(
                "then",
                (
                    pending,
                    wrap_pyfunction!(group_rows, py)?,
                    wrap_pyfunction!(group_failure, py)?,
                ),
            ),
            Err(error) if error.is_instance_of::<PyException>(py) => {
                Ok(group_failure(error.value(py))?.into_bound(py).into_any())
            }
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn install(
    py: Python<'_>,
    root: &Path,
    modules: &Bound<'_, PyDict>,
    shared: &Bound<'_, PyDict>,
    bridge: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let glue = item(modules, "pagermaid.static")?.getattr("_async")?;
    let web = new_module(py, "pagermaid.web")?;
    web.setattr("_bridge", bridge)?;
    web.setattr(
        "__doc__",
        "Static Web resources, instance queries and account initialization for legacy plugins.",
    )?;
    insert_module(modules, &web)?;
    let api = new_module(py, "pagermaid.web.api")?;
    api.setattr("__doc__", "Plugin APIs for instance queries and account initialization. The native console handles interactive login, HTTP authentication, streaming and administrative requests.")?;
    insert_module(modules, &api)?;
    html::install(py, root, modules, &glue)?;
    login::install(modules, shared, bridge, &glue)?;
    html::install_passkey_page(modules, shared, &glue)?;

    let views = Bound::new(
        py,
        Views {
            bridge: bridge.clone().unbind(),
            glue: glue.clone().unbind(),
        },
    )?;
    let functions: &[(&str, &[&str])] = &[
        ("help", &["get_help"]),
        ("status", &["status", "runtime_health", "run_cmd", "run_sh"]),
        (
            "command_alias",
            &["get_command_alias", "test_command_alias"],
        ),
        ("ignore_groups", &["get_ignore_group_list"]),
        ("plugin", &["get_local_plugins"]),
    ];
    for &(leaf, names) in functions {
        let module = new_module(py, &format!("pagermaid.web.api.{leaf}"))?;
        for &name in names {
            let func = glue.call_method1("coroutine", (views.getattr(name)?,))?;
            func.setattr("__module__", module.name()?)?;
            func.setattr("__qualname__", name)?;
            let parameter = match name {
                "test_command_alias" => Some("message"),
                "run_cmd" | "run_sh" => Some("cmd"),
                _ => None,
            };
            if let Some(arg) = parameter {
                annotate(&func, Some((arg, py.get_type::<PyString>().as_any())), None)?;
            }
            module.setattr(name, func)?;
        }
        insert_module(modules, &module)?;
    }
    auth::install(py, modules, shared, &glue)?;
    api.setattr(
        "authentication",
        item(modules, "pagermaid.web.api.utils")?.getattr("authentication")?,
    )?;
    crate::sign_in::install(modules, shared, modify)?;
    let management = management::install(modules, &api, shared, bridge, &glue)?;
    account_login::install(modules, shared, bridge, &glue, &management, modify)?;
    pages::install(modules, shared)?;
    routes::install(modules, shared, &glue)
}
