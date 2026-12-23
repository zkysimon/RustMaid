//! The enclosing Web route binds its Starlette Request around the awaited view.
//! Authority is verified by the current parent's HTTP guard on every forwarded call.
use pyo3::{
    exceptions::{PyOverflowError, PyPermissionError, PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyInt, PyList, PyModule, PyString},
};

use crate::{annotate, item};

#[pyclass]
struct RequestScope {
    context: Py<PyAny>,
    token: Option<Py<PyAny>>,
    wire: Py<PyAny>,
    receipts: Vec<u64>,
    request: Py<PyAny>,
    method: String,
    path: String,
    canonical_path: bool,
    headers: Option<Py<PyDict>>,
}

#[pymethods]
impl RequestScope {
    fn __enter__(slf: &Bound<'_, Self>) -> PyResult<()> {
        let py = slf.py();
        let scope = slf.borrow();
        if scope.token.is_some() || scope.headers.is_none() {
            return Err(PyRuntimeError::new_err("Web request scope already used"));
        }
        let token = scope.context.bind(py).call_method1("set", (slf,))?;
        drop(scope);
        slf.borrow_mut().token = Some(token.unbind());
        Ok(())
    }

    fn received<'py>(&mut self, reply: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        let receipt: u64 = item(reply, "receipt")?.extract()?;
        if self.headers.is_none() {
            let _ = self
                .wire
                .call_method1(reply.py(), "finish_web_views", (vec![receipt],));
            return Err(PyPermissionError::new_err("Web request scope has ended"));
        }
        self.receipts.push(receipt);
        item(reply, "value")
    }

    fn __exit__(
        &mut self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        _error: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        // An asyncio child task can inherit the scope but cannot outlive the request.
        self.headers = None;
        if !self.receipts.is_empty() {
            // A disconnected worker cannot acknowledge a response. The parent's
            // bounded receipt deadline handles that case without masking the handler result.
            let _ = self.wire.call_method1(
                py,
                "finish_web_views",
                (std::mem::take(&mut self.receipts),),
            );
        }
        let token = self
            .token
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("Web request scope is inactive"))?;
        self.context.bind(py).call_method1("reset", (token,))?;
        Ok(())
    }
}

/// A single submission from a matched ASGI route to this worker's native
/// transport. Python has no constructor and cannot supply its body or headers.
#[pyclass]
pub struct WebChange {
    name: String,
    data: Option<Py<PyAny>>,
    scope: Py<RequestScope>,
    routed: Py<PyAny>,
}

impl WebChange {
    pub fn requires_route(name: &str) -> bool {
        super::routes::sensitive(name)
    }

    pub fn take<'py>(
        &mut self,
        wire: &Bound<'py, PyAny>,
    ) -> PyResult<(String, Bound<'py, PyAny>, Bound<'py, PyDict>)> {
        let py = wire.py();
        let denied = || PyPermissionError::new_err("Inactive Web management request");
        let scope = self.scope.borrow(py);
        let original = super::routes::current_request(self.routed.bind(py), &self.name)?;
        if !scope.wire.bind(py).is(wire)
            || !scope.request.bind(py).call0()?.is(&original)
            || !scope
                .context
                .bind(py)
                .call_method1("get", (py.None(),))?
                .is(self.scope.bind(py))
        {
            return Err(denied());
        }
        let headers = scope.headers.as_ref().ok_or_else(denied)?.bind(py).clone();
        super::routes::claim_change(self.routed.bind(py), &self.name)?;
        let data = self.data.take().ok_or_else(denied)?.into_bound(py);
        Ok((self.name.clone(), data, headers))
    }
}

#[pyclass(frozen)]
pub(super) struct Management {
    context: Py<PyAny>,
    bridge: Py<PyAny>,
    glue: Py<PyAny>,
    routed: Py<PyAny>,
}

impl Management {
    fn send<'py>(
        &self,
        py: Python<'py>,
        view: &str,
        method: &str,
        endpoint: &str,
        data: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.forward(py, view, method, endpoint, || Ok(data.clone()))
    }

    pub(super) fn forward<'py>(
        &self,
        py: Python<'py>,
        view: &str,
        method: &str,
        endpoint: &str,
        body: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let denied = || PyPermissionError::new_err("This view requires its active Web request");
        let scope = self.context.bind(py).call_method1("get", (py.None(),))?;
        let scoped = scope.downcast::<RequestScope>().map_err(|_| denied())?;
        let pending = {
            let bound = scoped.borrow();
            let headers = bound
                .headers
                .as_ref()
                .filter(|_| {
                    bound.method == method
                        && bound.canonical_path
                        && bound.path.strip_prefix("/pagermaid/api/") == Some(endpoint)
                })
                .ok_or_else(denied)?
                .bind(py);
            if !headers.contains("token")? && !headers.contains("token_ck")? {
                return Err(denied());
            }
            let data = body()?;
            if super::routes::sensitive(view) {
                let request = super::routes::current_request(self.routed.bind(py), view)?;
                if !bound.request.bind(py).call0()?.is(&request) {
                    return Err(denied());
                }
                let change = Bound::new(
                    py,
                    WebChange {
                        name: view.to_owned(),
                        data: Some(data.unbind()),
                        scope: scoped.clone().unbind(),
                        routed: self.routed.clone_ref(py),
                    },
                )?;
                bound.wire.call_method1(py, "web_change", (change,))?
            } else {
                bound
                    .wire
                    .call_method1(py, "web_view", (view, data, headers))?
            }
        };
        self.glue
            .bind(py)
            .call_method1("then", (pending, scoped.getattr("received")?))
    }
}

// FastAPI owns the request. Match the operation arguments against its body
// before sending any privileged change over the worker wire.
fn change<'py>(
    views: &Bound<'py, Management>,
    name: &str,
    data: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = views.py();
    let management = views.get();
    let request = super::routes::current_request(management.routed.bind(py), name)?;
    let submit = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(submit_change, py)?, views, name, data),
    )?;
    let body = request.call_method0("body")?;
    management
        .glue
        .bind(py)
        .call_method1("then", (body, submit))
}

#[pyfunction]
fn submit_change<'py>(
    views: &Management,
    name: &str,
    data: &Bound<'py, PyDict>,
    body: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let denied = || PyPermissionError::new_err("Arguments must match the console request");
    let original = match name {
        "set_remote_plugin_status" => {
            // FastAPI's cached JSON object is mutable from a dependency. Read
            // the submitted bytes when checking the plugin and desired state.
            let submitted = body.py().import("json")?.call_method1("loads", (body,))?;
            fields(submitted.downcast::<PyDict>()?, &["plugin", "status"])?
        }
        "bot_restart" | "bot_update" => {
            let bytes: &[u8] = body.extract()?;
            if !bytes.is_empty()
                && !serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| {
                    value.is_null() || value.as_object().is_some_and(|form| form.is_empty())
                })
            {
                return Err(denied());
            }
            PyDict::new(data.py())
        }
        _ => return Err(denied()),
    };
    if !original.eq(data)? {
        return Err(denied());
    }
    // Submit the fields read from HTTP, even for Python values that compare equal.
    views.send(data.py(), name, "POST", name, &original)
}

struct LogCount(i64);

impl<'py> FromPyObject<'py> for LogCount {
    fn extract_bound(value: &Bound<'py, PyAny>) -> PyResult<Self> {
        let py = value.py();
        let number = match py.get_type::<PyInt>().call1((value,)) {
            Ok(n) => n,
            Err(e) if e.is_instance_of::<PyValueError>(py) => return Ok(Self(100)),
            Err(e) => return Err(e),
        };
        match number.extract::<i64>() {
            Ok(n) => Ok(Self(n)),
            Err(e) if e.is_instance_of::<PyOverflowError>(py) => {
                Ok(Self(if number.lt(0)? { i64::MIN } else { i64::MAX }))
            }
            Err(e) => Err(e),
        }
    }
}

#[pyfunction]
fn stream_log<'py>(text: &Bound<'py, PyString>) -> PyResult<Bound<'py, PyAny>> {
    let py = text.py();
    let lines = py.import("io")?.call_method1("StringIO", (text,))?;
    py.import("starlette.responses")?
        .call_method1("StreamingResponse", (lines,))
}

fn fields<'py>(data: &Bound<'py, PyDict>, names: &[&str]) -> PyResult<Bound<'py, PyDict>> {
    let body = PyDict::new(data.py());
    for &name in names {
        if let Some(value) = data.get_item(name)? {
            body.set_item(name, value)?;
        }
    }
    Ok(body)
}

#[pymethods]
impl Management {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.context)?;
        visit.call(&self.bridge)?;
        visit.call(&self.glue)?;
        visit.call(&self.routed)
    }

    /// Used by the router around one request. It does not authenticate the caller.
    fn bind(&self, request: &Bound<'_, PyAny>) -> PyResult<RequestScope> {
        let py = request.py();
        if !request.is_instance(&py.import("starlette.requests")?.getattr("Request")?)? {
            return Err(PyPermissionError::new_err("HTTP console request required"));
        }
        let scope = request.getattr("scope")?;
        if !scope.get_item("type")?.eq("http")? {
            return Err(PyPermissionError::new_err("HTTP console request required"));
        }
        let incoming = request.getattr("headers")?;
        let headers = PyDict::new(py);
        for (header, field) in [
            ("host", "host"),
            ("token", "token"),
            ("origin", "origin"),
            ("sec-fetch-site", "sec_fetch_site"),
        ] {
            let values: Vec<String> = incoming.call_method1("getlist", (header,))?.extract()?;
            if values.len() > 1 {
                return Err(PyPermissionError::new_err(
                    "Ambiguous console request headers",
                ));
            }
            if let Some(value) = values.first() {
                if header != "token" || !value.is_empty() {
                    headers.set_item(field, value)?;
                }
            }
        }
        // Forward only the console cookie, preserving its credential source.
        let cookies: Vec<String> = incoming.call_method1("getlist", ("cookie",))?.extract()?;
        let mut credentials = cookies
            .iter()
            .flat_map(|s| s.split(';'))
            .filter_map(|s| s.trim().strip_prefix("token_ck="));
        let cookie = credentials.next();
        if credentials.next().is_some() {
            return Err(PyPermissionError::new_err(
                "Ambiguous console request headers",
            ));
        }
        if let Some(cookie) = cookie.filter(|cookie| !cookie.is_empty()) {
            headers.set_item("token_ck", cookie)?;
        }
        let path: String = scope.get_item("path")?.extract()?;
        let raw_path: Option<Vec<u8>> = scope.call_method1("get", ("raw_path",))?.extract()?;
        let root: String = scope.call_method1("get", ("root_path", ""))?.extract()?;
        let canonical_path = raw_path.as_deref().is_none_or(|raw| raw == path.as_bytes())
            && (root.is_empty()
                || path
                    .strip_prefix(root.trim_end_matches('/'))
                    .is_some_and(|rest| rest.starts_with('/')));
        Ok(RequestScope {
            context: self.context.clone_ref(py),
            token: None,
            wire: self.bridge.bind(py).getattr("wire")?.unbind(),
            receipts: vec![],
            request: py
                .import("weakref")?
                .call_method1("ref", (request,))?
                .unbind(),
            method: scope.get_item("method")?.extract()?,
            path,
            canonical_path,
            headers: Some(headers.unbind()),
        })
    }

    fn add_command_alias<'py>(&self, data: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        let py = data.py();
        let items = item(data, "items")?;
        let body = PyDict::new(py);
        if let Ok(rows) = items.downcast::<PyList>() {
            let clean = PyList::empty(py);
            for row in rows {
                if let Ok(row) = row.downcast::<PyDict>() {
                    clean.append(fields(row, &["command", "alias"])?)?;
                } else {
                    clean.append(py.None())?;
                }
            }
            body.set_item("items", clean)?;
        }
        self.send(py, "add_command_alias", "POST", "command_alias", &body)
    }

    fn set_ignore_group_status<'py>(
        &self,
        data: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.send(
            data.py(),
            "set_ignore_group_status",
            "POST",
            "set_ignore_group_status",
            fields(data, &["id", "status"])?.as_any(),
        )
    }

    fn clear_ignore_group<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.send(
            py,
            "clear_ignore_group",
            "POST",
            "clear_ignore_group",
            &PyDict::new(py),
        )
    }

    fn set_local_plugin_status<'py>(
        &self,
        data: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.send(
            data.py(),
            "set_local_plugin_status",
            "POST",
            "set_local_plugin_status",
            fields(data, &["plugin", "status"])?.as_any(),
        )
    }

    fn remove_local_plugin<'py>(&self, data: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        self.send(
            data.py(),
            "remove_local_plugin",
            "POST",
            "remove_local_plugin",
            fields(data, &["plugin"])?.as_any(),
        )
    }

    fn bot_restart<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        change(slf, "bot_restart", &PyDict::new(slf.py()))
    }

    fn bot_update<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        change(slf, "bot_update", &PyDict::new(slf.py()))
    }

    fn set_remote_plugin_status<'py>(
        slf: &Bound<'py, Self>,
        data: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyAny>> {
        change(
            slf,
            "set_remote_plugin_status",
            &fields(data, &["plugin", "status"])?,
        )
    }

    fn get_remote_plugins<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.send(
            py,
            "get_remote_plugins",
            "GET",
            "get_remote_plugins",
            py.None().bind(py),
        )
    }

    #[pyo3(signature=(num=LogCount(100)), text_signature="($self, num=100)")]
    fn get_log<'py>(&self, py: Python<'py>, num: LogCount) -> PyResult<Bound<'py, PyAny>> {
        let pending = self.send(
            py,
            "get_log",
            "GET",
            "log",
            num.0.into_pyobject(py)?.as_any(),
        )?;
        self.glue
            .bind(py)
            .call_method1("then", (pending, wrap_pyfunction!(stream_log, py)?))
    }
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    api: &Bound<'py, PyModule>,
    shared: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, Management>> {
    let py = modules.py();
    let context = match shared.get_item("_web_management_context")? {
        Some(context) => context,
        None => {
            let context = py
                .import("contextvars")?
                .call_method1("ContextVar", ("pagermaid_web_request",))?;
            shared.set_item("_web_management_context", &context)?;
            context
        }
    };
    let views = Bound::new(
        py,
        Management {
            context: context.unbind(),
            routed: super::routes::request_context(shared)?.unbind(),
            bridge: bridge.clone().unbind(),
            glue: glue.clone().unbind(),
        },
    )?;
    api.setattr("_management_request", views.getattr("bind")?)?;
    let bot_info = crate::new_module(py, "pagermaid.web.api.bot_info")?;
    crate::insert_module(modules, &bot_info)?;
    for (leaf, name, form) in [
        ("command_alias", "add_command_alias", true),
        ("ignore_groups", "set_ignore_group_status", true),
        ("ignore_groups", "clear_ignore_group", false),
        ("bot_info", "bot_restart", false),
        ("bot_info", "bot_update", false),
        ("plugin", "set_remote_plugin_status", true),
        ("plugin", "set_local_plugin_status", true),
        ("plugin", "remove_local_plugin", true),
        ("plugin", "get_remote_plugins", false),
        ("status", "get_log", false),
    ] {
        let module = item(modules, &format!("pagermaid.web.api.{leaf}"))?;
        let func = glue.call_method1("coroutine", (views.getattr(name)?,))?;
        func.setattr("__module__", module.getattr("__name__")?)?;
        func.setattr("__qualname__", name)?;
        if form {
            annotate(
                &func,
                Some(("data", py.get_type::<PyDict>().as_any())),
                None,
            )?;
        } else if name == "get_log" {
            let ty = py
                .import("typing")?
                .getattr("Union")?
                .get_item((py.get_type::<PyInt>(), py.get_type::<PyString>()))?;
            annotate(&func, Some(("num", &ty)), None)?;
        }
        module.setattr(name, func)?;
    }
    Ok(views)
}
