use super::*;

fn fixture<'py>(py: Python<'py>, bind: &str) -> PyResult<Bound<'py, PyDict>> {
    let modules = PyDict::new(py);
    let shared = PyDict::new(py);
    let glue = new_module(py, "_web_auth_test_async")?;
    py.run(
        pyo3::ffi::c_str!(include_str!("../../../../../compat/python/async_bridge.py")),
        Some(&glue.dict()),
        None,
    )?;
    let config = new_module(py, "pagermaid.config")?;
    let values = PyDict::new(py);
    values.set_item("WEB_HOST", bind)?;
    values.set_item(
        "WEB_SECRET_KEY",
        py.import("secrets")?.call_method1("token_urlsafe", (48,))?,
    )?;
    values.set_item("WEB_ORIGINS", vec!["*", "https://trusted.invalid"])?;
    values.set_item("WEB_SECURE_COOKIES", false)?;
    let settings = py
        .import("types")?
        .call_method("SimpleNamespace", (), Some(&values))?;
    config.setattr("Config", &settings)?;
    insert_module(&modules, &config)?;
    let version = new_module(py, "pagermaid.version")?;
    version.setattr("pgm_version_code", 1514)?;
    insert_module(&modules, &version)?;
    install(py, &modules, &shared, glue.as_any())?;
    let login = item(&modules, LOGIN)?;
    let utils = item(&modules, UTILS)?;
    // Both legacy dialects obtain the same model, functions and signer.
    let second = PyDict::new(py);
    install(py, &second, &shared, glue.as_any())?;
    assert!(login.is(&item(&second, LOGIN)?));
    assert!(utils.is(&item(&second, UTILS)?));
    // Mount the same private HTTP adapter as the plugin router, including
    // the APIRoute that binds and releases the actual ASGI request.
    let web = new_module(py, "pagermaid.web")?;
    let api = new_module(py, "pagermaid.web.api")?;
    api.setattr("_management_request", py.None())?;
    insert_module(&modules, &web)?;
    insert_module(&modules, &api)?;
    super::super::routes::install(&modules, &shared, glue.as_any())?;
    let globals = PyDict::new(py);
    globals.set_item("login", login)?;
    globals.set_item("utils", utils)?;
    globals.set_item("config", settings)?;
    Ok(globals)
}

#[test]
fn installing_auth_and_reading_the_model_without_fastapi() {
    crate::run_embedded_test(|py| {
        let sys = py.import("sys")?.getattr("modules")?;
        let unavailable = PyDict::new(py);
        unavailable.set_item("fastapi", py.None())?;
        let blocker = py
            .import("unittest.mock")?
            .getattr("patch")?
            .call_method1("dict", (&sys, unavailable))?;
        blocker.call_method0("__enter__")?;
        let result = fixture(py, "127.0.0.1").and_then(|scope| {
            py.run(
                pyo3::ffi::c_str!(
                    r#"
from inspect import signature
assert login.UserModel.__module__ == 'pagermaid.web.api.login'
assert login.UserModel().password is None
assert login.UserModel(password="").password == ""
assert str(signature(utils.create_token)) == "()"
assert str(signature(utils.authentication)) == "()"
assert 'login' not in vars(login) and '_request_policy' not in vars(utils)
for call in (utils.authentication, lambda: login.login, lambda: utils._request_policy):
    try:
        call()
    except ModuleNotFoundError as exc:
        assert exc.name == "fastapi"
    else:
        raise AssertionError("missing optional FastAPI")
assert 'login' not in vars(login) and '_request_policy' not in vars(utils)
"#
                ),
                Some(&scope),
                None,
            )
        });
        blocker.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
        result
    });
}

#[test]
fn sessions_expire_at_the_deadline() {
    let signer = Signer::new().unwrap();
    let at = now().unwrap();
    let token = signer.issue(at + TTL).unwrap();
    assert_eq!(signer.expiration(&token, at), Some(at + TTL));
    assert_eq!(signer.expiration(&token, at + TTL), None);
    assert_eq!(signer.expiration(&signer.issue(at - 1).unwrap(), at), None);
}

#[test]
#[ignore = "requires the optional FastAPI runtime"]
fn real_fastapi_requests_check_sessions_binding_origins_and_revocation() {
    crate::run_embedded_test(|py| {
        let globals = fixture(py, "127.0.0.1")?;
        let public = fixture(py, "0.0.0.0")?;
        globals.set_item("public", &public)?;
        let console = item(&globals, "login")?
            .getattr("_console")?
            .downcast_into::<Console>()?;
        let secret: String = item(&globals, "config")?
            .getattr("WEB_SECRET_KEY")?
            .extract()?;
        let signer = console.get().signer(&secret)?;
        let start = now()?;
        // Use the normal issuer and this fixture's own random key for an
        // already-expired session, without a configurable production clock.
        globals.set_item("expired", signer.issue(start - 10)?)?;
        globals.set_item("short_session", signer.issue(start + 120)?)?;
        py.run(
            pyo3::ffi::c_str!(include_str!("../../../tests/fixtures/web_auth.py")),
            Some(&globals),
            None,
        )?;
        let expected_exp = signer
            .expiration(&item(&globals, "issued")?.extract::<String>()?, start)
            .unwrap();
        assert!((start + TTL..=now()? + TTL).contains(&expected_exp));
        assert_eq!(
            signer.expiration(&item(&globals, "reissued")?.extract::<String>()?, start),
            Some(expected_exp)
        );
        assert_eq!(
            signer.expiration(
                &item(&globals, "short_reissued")?.extract::<String>()?,
                start
            ),
            Some(start + 120)
        );
        Ok(())
    });
}
