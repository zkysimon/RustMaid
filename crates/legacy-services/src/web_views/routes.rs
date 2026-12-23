//! The ASGI facade never owns a listener. A leaf router must enforce its policy
//! when included directly, before it ever becomes part of the aggregate app.
use std::net::IpAddr;

use pyo3::{
    exceptions::{PyAttributeError, PyPermissionError, PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyDict, PyFunction, PyList, PyModule},
};

use crate::{
    annotate, class, export, insert_module, item, new_module,
    sdk_types::{constructor, method},
};

const WEB: &str = "pagermaid.web";
const API: &str = "pagermaid.web.api";
const PRIVATE_BIND: &str =
    "An externally mounted console requires a private WEB_SECRET_KEY of at least 32 bytes";
const LEAVES: &[&str] = &[
    "plugin",
    "bot_info",
    "status",
    "login",
    "command_alias",
    "help",
    "ignore_groups",
    "web_login",
    "web_login_passkey",
];

// These functions already have complete coroutine implementations and original
// signatures. Direct instance queries gain authentication at the HTTP boundary.
// Operations needing native-console credentials are added only with a native
// authorization chain; an empty extension router supplies no pretend endpoint.
fn endpoints(leaf: &str, html: bool) -> &'static [(&'static str, &'static str, &'static str)] {
    match (leaf, html) {
        ("web_login", true) => &[("get", "/web_login", "get_web_login")],
        ("web_login_passkey", true) => &[("get", "/web_login_passkey", "get_web_login_passkey")],
        ("help", false) => &[("get", "/help", "get_help")],
        ("status", false) => &[
            ("get", "/status", "status"),
            ("get", "/health", "runtime_health"),
        ],
        ("plugin", false) => &[("get", "/get_local_plugins", "get_local_plugins")],
        ("command_alias", false) => &[
            ("get", "/command_alias", "get_command_alias"),
            ("get", "/test_command_alias", "test_command_alias"),
        ],
        ("ignore_groups", false) => &[("get", "/get_ignore_group_list", "get_ignore_group_list")],
        ("login", false) => &[("post", "/login", "login")],
        _ => &[],
    }
}

fn has_html(leaf: &str) -> bool {
    matches!(leaf, "web_login" | "web_login_passkey")
}

// The native console authenticates these operations in the same request in
// which it reads or mutates state. A worker session confers no native grant.
fn native_endpoints(leaf: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match leaf {
        "command_alias" => &[("post", "/command_alias", "add_command_alias")],
        "ignore_groups" => &[
            (
                "post",
                "/set_ignore_group_status",
                "set_ignore_group_status",
            ),
            ("post", "/clear_ignore_group", "clear_ignore_group"),
        ],
        "bot_info" => &[
            ("post", "/bot_restart", "bot_restart"),
            ("post", "/bot_update", "bot_update"),
        ],
        "plugin" => &[
            ("get", "/get_remote_plugins", "get_remote_plugins"),
            (
                "post",
                "/set_remote_plugin_status",
                "set_remote_plugin_status",
            ),
            (
                "post",
                "/set_local_plugin_status",
                "set_local_plugin_status",
            ),
            ("post", "/remove_local_plugin", "remove_local_plugin"),
        ],
        "status" => &[("get", "/log", "get_log")],
        "web_login" => &[
            ("get", "/web_login", "web_login_qrcode"),
            ("post", "/web_login", "web_login_password"),
        ],
        "web_login_passkey" => &[
            ("get", "/web_login_passkey", "get_passkey_parameters"),
            ("post", "/web_login_passkey", "verify_passkey"),
            ("post", "/web_login_passkey_2fa", "verify_2fa"),
        ],
        _ => &[],
    }
}

pub(super) fn sensitive(view: &str) -> bool {
    matches!(
        view,
        "bot_restart" | "bot_update" | "set_remote_plugin_status"
    )
}

// Only the APIRoute wrapping an installed endpoint binds this object. A
// plugin-created Request or a copied context after dispatch has no authority.
#[pyclass]
struct ActiveRoute {
    view: &'static str,
    submitted: bool,
    request: Option<Py<PyAny>>,
    context: Py<PyAny>,
    token: Option<Py<PyAny>>,
}

#[pymethods]
impl ActiveRoute {
    fn __enter__(slf: &Bound<'_, Self>) -> PyResult<()> {
        let route = slf.borrow();
        if route.token.is_some() || route.request.is_none() {
            return Err(PyPermissionError::new_err("Inactive Web route"));
        }
        let token = route.context.bind(slf.py()).call_method1("set", (slf,))?;
        drop(route);
        slf.borrow_mut().token = Some(token.unbind());
        Ok(())
    }

    fn __exit__(
        &mut self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        _err: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        self.request = None;
        if let Some(token) = self.token.take() {
            self.context.bind(py).call_method1("reset", (token,))?;
        }
        Ok(())
    }
}

pub(super) fn request_context<'py>(shared: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
    if let Some(context) = shared.get_item("_web_dispatch")? {
        return Ok(context);
    }
    let context = shared
        .py()
        .import("contextvars")?
        .call_method1("ContextVar", ("pagermaid_web_dispatch",))?;
    shared.set_item("_web_dispatch", &context)?;
    Ok(context)
}

fn active_route<'py>(context: &Bound<'py, PyAny>, view: &str) -> PyResult<Bound<'py, ActiveRoute>> {
    let denied = || PyPermissionError::new_err("This view requires its original HTTP request");
    let route = context
        .call_method1("get", (context.py().None(),))?
        .downcast_into::<ActiveRoute>()
        .map_err(|_| denied())?;
    if route.borrow().view != view || route.borrow().request.is_none() {
        return Err(denied());
    }
    Ok(route)
}

pub(super) fn current_request<'py>(
    context: &Bound<'py, PyAny>,
    view: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let active = active_route(context, view)?;
    let route = active.borrow();
    Ok(route
        .request
        .as_ref()
        .expect("live route")
        .bind(context.py())
        .clone())
}

pub(super) fn claim_change(context: &Bound<'_, PyAny>, view: &str) -> PyResult<()> {
    let route = active_route(context, view)?;
    if std::mem::replace(&mut route.borrow_mut().submitted, true) {
        return Err(PyPermissionError::new_err("Web change already submitted"));
    }
    Ok(())
}

// Function attributes can be copied by decorators. A registration belongs
// only to the installed function and cannot be constructed by a plugin.
#[pyclass(frozen)]
struct Registration {
    view: &'static str,
    context: Py<PyAny>,
    endpoint: Py<PyAny>,
}

#[pymethods]
impl Registration {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.context)?;
        visit.call(&self.endpoint)
    }
}

const REGISTRATION: &str = "_pagermaid_console_route";

fn register_dispatch(
    views: &Bound<'_, PyDict>,
    endpoint: &Bound<'_, PyAny>,
    view: &'static str,
) -> PyResult<()> {
    let py = views.py();
    let registration = Registration {
        view,
        context: item(views, "_web_dispatch")?.unbind(),
        endpoint: py
            .import("weakref")?
            .call_method1("ref", (endpoint,))?
            .unbind(),
    };
    endpoint.setattr(REGISTRATION, Py::new(py, registration)?)
}

#[pyfunction]
fn enter_route(registration: &Registration, request: &Bound<'_, PyAny>) -> PyResult<ActiveRoute> {
    let py = request.py();
    let endpoint = registration.endpoint.bind(py).call0()?;
    let scope = request.getattr("scope")?.downcast_into::<PyDict>()?;
    if endpoint.is_none()
        || !scope
            .get_item("endpoint")?
            .is_some_and(|matched| matched.is(&endpoint))
        || !item(&scope, "method")?.eq("POST")?
    {
        return Err(denied(request.py(), "Original console route required"));
    }
    Ok(ActiveRoute {
        context: registration.context.clone_ref(py),
        view: registration.view,
        submitted: false,
        request: Some(request.clone().unbind()),
        token: None,
    })
}

fn denied(py: Python<'_>, detail: &str) -> PyErr {
    match py
        .import("fastapi")
        .and_then(|api| api.call_method1("HTTPException", (403, detail)))
    {
        Ok(exc) => PyErr::from_value(exc),
        Err(err) => err,
    }
}

#[pyfunction(signature=(bind, method, path, request, *, token=None, token_ck=None))]
fn native_request<'py>(
    bind: &Bound<'py, PyAny>,
    method: &str,
    path: &str,
    request: &Bound<'py, PyAny>,
    token: Option<&str>,
    token_ck: Option<&str>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = request.py();
    let scope = request.getattr("scope")?.downcast_into::<PyDict>()?;
    let target: String = item(&scope, "path")?.extract()?;
    let raw: Option<Vec<u8>> = scope.call_method1("get", ("raw_path",))?.extract()?;
    let root: String = scope
        .get_item("root_path")?
        .map(|s| s.extract())
        .transpose()?
        .unwrap_or_default();
    if !item(&scope, "method")?.eq(method)?
        || target != path
        || raw.is_some_and(|raw| raw != path.as_bytes())
        || (!root.is_empty() && !target.starts_with(&format!("{}/", root.trim_end_matches('/'))))
    {
        return Err(denied(
            py,
            "Native console request path or method does not match",
        ));
    }
    if token
        .filter(|value| !value.is_empty())
        .or(token_ck.filter(|value| !value.is_empty()))
        .is_none()
    {
        return Err(denied(py, "Native console session required"));
    }
    // Preserve the real ASGI request, including credential source and Origin.
    bind.call1((request,))
}

#[pyfunction]
fn native_result(result: Bound<'_, PyAny>) -> Bound<'_, PyAny> {
    result
}

fn register_native<'py>(
    views: &Bound<'py, PyDict>,
    router: &Bound<'py, PyAny>,
    leaf: &str,
) -> PyResult<()> {
    let endpoints = native_endpoints(leaf);
    if endpoints.is_empty() {
        return Ok(());
    }
    let py = views.py();
    let functions = item(views, "_native_handlers")?.downcast_into::<PyDict>()?;
    let fastapi = py.import("fastapi")?;
    let glue = item(views, WEB)?.getattr("_glue")?;
    let functools = py.import("functools")?;
    let partial = functools.getattr("partial")?;
    let tokens = PyDict::new(py);
    tokens.set_item("token", fastapi.call_method1("Header", (py.None(),))?)?;
    tokens.set_item("token_ck", fastapi.call_method1("Cookie", (py.None(),))?)?;
    let string = py
        .import("typing")?
        .getattr("Optional")?
        .get_item(py.get_type::<pyo3::types::PyString>())?;
    for &(verb, path, name) in endpoints {
        let Some(handler) = functions.get_item(name)? else {
            continue;
        };
        let bind = partial.call(
            (
                wrap_pyfunction!(native_request, py)?,
                item(views, "_native_bind")?,
                verb.to_ascii_uppercase(),
                format!("/pagermaid/api{path}"),
            ),
            Some(&tokens),
        )?;
        let scope = partial.call1((glue.getattr("scoped_dependency")?, &bind))?;
        functools.call_method1("update_wrapper", (&scope, &bind))?;
        scope.setattr("__annotations__", PyDict::new(py))?;
        scope.setattr("__name__", "native_request")?;
        annotate(
            &scope,
            Some(("request", &fastapi.getattr("Request")?)),
            None,
        )?;
        for field in ["token", "token_ck"] {
            annotate(&scope, Some((field, &string)), None)?;
        }
        let options = PyDict::new(py);
        options.set_item(
            "dependencies",
            PyList::new(py, [fastapi.call_method1("Depends", (scope,))?])?,
        )?;
        // A successful parent-authenticated operation is itself a FastAPI
        // dependency. The response function can only return its result.
        let defaults = PyDict::new(py);
        defaults.set_item("result", fastapi.call_method1("Depends", (handler,))?)?;
        let respond = partial.call((wrap_pyfunction!(native_result, py)?,), Some(&defaults))?;
        let endpoint = glue.call_method1("coroutine", (respond,))?;
        endpoint.setattr("__name__", name)?;
        endpoint.setattr("__qualname__", name)?;
        endpoint.setattr("__module__", format!("{API}.{leaf}"))?;
        if sensitive(name) {
            register_dispatch(views, &endpoint, name)?;
        }
        router
            .call_method(verb, (path,), Some(&options))?
            .call1((endpoint,))?;
    }
    Ok(())
}

fn missing(name: &str) -> PyErr {
    // Formatting a lazy module consults __file__ and re-enters __getattr__.
    PyAttributeError::new_err(name.to_owned())
}

fn private_key(module: &Bound<'_, PyModule>) -> PyResult<bool> {
    let key: String = module
        .getattr("Config")?
        .getattr("WEB_SECRET_KEY")?
        .extract()?;
    Ok(key.trim().len() >= 32)
}

fn mount_dependency<'py>(web: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let views = state(web.downcast::<PyModule>()?)?;
    let policy = item(&views, "pagermaid.web.api.utils")?.getattr("_request_policy")?;
    web.py()
        .import("fastapi")?
        .call_method1("Depends", (policy,))
}

fn state<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyDict>> {
    module
        .getattr("_web_views")?
        .downcast_into()
        .map_err(Into::into)
}

fn response_headers(headers: &Bound<'_, PyAny>) -> PyResult<()> {
    headers.set_item("Cache-Control", "no-store")?;
    headers.set_item("Referrer-Policy", "no-referrer")?;
    headers.set_item("X-Content-Type-Options", "nosniff")?;
    headers.set_item("X-Frame-Options", "DENY")
}

#[pyfunction]
fn private_response(response: Bound<'_, PyAny>) -> PyResult<Bound<'_, PyAny>> {
    response_headers(&response.getattr("headers")?)?;
    Ok(response)
}

#[pyfunction]
fn private_error(error: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = error.py();
    let http = py
        .import("starlette.exceptions")?
        .getattr("HTTPException")?;
    let exception = if error.is_instance(&http)? {
        error.clone()
    } else {
        // FastAPI validation errors normally echo the submitted input. Console
        // bodies can contain passwords; return no submitted data or tracebacks.
        let validation = py
            .import("fastapi.exceptions")?
            .getattr("RequestValidationError")?;
        if error.is_instance_of::<PyPermissionError>()
            || (error.is_instance_of::<PyRuntimeError>()
                && error.str()?.to_str()? == "Web management permission denied")
        {
            http.call1((403, "Native console session rejected"))?
        } else if error.is_instance(&validation)? {
            http.call1((422, "Invalid console request"))?
        } else {
            http.call1((503, "Console service unavailable"))?
        }
    };
    let headers = exception.getattr("headers")?;
    let headers = if headers.is_none() {
        PyDict::new(py).into_any()
    } else {
        headers.call_method0("copy")?
    };
    response_headers(&headers)?;
    exception.setattr("headers", headers)?;
    Err(PyErr::from_value(exception))
}

#[pyfunction]
fn handle_request<'py>(
    glue: &Bound<'py, PyAny>,
    original: &Bound<'py, PyAny>,
    scope: &Bound<'py, PyAny>,
    request: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = glue.py();
    let options = PyDict::new(py);
    if !scope.is_none() {
        options.set_item("context", scope.call1((request,))?)?;
    }
    glue.call_method(
        "then",
        (
            original.call1((request,))?,
            wrap_pyfunction!(private_response, py)?,
            wrap_pyfunction!(private_error, py)?,
        ),
        Some(&options),
    )
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn get_route_handler<'py>(
    web: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = web.py();
    let original = py
        .import("fastapi.routing")?
        .getattr("APIRoute")?
        .call_method1("get_route_handler", (instance,))?;
    let glue = web.getattr("_glue")?;
    let partial = py.import("functools")?.getattr("partial")?;
    let endpoint = instance.getattr("endpoint")?;
    let registration = match endpoint.downcast::<PyFunction>() {
        Ok(function) => function
            .getattr("__dict__")?
            .downcast_into::<PyDict>()?
            .get_item(REGISTRATION)?,
        Err(_) => None,
    };
    let scope = if let Some(registration) =
        registration.and_then(|value| value.downcast_into::<Registration>().ok())
    {
        let enter = partial.call1((wrap_pyfunction!(enter_route, py)?, registration))?;
        let manager = py
            .import("contextlib")?
            .call_method1("asynccontextmanager", (glue.getattr("scoped_dependency")?,))?;
        partial.call1((manager, enter))?
    } else {
        py.None().into_bound(py)
    };
    let handle = partial.call1((
        wrap_pyfunction!(handle_request, py)?,
        &glue,
        original,
        scope,
    ))?;
    glue.call_method1("coroutine", (handle,))
}

fn route_class<'py>(web: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    if let Some(cls) = web.dict().get_item("_route_class")? {
        return Ok(cls);
    }
    let py = web.py();
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", WEB)?;
    attrs.set_item(
        "get_route_handler",
        method(
            &web.getattr("_glue")?,
            &wrap_pyfunction!(get_route_handler, web)?,
            false,
        )?,
    )?;
    let cls = class(
        py,
        "ConsoleRoute",
        &py.import("fastapi.routing")?.getattr("APIRoute")?,
        &attrs,
    )?;
    web.dict().call_method1("setdefault", ("_route_class", cls))
}

fn router<'py>(module: &Bound<'py, PyModule>, html: bool) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let views = state(module)?;
    let web = item(&views, WEB)?;
    let name = module.name()?;
    let leaf = name.to_str()?.rsplit('.').next().unwrap();
    let options = PyDict::new(py);
    options.set_item("dependencies", PyList::new(py, [mount_dependency(&web)?])?)?;
    options.set_item("route_class", route_class(web.downcast::<PyModule>()?)?)?;
    options.set_item(
        "default_response_class",
        py.import("fastapi.responses")?.getattr(if html {
            "HTMLResponse"
        } else {
            "JSONResponse"
        })?,
    )?;
    let router = py
        .import("fastapi")?
        .call_method("APIRouter", (), Some(&options))?;
    if !html {
        register_native(&views, &router, leaf)?;
    }
    if leaf != "login" {
        authenticate_extensions(&router, &views)?;
    }
    for &(verb, path, handler) in endpoints(leaf, html) {
        let endpoint = if leaf == "login" {
            let endpoint = super::auth::http_login(module)?;
            register_dispatch(&views, &endpoint, handler)?;
            endpoint
        } else {
            module.getattr(handler)?
        };
        router.call_method1(verb, (path,))?.call1((endpoint,))?;
    }
    if leaf == "login" {
        authenticate_extensions(&router, &views)?;
    }
    Ok(router)
}

fn authenticate_extensions(router: &Bound<'_, PyAny>, views: &Bound<'_, PyDict>) -> PyResult<()> {
    // Replace the list so the earlier include of the public login retains its
    // own request checks. Subsequent plugin endpoints require a console session.
    let deps = router.getattr("dependencies")?.call_method0("copy")?;
    deps.call_method1(
        "append",
        (item(views, "pagermaid.web.api.utils")?.call_method0("authentication")?,),
    )?;
    router.setattr("dependencies", deps)
}

#[pyfunction(pass_module, name = "__getattr__")]
fn leaf_attr<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let path = module.name()?;
    let leaf = path.to_str()?.rsplit('.').next().unwrap();
    if name != "route" && !(name == "html_route" && has_html(leaf)) {
        return Err(missing(name));
    }
    let views = state(module)?;
    let canonical = item(&views, path.to_str()?)?;
    let result = if canonical.is(module) {
        router(module, name == "html_route")?
    } else {
        canonical.getattr(name)?
    };
    module.dict().call_method1("setdefault", (name, result))
}

fn aggregate<'py>(module: &Bound<'py, PyModule>, html: bool) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let views = state(module)?;
    let options = PyDict::new(py);
    let web = item(&views, WEB)?;
    options.set_item("route_class", route_class(web.downcast::<PyModule>()?)?)?;
    options.set_item("dependencies", PyList::new(py, [mount_dependency(&web)?])?)?;
    if !html {
        options.set_item("prefix", "/pagermaid/api")?;
    }
    let base = py
        .import("fastapi")?
        .call_method("APIRouter", (), Some(&options))?;
    for &leaf in LEAVES {
        if !html || has_html(leaf) {
            let module = item(&views, &format!("{API}.{leaf}"))?;
            base.call_method1(
                "include_router",
                (module.getattr(if html { "html_route" } else { "route" })?,),
            )?;
        }
    }
    authenticate_extensions(&base, &views)?;
    Ok(base)
}

#[pyfunction(pass_module, name = "__getattr__")]
fn api_attr<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    let views = state(module)?;
    let object = match name {
        "base_api_router" | "base_html_router" => {
            let canonical = item(&views, API)?;
            if canonical.is(module) {
                aggregate(module, name == "base_html_router")?
            } else {
                canonical.getattr(name)?
            }
        }
        _ => {
            let (leaf, attr) = match name.strip_suffix("_html_route") {
                Some(leaf) if has_html(leaf) => (leaf, "html_route"),
                _ => (
                    name.strip_suffix("_route")
                        .filter(|leaf| LEAVES.contains(leaf))
                        .ok_or_else(|| missing(name))?,
                    "route",
                ),
            };
            item(&views, &format!("{API}.{leaf}"))?.getattr(attr)?
        }
    };
    module.dict().call_method1("setdefault", (name, object))
}

#[pyfunction]
fn static_response<'py>(
    py: Python<'py>,
    content: &str,
    media_type: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let options = PyDict::new(py);
    let headers = PyDict::new(py);
    response_headers(&headers)?;
    headers.set_item("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; form-action 'self'; base-uri 'none'; frame-ancestors 'none'")?;
    options.set_item("headers", headers)?;
    options.set_item("media_type", media_type)?;
    py.import("starlette.responses")?
        .call_method("Response", (content,), Some(&options))
}

#[pyfunction]
fn index(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    py.import("starlette.responses")?
        .call_method1("RedirectResponse", ("/admin",))
}

const ASSETS: &[(&str, &str, &str)] = &[
    (
        "/admin",
        "text/html",
        include_str!("../../../web/assets/admin.html"),
    ),
    (
        "/login",
        "text/html",
        include_str!("../../../web/assets/login.html"),
    ),
    (
        "/pagermaid/assets/console.css",
        "text/css",
        include_str!("../../../web/assets/console.css"),
    ),
    (
        "/pagermaid/assets/admin.js",
        "text/javascript",
        include_str!("../../../web/assets/admin.js"),
    ),
    (
        "/pagermaid/assets/login.js",
        "text/javascript",
        include_str!("../../../web/assets/login.js"),
    ),
    (
        "/pagermaid/assets/http.js",
        "text/javascript",
        include_str!("../../../web/assets/http.js"),
    ),
];

#[pyfunction(pass_module, name = "__init__", text_signature = "($module, self)")]
fn init(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = module.py();
    let options = PyDict::new(py);
    options.set_item("title", "PagerMaid")?;
    // Automatic OpenAPI routes bypass application dependencies and load remote scripts.
    options.set_item("openapi_url", py.None())?;
    options.set_item(
        "dependencies",
        PyList::new(py, [mount_dependency(module)?])?,
    )?;
    instance.setattr(
        "app",
        py.import("fastapi")?
            .call_method("FastAPI", (), Some(&options))?,
    )?;
    instance.setattr("web_server", py.None())?;
    instance.setattr("web_server_task", py.None())?;
    instance.setattr(
        "shutdown_event",
        py.import("asyncio")?.call_method0("Event")?,
    )?;
    instance.setattr(
        "_configure_lock",
        py.import("threading")?.call_method0("RLock")?,
    )?;
    instance.setattr("_configured", false)
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn init_web(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    let lock = instance.getattr("_configure_lock")?;
    lock.call_method0("acquire")?;
    let result = configure(module, instance);
    lock.call_method0("release")?;
    result
}

fn configure(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    let host = module
        .getattr("Config")?
        .getattr("WEB_HOST")?
        .extract::<String>()?;
    guard_bind(module, instance, &host)?;
    if instance.getattr("_configured")?.is_truthy()? {
        return Ok(());
    }
    let py = module.py();
    let api = item(&state(module)?, API)?;
    let app = instance.getattr("app")?;
    // Build all dependencies and the combined router before changing the app.
    let routes = py.import("fastapi")?.call_method0("APIRouter")?;
    for name in ["base_api_router", "base_html_router"] {
        routes.call_method1("include_router", (api.getattr(name)?,))?;
    }
    let settings = PyDict::new(py);
    settings.set_item("include_in_schema", false)?;
    routes
        .call_method("get", ("/",), Some(&settings))?
        .call1((wrap_pyfunction!(index, py)?,))?;
    let partial = py.import("functools")?.getattr("partial")?;
    let respond = wrap_pyfunction!(static_response, py)?;
    for &(path, mime, src) in ASSETS {
        let endpoint = partial.call1((&respond, src, mime))?;
        routes
            .call_method("get", (path,), Some(&settings))?
            .call1((endpoint,))?;
    }
    app.call_method1("include_router", (routes,))?;
    instance.setattr("_configured", true)
}

#[pyfunction(
    pass_module,
    name = "_guard_bind",
    text_signature = "($module, self, host)"
)]
fn guard_bind(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    host: &str,
) -> PyResult<()> {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let local = host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback());
    if !local {
        instance
            .getattr("app")?
            .getattr("state")?
            .setattr("requires_private_web_key", true)?;
        if !private_key(module)? {
            return Err(PyValueError::new_err(PRIVATE_BIND));
        }
    }
    Ok(())
}

fn lifecycle_call<'py>(module: &Bound<'py, PyModule>, method: &str) -> PyResult<Bound<'py, PyAny>> {
    let call = module
        .getattr("_bridge")
        .and_then(|bridge| bridge.getattr("wire"))
        .and_then(|wire| wire.getattr(method))
        .map_err(|error| {
            if error.is_instance_of::<PyAttributeError>(module.py()) {
                PyPermissionError::new_err("Web lifecycle requires the current managed Rust host")
            } else {
                error
            }
        })?;
    call.call0()
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn start<'py>(
    module: &Bound<'py, PyModule>,
    instance: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if !module
        .getattr("Config")?
        .getattr("WEB_ENABLE")?
        .is_truthy()?
    {
        return Ok(module.py().None().into_bound(module.py()));
    }
    init_web(module, instance)?;
    lifecycle_call(module, "web_start")
}

#[pyfunction(pass_module, text_signature = "($module, self)")]
fn stop(module: &Bound<'_, PyModule>, instance: &Bound<'_, PyAny>) -> PyResult<()> {
    if module
        .getattr("Config")?
        .getattr("WEB_ENABLE")?
        .is_truthy()?
    {
        lifecycle_call(module, "web_stop")?;
    }
    instance.getattr("shutdown_event")?.call_method0("set")?;
    Ok(())
}

fn web_type<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let glue = module.getattr("_glue")?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", WEB)?;
    attrs.set_item("__doc__", "Plugin FastAPI view of the instance. The host may declare app.state.requires_private_web_key=False for a verified loopback listener. The Rust supervisor owns the listener. Its start and stop operations require the current worker and an active account-owner callback.")?;
    let init = constructor(&glue, &wrap_pyfunction!(init, module)?)?;
    init.setattr("__qualname__", "Web.__init__")?;
    attrs.set_item("__init__", init)?;
    for (function, asynchronous) in [
        (wrap_pyfunction!(init_web, module)?, false),
        (wrap_pyfunction!(guard_bind, module)?, false),
        (wrap_pyfunction!(start, module)?, true),
        (wrap_pyfunction!(stop, module)?, false),
    ] {
        let name = function.getattr("__name__")?;
        let callable = method(&glue, &function, asynchronous)?;
        callable.setattr("__qualname__", format!("Web.{name}"))?;
        attrs.set_item(name, callable)?;
    }
    class(
        py,
        "Web",
        &py.import("builtins")?.getattr("object")?,
        &attrs,
    )
}

#[pyfunction(pass_module, name = "__getattr__")]
fn web_attr<'py>(module: &Bound<'py, PyModule>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    if !matches!(name, "Web" | "web") {
        return Err(missing(name));
    }
    let canonical = item(&state(module)?, WEB)?;
    let object = if !canonical.is(module) {
        canonical.getattr(name)?
    } else if name == "Web" {
        module.py().import("fastapi")?;
        web_type(module)?
    } else {
        module.getattr("Web")?.call0()?
    };
    module.dict().call_method1("setdefault", (name, object))
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<()> {
    let py = modules.py();
    let web = item(modules, WEB)?.downcast_into::<PyModule>()?;
    let api = item(modules, API)?.downcast_into::<PyModule>()?;
    let views = match shared.get_item("_legacy_web_routers")? {
        Some(canonical) => canonical.downcast_into::<PyDict>()?,
        None => PyDict::new(py),
    };
    let first = views.is_empty();
    if first {
        views.set_item("_web_dispatch", request_context(shared)?)?;
        views.set_item("_native_handlers", PyDict::new(py))?;
        views.set_item("_native_bind", api.getattr("_management_request")?)?;
    }
    export(&web, &item(modules, "pagermaid.config")?, &["Config"])?;
    api.setattr("__doc__", "Instance queries and account-page templates use the worker login session. Management and Telegram sign-in at their canonical /pagermaid/api paths require the running native console's own credential. This includes remote plugin changes, application update and restart.")?;
    export(
        &api,
        &item(modules, "pagermaid.web.api.utils")?,
        &["authentication"],
    )?;
    api.setattr(
        "__all__",
        ["authentication", "base_api_router", "base_html_router"],
    )?;
    web.setattr("_glue", glue)?;
    for &leaf in LEAVES {
        let path = format!("{API}.{leaf}");
        let module = match modules.get_item(&path)? {
            Some(module) => module.downcast_into::<PyModule>()?,
            None => {
                let module = new_module(py, &path)?;
                insert_module(modules, &module)?;
                module
            }
        };
        if first {
            views.set_item(&path, &module)?;
            // Capture the installed typed implementations before any plugin
            // sees the module; later monkeypatches must not replace an auth check.
            let handlers = item(&views, "_native_handlers")?;
            for &(_, _, name) in native_endpoints(leaf) {
                if let Some(handler) = module.dict().get_item(name)? {
                    handlers.set_item(name, handler)?;
                }
            }
        }
        if !module.dict().contains("_web_views")? {
            module.setattr("_web_views", &views)?;
            module.add_function(wrap_pyfunction!(leaf_attr, &module)?)?;
        }
    }
    if first {
        views.set_item(WEB, &web)?;
        views.set_item(API, &api)?;
        views.set_item(
            "pagermaid.web.api.utils",
            item(modules, "pagermaid.web.api.utils")?,
        )?;
        shared.set_item("_legacy_web_routers", &views)?;
    }
    web.setattr("_web_views", &views)?;
    api.setattr("_web_views", views)?;
    api.add_function(wrap_pyfunction!(api_attr, &api)?)?;
    web.add_function(wrap_pyfunction!(web_attr, &web)?)
}
