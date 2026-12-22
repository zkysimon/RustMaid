//! Instance-local console sessions for the plugin-scoped FastAPI adapters.
use std::{
    net::{IpAddr, Ipv6Addr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use http::{uri::Authority, Uri};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use pyo3::{
    exceptions::PyRuntimeError,
    prelude::*,
    types::{PyDict, PyModule, PyString},
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{class, insert_module, item, new_module};

const LOGIN: &str = "pagermaid.web.api.login";
const UTILS: &str = "pagermaid.web.api.utils";
const TTL: u64 = 30 * 60;
const DENIED: &str = "登录验证失败或已失效，请重新登录";

fn http_error(py: Python<'_>, status: u16, detail: &str) -> PyErr {
    match py
        .import("fastapi")
        .and_then(|api| api.call_method1("HTTPException", (status, detail)))
    {
        Ok(error) => PyErr::from_value(error),
        Err(error) => error,
    }
}

fn now() -> PyResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| PyRuntimeError::new_err("System clock unavailable"))
}

fn loopback(host: &str) -> bool {
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| IpAddr::V6(ip).to_canonical().is_loopback());
    }
    host.strip_suffix('.')
        .unwrap_or(host)
        .eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn authority(raw: &str) -> Option<Authority> {
    let authority: Authority = raw.parse().ok()?;
    let host = authority.host();
    if host.is_empty()
        || raw.contains('@')
        || (raw.len() > host.len() && authority.port_u16().is_none())
    {
        return None;
    }
    Some(authority)
}

fn origin(raw: &str) -> Option<(String, Authority)> {
    let uri: Uri = raw.parse().ok()?;
    let scheme = uri.scheme_str()?;
    if raw.contains('#')
        || !matches!(scheme, "http" | "https")
        || !matches!(uri.path(), "" | "/")
        || uri.query().is_some()
    {
        return None;
    }
    Some((scheme.to_owned(), authority(uri.authority()?.as_str())?))
}

fn header(headers: &Bound<'_, PyAny>, name: &str) -> PyResult<Option<String>> {
    let mut values: Vec<String> = headers.call_method1("getlist", (name,))?.extract()?;
    if values.len() > 1 {
        return Err(http_error(
            headers.py(),
            403,
            "Ambiguous console request headers",
        ));
    }
    Ok(values.pop())
}

fn address(scope: &Bound<'_, PyDict>, name: &str) -> PyResult<Option<String>> {
    match scope.get_item(name)?.filter(|v| !v.is_none()) {
        Some(pair) => pair.get_item(0)?.extract().map(Some),
        None => Ok(None),
    }
}

// ASGI reports the accepted connection's destination, which may be loopback
// even on a wildcard listener. Only the host application's pinned listener
// policy can attest a loopback bind. The remote request cannot supply it.
fn declared_loopback(scope: &Bound<'_, PyDict>) -> PyResult<bool> {
    let Some(app) = scope.get_item("app")? else {
        return Ok(false);
    };
    if !app.hasattr("state")? {
        return Ok(false);
    }
    let state = app.getattr("state")?;
    let mut declared = false;
    for flag in ["requires_private_web_key", "public_bind"] {
        if state.hasattr(flag)? {
            let value = state.getattr(flag)?;
            if value.extract::<bool>().ok() != Some(false) {
                return Ok(false);
            }
            declared = true;
        }
    }
    Ok(declared)
}

#[derive(Serialize, Deserialize)]
struct Claims {
    exp: u64,
    jti: String,
}

// The worker verifier accepts only sessions issued by this instance. Even a
// private console password is never used as a signing key for another service.
struct Signer([u8; 32]);

impl Signer {
    fn new() -> PyResult<Self> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes)
            .map_err(|_| PyRuntimeError::new_err("Console signing key unavailable"))?;
        Ok(Self(bytes))
    }

    fn issue(&self, exp: u64) -> PyResult<String> {
        let mut id = [0; 16];
        getrandom::fill(&mut id)
            .map_err(|_| PyRuntimeError::new_err("Console session ID unavailable"))?;
        let claims = Claims {
            exp,
            jti: format!("{:032x}", u128::from_be_bytes(id)),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&self.0),
        )
        .map_err(|_| PyRuntimeError::new_err("Could not issue console session"))
    }

    fn expiration(&self, token: &str, at: u64) -> Option<u64> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        let exp = decode::<Claims>(token, &DecodingKey::from_secret(&self.0), &validation)
            .ok()?
            .claims
            .exp;
        (exp > at).then_some(exp)
    }
}

// A copied asyncio context must lose its issuing permission when the
// authenticated FastAPI dependency closes, including cancellation.
#[pyclass(frozen)]
struct Grant {
    request: Py<PyAny>,
    signer: Arc<Signer>,
    exp: AtomicU64,
}

#[pyclass]
struct GrantScope {
    context: Py<PyAny>,
    grant: Py<Grant>,
    token: Option<Py<PyAny>>,
}

#[pymethods]
impl GrantScope {
    fn __enter__(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.token.is_some() || self.grant.get().exp.load(Ordering::Acquire) <= now()? {
            return Err(http_error(py, 400, DENIED));
        }
        self.token = Some(
            self.context
                .bind(py)
                .call_method1("set", (self.grant.bind(py),))?
                .unbind(),
        );
        Ok(())
    }

    fn __exit__(
        &mut self,
        py: Python<'_>,
        _ty: &Bound<'_, PyAny>,
        _error: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        self.grant.get().exp.store(0, Ordering::Release);
        if let Some(token) = self.token.take() {
            self.context.bind(py).call_method1("reset", (token,))?;
        }
        Ok(())
    }
}

struct CheckedRequest {
    signer: Arc<Signer>,
    password: String,
    secure_cookie: bool,
}

#[pyclass(frozen)]
struct Console {
    config: Py<PyAny>,
    version: u32,
    glue: Py<PyAny>,
    context: Py<PyAny>,
    routed: Py<PyAny>,
    public_at_install: bool,
    signer: Mutex<Option<(String, Arc<Signer>)>>,
}

impl Console {
    fn active_grant<'py>(&self, py: Python<'py>) -> PyResult<(Bound<'py, Grant>, u64)> {
        let active = self.context.bind(py).call_method1("get", (py.None(),))?;
        let grant = active
            .downcast_into::<Grant>()
            .map_err(|_| http_error(py, 403, "Authenticated console request required"))?;
        let exp = grant.get().exp.load(Ordering::Acquire);
        if exp <= now()? {
            return Err(http_error(py, 400, DENIED));
        }
        let password: String = self.config.bind(py).getattr("WEB_SECRET_KEY")?.extract()?;
        if !Arc::ptr_eq(&grant.get().signer, &self.signer(&password)?) {
            return Err(http_error(py, 400, DENIED));
        }
        Ok((grant, exp))
    }

    fn signer(&self, password: &str) -> PyResult<Arc<Signer>> {
        let mut state = self
            .signer
            .lock()
            .map_err(|_| PyRuntimeError::new_err("Console session state unavailable"))?;
        if let Some((current, signer)) = &*state {
            if current == password {
                return Ok(Arc::clone(signer));
            }
        }
        let signer = Arc::new(Signer::new()?);
        *state = Some((password.to_owned(), Arc::clone(&signer)));
        Ok(signer)
    }

    fn check_request(
        &self,
        request: &Bound<'_, PyAny>,
        allow_header_origin: bool,
    ) -> PyResult<CheckedRequest> {
        let py = request.py();
        let config = self.config.bind(py);
        let password: String = config.getattr("WEB_SECRET_KEY")?.extract()?;
        let signer = self.signer(&password)?;
        let private = password.trim().len() >= 32;
        let scope = request.getattr("scope")?.downcast_into::<PyDict>()?;
        if item(&scope, "type")?.extract::<String>()? != "http" {
            return Err(http_error(py, 403, "HTTP console request required"));
        }
        let headers = request.getattr("headers")?;
        let host = header(&headers, "host")?
            .as_deref()
            .and_then(authority)
            .ok_or_else(|| http_error(py, 403, "Valid Host required"))?;
        if !private {
            let bind: String = config.getattr("WEB_HOST")?.extract()?;
            if self.public_at_install
                || !loopback(&bind)
                || !declared_loopback(&scope)?
                || !address(&scope, "server")?.is_some_and(|server| loopback(&server))
            {
                return Err(http_error(
                    py,
                    503,
                    "Public console requires a private WEB_SECRET_KEY of at least 32 bytes",
                ));
            }
            let local_peer = address(&scope, "client")?
                .and_then(|peer| peer.parse::<IpAddr>().ok())
                .is_some_and(|ip| ip.to_canonical().is_loopback());
            if !local_peer || !loopback(host.host()) {
                return Err(http_error(py, 403, "Loopback client and host required"));
            }
            // A loopback reverse proxy is not a trusted local browser.
            for name in [
                "forwarded",
                "via",
                "x-forwarded-for",
                "x-forwarded-host",
                "x-forwarded-proto",
                "x-real-ip",
            ] {
                if headers.contains(name)? {
                    return Err(http_error(py, 403, "Direct loopback connection required"));
                }
            }
        }
        let scheme: String = item(&scope, "scheme")?.extract()?;
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(http_error(py, 403, "HTTP console request required"));
        }
        let secure_cookie =
            scheme == "https" || config.getattr("WEB_SECURE_COOKIES")?.is_truthy()?;
        let fetch_site = header(&headers, "sec-fetch-site")?;
        if let Some(value) = header(&headers, "origin")? {
            let (origin_scheme, origin_host) =
                origin(&value).ok_or_else(|| http_error(py, 403, "Origin not allowed"))?;
            let same = origin_scheme == if secure_cookie { "https" } else { "http" }
                && origin_host == host;
            if !same {
                let origins: Vec<String> = config.getattr("WEB_ORIGINS")?.extract()?;
                let trusted = origins.contains(&value);
                let wildcard = allow_header_origin
                    && origins.iter().any(|o| o == "*")
                    && header(&headers, "token")?.is_some_and(|token| !token.is_empty());
                if !private || !(trusted || wildcard) {
                    return Err(http_error(py, 403, "Origin not allowed"));
                }
            }
        } else if fetch_site.as_deref() == Some("cross-site") {
            return Err(http_error(py, 403, "Origin not allowed"));
        }
        Ok(CheckedRequest {
            signer,
            password,
            secure_cookie,
        })
    }
}

#[pymethods]
impl Console {
    fn _request_policy(&self, request: &Bound<'_, PyAny>) -> PyResult<()> {
        self.check_request(request, true).map(|_| ())
    }

    fn authentication<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let api = py.import("fastapi")?;
        let checker = slf.getattr("check")?;
        let functools = py.import("functools")?;
        let generator = slf.borrow().glue.bind(py).getattr("scoped_dependency")?;
        let bound = functools.call_method1("partial", (generator, &checker))?;
        let check = functools.call_method1("update_wrapper", (bound, checker))?;
        let optional_str = py
            .import("typing")?
            .getattr("Optional")?
            .get_item(py.get_type::<PyString>())?;
        let dependency = typed(
            &check,
            UTILS,
            "inner",
            &[
                ("request", api.getattr("Request")?, None),
                (
                    "token",
                    optional_str.clone(),
                    Some(api.call_method1("Header", (py.None(),))?),
                ),
                (
                    "token_ck",
                    optional_str,
                    Some(api.call_method1("Cookie", (py.None(),))?),
                ),
            ],
        )?;
        api.call_method1("Depends", (dependency,))
    }

    #[pyo3(signature = (request, token=None, token_ck=None))]
    fn check<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'py, PyAny>,
        token: Option<&str>,
        token_ck: Option<&str>,
    ) -> PyResult<GrantScope> {
        let header_token = token.filter(|s| !s.is_empty());
        let checked = self.check_request(request, header_token.is_some())?;
        let at = now()?;
        let exp = header_token
            .or(token_ck)
            .and_then(|value| checked.signer.expiration(value, at))
            .ok_or_else(|| http_error(py, 400, DENIED))?;
        Ok(GrantScope {
            context: self.context.clone_ref(py),
            grant: Py::new(
                py,
                Grant {
                    // The request is owned by ASGI. Retaining a copied context
                    // must not retain its body, credentials or transport.
                    request: py
                        .import("weakref")?
                        .call_method1("ref", (request,))?
                        .unbind(),
                    signer: checked.signer,
                    exp: AtomicU64::new(exp),
                },
            )?,
            token: None,
        })
    }

    fn create_token(&self, py: Python<'_>) -> PyResult<String> {
        let (grant, exp) = self.active_grant(py)?;
        grant.get().signer.issue(exp)
    }

    fn login<'py>(&self, user: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = user.py();
        let (grant, _) = self.active_grant(py)?;
        let request = grant.get().request.bind(py).call0()?;
        if request.is_none() {
            return Err(http_error(py, 403, "Console request no longer available"));
        }
        self.login_response(user, &request)
    }

    fn _http_login<'py>(
        &self,
        user: &Bound<'py, PyAny>,
        request: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let actual = super::routes::current_request(self.routed.bind(user.py()), "login")
            .map_err(|_| http_error(user.py(), 403, "Original console request required"))?;
        if !actual.is(request) {
            return Err(http_error(
                user.py(),
                403,
                "Original console request required",
            ));
        }
        self.login_response(user, request)
    }
}

impl Console {
    fn login_response<'py>(
        &self,
        user: &Bound<'py, PyAny>,
        request: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = user.py();
        let checked = self.check_request(request, false)?;
        let password: Option<String> = user.getattr("password")?.extract()?;
        let body = PyDict::new(py);
        if !checked.password.is_empty()
            && !password
                .is_some_and(|p| bool::from(p.as_bytes().ct_eq(checked.password.as_bytes())))
        {
            body.set_item("status", -100)?;
            body.set_item("msg", "登录失败，请重新输入密钥")?;
            return Ok(body.into_any());
        }
        let token = checked.signer.issue(now()? + TTL)?;
        let data = PyDict::new(py);
        data.set_item("version", self.version)?;
        data.set_item("token", &token)?;
        body.set_item("status", 0)?;
        body.set_item("msg", "登录成功")?;
        body.set_item("data", data)?;
        let response = py
            .import("fastapi.responses")?
            .call_method1("JSONResponse", (body,))?;
        let headers = response.getattr("headers")?;
        headers.set_item("cache-control", "no-store")?;
        headers.set_item("referrer-policy", "no-referrer")?;
        let cookie = PyDict::new(py);
        cookie.set_item("max_age", TTL)?;
        cookie.set_item("expires", TTL)?;
        cookie.set_item("httponly", true)?;
        cookie.set_item("samesite", "strict")?;
        cookie.set_item("secure", checked.secure_cookie)?;
        response.call_method("set_cookie", ("token_ck", token), Some(&cookie))?;
        Ok(response)
    }
}

// FastAPI inspects the real signature for injection and OpenAPI generation.
fn typed<'py>(
    function: &Bound<'py, PyAny>,
    module: &str,
    name: &str,
    fields: &[(&str, Bound<'py, PyAny>, Option<Bound<'py, PyAny>>)],
) -> PyResult<Bound<'py, PyAny>> {
    let py = function.py();
    let signature = py
        .import("inspect")?
        .call_method1("signature", (function,))?;
    let parameters = signature.getattr("parameters")?.call_method0("copy")?;
    let annotations = PyDict::new(py);
    for (name, annotation, default) in fields {
        let options = PyDict::new(py);
        options.set_item("annotation", annotation)?;
        if let Some(default) = default {
            options.set_item("default", default)?;
        }
        let parameter = parameters
            .get_item(name)?
            .call_method("replace", (), Some(&options))?;
        parameters.set_item(name, parameter)?;
        annotations.set_item(name, annotation)?;
    }
    let options = PyDict::new(py);
    options.set_item("parameters", parameters.call_method0("values")?)?;
    function.setattr(
        "__signature__",
        signature.call_method("replace", (), Some(&options))?,
    )?;
    function.setattr("__annotations__", annotations)?;
    function.setattr("__module__", module)?;
    function.setattr("__qualname__", name)?;
    function.setattr("__name__", name)?;
    Ok(function.clone())
}

#[pyfunction]
fn login_handler<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let console = module.getattr("_console")?.downcast_into::<Console>()?;
    let py = module.py();
    // As in the historical module, resolving the Web function needs FastAPI.
    py.import("fastapi")?;
    let handler = console
        .get()
        .glue
        .bind(py)
        .call_method1("coroutine", (console.getattr("login")?,))?;
    typed(
        &handler,
        LOGIN,
        "login",
        &[("user", module.getattr("UserModel")?, None)],
    )
}

// Only the HTTP route uses Request injection. Its adapter and the public
// plugin function feed the same policy, password check and session issuer.
pub(super) fn http_login<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let console = module.getattr("_console")?.downcast_into::<Console>()?;
    let py = module.py();
    let handler = console
        .get()
        .glue
        .bind(py)
        .call_method1("coroutine", (console.getattr("_http_login")?,))?;
    typed(
        &handler,
        LOGIN,
        "login",
        &[
            ("user", module.getattr("UserModel")?, None),
            ("request", py.import("fastapi")?.getattr("Request")?, None),
        ],
    )
}

#[pyfunction]
fn policy_handler<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let console = module.getattr("_console")?.downcast_into::<Console>()?;
    let py = module.py();
    let handler = console
        .get()
        .glue
        .bind(py)
        .call_method1("coroutine", (console.getattr("_request_policy")?,))?;
    typed(
        &handler,
        UTILS,
        "_request_policy",
        &[("request", py.import("fastapi")?.getattr("Request")?, None)],
    )
}

pub(super) fn install<'py>(
    py: Python<'py>,
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<()> {
    if let (Some(utils), Some(login)) = (shared.get_item(UTILS)?, shared.get_item(LOGIN)?) {
        modules.set_item(UTILS, utils)?;
        return modules.set_item(LOGIN, login);
    }
    let config = item(modules, "pagermaid.config")?.getattr("Config")?;
    let public_at_install = !loopback(&config.getattr("WEB_HOST")?.extract::<String>()?);
    let console = Bound::new(
        py,
        Console {
            config: config.unbind(),
            version: item(modules, "pagermaid.version")?
                .getattr("pgm_version_code")?
                .extract()?,
            glue: glue.clone().unbind(),
            context: py
                .import("contextvars")?
                .call_method1("ContextVar", ("pagermaid_console_session",))?
                .unbind(),
            routed: super::routes::request_context(shared)?.unbind(),
            public_at_install,
            signer: Mutex::new(None),
        },
    )?;
    let utils = new_module(py, UTILS)?;
    utils.setattr("ALGORITHM", "HS256")?;
    utils.setattr("TOKEN_EXPIRE_MINUTES", TTL / 60)?;
    for name in ["authentication", "create_token"] {
        let function = glue.call_method1("function_adapter", (console.getattr(name)?,))?;
        function.setattr("__module__", UTILS)?;
        function.setattr("__qualname__", name)?;
        utils.setattr(name, function)?;
    }

    let login = new_module(py, LOGIN)?;
    let fields = PyDict::new(py);
    fields.set_item("__module__", LOGIN)?;
    fields.set_item(
        "password",
        (
            py.import("typing")?
                .getattr("Optional")?
                .get_item(py.get_type::<PyString>())?,
            py.None(),
        ),
    )?;
    login.setattr(
        "UserModel",
        py.import("pydantic")?
            .call_method("create_model", ("UserModel",), Some(&fields))?,
    )?;
    // Cached properties coexist with the router module's __getattr__. Worker
    // startup and the login schema do not import the optional ASGI framework.
    let cached_property = py.import("functools")?.getattr("cached_property")?;
    for (module, module_type, name, factory) in [
        (
            login,
            "LoginModule",
            "login",
            wrap_pyfunction!(login_handler, py)?,
        ),
        (
            utils,
            "ConsoleUtilsModule",
            "_request_policy",
            wrap_pyfunction!(policy_handler, py)?,
        ),
    ] {
        module.setattr("_console", &console)?;
        let attrs = PyDict::new(py);
        attrs.set_item(name, cached_property.call1((factory,))?)?;
        module.setattr(
            "__class__",
            class(py, module_type, py.get_type::<PyModule>().as_any(), &attrs)?,
        )?;
        insert_module(modules, &module)?;
        shared.set_item(module.name()?, &module)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
