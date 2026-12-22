use super::*;
use pyo3::exceptions::{PyFileNotFoundError, PyPermissionError};
use serde_json::{json, Value};
use std::fs;

fn python_value<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    py.import("json")?
        .call_method1("loads", (value.to_string(),))
}

#[test]
fn scoped_web_imports_await_live_wire_queries_for_both_dialects() {
    crate::run_embedded_test(exercise);
}

fn exercise(py: Python<'_>) -> PyResult<()> {
    let asyncio = py.import("asyncio")?;
    let event_loop = asyncio.call_method0("new_event_loop")?;
    asyncio.call_method1("set_event_loop", (&event_loop,))?;
    let inspect = py.import("inspect")?;
    let mock = py.import("unittest.mock")?;
    let instance = tempfile::tempdir()?;
    // Keep parent policy separate from the worker's files so a local lookup
    // cannot accidentally satisfy a query in this test.
    let parent_data = tempfile::tempdir()?;
    let policy = pagermaid_services::Services::open(parent_data.path()).unwrap();
    let shared = PyDict::new(py);
    for dialect in ["pyro", "modify"] {
        let bridge = mock.call_method0("Mock")?;
        let wire = bridge.getattr("wire")?.getattr("framework")?;
        let modules =
            crate::service_modules(py, instance.path(), &bridge, dialect, &shared)?.into_bound(py);
        let web = item(&modules, "pagermaid")?.getattr("web")?;
        let api = web.getattr("api")?;
        for leaf in ["help", "status", "plugin", "command_alias", "ignore_groups"] {
            assert!(api
                .getattr(leaf)?
                .is(&item(&modules, &format!("pagermaid.web.api.{leaf}"))?));
        }
        assert!(web
            .getattr("html")?
            .is(&item(&modules, "pagermaid.web.html")?));
        check_templates(py, &web.getattr("html")?, instance.path())?;
        wire.call_method0("assert_not_called")?;

        let check = |leaf: &str,
                     name: &str,
                     method: &str,
                     reply: Value,
                     expected: Value,
                     message: Option<&str>|
         -> PyResult<()> {
            wire.call_method0("reset_mock")?;
            let future = event_loop.call_method0("create_future")?;
            let raw = python_value(py, &reply)?;
            event_loop.call_method1("call_soon", (future.getattr("set_result")?, &raw))?;
            wire.setattr("return_value", future)?;
            let function = api.getattr(leaf)?.getattr(name)?;
            assert!(inspect
                .call_method1("iscoroutinefunction", (&function,))?
                .is_truthy()?);
            assert_eq!(function.getattr("__name__")?.extract::<String>()?, name);
            let call = if let Some(message) = message {
                assert_eq!(
                    inspect
                        .call_method1("signature", (&function,))?
                        .str()?
                        .to_str()?,
                    "(message: str)"
                );
                let kwargs = PyDict::new(py);
                kwargs.set_item("message", message)?;
                function.call((), Some(&kwargs))?
            } else {
                function.call0()?
            };
            wire.call_method0("assert_not_called")?;
            let result = event_loop.call_method1("run_until_complete", (call,))?;
            wire.call_method1(
                "assert_called_once_with",
                ("query", method, PyDict::new(py)),
            )?;
            assert!(result.eq(python_value(py, &expected)?)?, "{name}: {result}");
            assert!(
                raw.eq(python_value(py, &reply)?)?,
                "{name} changed the source records"
            );
            Ok(())
        };
        let status = json!({"version":"fixture", "health":{"connected":true},"plugins":7});
        check("status", "status", "status", status.clone(), status, None)?;
        let health = json!({"connected":false,"active_updates":11});
        check(
            "status",
            "runtime_health",
            "health",
            health.clone(),
            health,
            None,
        )?;
        let first = json!({"command":"alpha","use":"current usage","priority":3});
        check(
            "help",
            "get_help",
            "help",
            json!([{"command":"z","description":"last"},first]),
            json!({"status":0,"msg":"ok","data":{"total":2,"rows":[first,{"command":"z","description":"last","use":"last"}]}}),
            None,
        )?;
        let a = json!({"name":"a","status":false,"family":"legacy"});
        let z = json!({"name":"z","status":true,"family":"native"});
        check(
            "plugin",
            "get_local_plugins",
            "plugins",
            json!([z, a]),
            json!({"status":0,"msg":"ok","data":{"rows":[a,z],"total":2}}),
            None,
        )?;
        policy.set_alias("ping", "pong").unwrap();
        check(
            "command_alias",
            "get_command_alias",
            "aliases",
            json!(policy.aliases().unwrap()),
            json!({"status":0,"msg":"ok","data":{"items":[{"command":"ping","alias":"pong"}]}}),
            None,
        )?;
        for (spelling, text, expected) in [
            ("回声", "ping  hello", "回声  hello"),
            ("p", "PING x", "PING x"),
            ("p", "", ""),
        ] {
            policy.set_alias("ping", spelling).unwrap();
            check(
                "command_alias",
                "test_command_alias",
                "aliases",
                json!(policy.aliases().unwrap()),
                json!({"status":0,"msg":"测试成功","data":{"new_msg":expected}}),
                Some(text),
            )?;
        }
        policy.set_group_ignored(-1004000000004i64, true).unwrap();
        let groups: Vec<_> = policy
            .ignored_groups()
            .unwrap()
            .into_iter()
            .map(|id| json!({"id":id, "status":true, "title":id.to_string()}))
            .collect();
        check(
            "ignore_groups",
            "get_ignore_group_list",
            "groups",
            json!(groups),
            json!({"status":0,"msg":"ok","data":{"groups":[{"id":-1004000000004i64,"status":true,"title":"-1004000000004"}]}}),
            None,
        )?;

        let group = api
            .getattr("ignore_groups")?
            .getattr("get_ignore_group_list")?;
        let denied = py
            .import("builtins")?
            .call_method1("PermissionError", ("denied",))?;
        let expected_error = python_value(py, &json!({"status":-100,"msg":"获取群组列表失败"}))?;
        let failed = event_loop.call_method0("create_future")?;
        failed.call_method1("set_exception", (&denied,))?;
        wire.setattr("return_value", failed)?;
        assert!(event_loop
            .call_method1("run_until_complete", (group.call0()?,))?
            .eq(&expected_error)?);
        wire.setattr("side_effect", denied)?;
        assert!(event_loop
            .call_method1("run_until_complete", (group.call0()?,))?
            .eq(&expected_error)?);
        let status = api.getattr("status")?.call_method0("status")?;
        assert!(event_loop
            .call_method1("run_until_complete", (status,))
            .unwrap_err()
            .is_instance_of::<PyPermissionError>(py));
        wire.setattr("side_effect", py.None())?;
        let cancelled = event_loop.call_method0("create_future")?;
        cancelled.call_method0("cancel")?;
        wire.setattr("return_value", cancelled)?;
        let error = event_loop
            .call_method1("run_until_complete", (group.call0()?,))
            .unwrap_err();
        assert!(error
            .value(py)
            .is_instance(&asyncio.getattr("CancelledError")?)?);

        let status = api.getattr("status")?;
        assert!(!status.hasattr("run_eval")?);
        wire.call_method0("reset_mock")?;
        for (name, command, chunks, denied) in [
            (
                "run_cmd",
                "print((2 + 3) * 4)",
                vec!["20\n", "\n"],
                "return client.me",
            ),
            (
                "run_sh",
                "echo hello world",
                vec!["hello world\n"],
                "echo $HOME",
            ),
        ] {
            let function = status.getattr(name)?;
            assert!(inspect
                .call_method1("iscoroutinefunction", (&function,))?
                .is_truthy()?);
            assert_eq!(
                inspect
                    .call_method1("signature", (&function,))?
                    .str()?
                    .to_str()?,
                "(cmd: str = '')"
            );
            assert!(event_loop
                .call_method1("run_until_complete", (function.call0()?,))?
                .eq("无效命令")?);
            if py
                .import("importlib.util")?
                .call_method1("find_spec", ("starlette",))?
                .is_none()
            {
                continue;
            }
            let collect = item(&modules, "pagermaid.static")?
                .getattr("_async")?
                .getattr("collect")?;
            let read = |text: &str| -> PyResult<Vec<String>> {
                let kw = PyDict::new(py);
                kw.set_item("cmd", text)?;
                let pending = function.call((), Some(&kw))?;
                let response = event_loop.call_method1("run_until_complete", (pending,))?;
                assert!(response.is_instance(
                    &py.import("starlette.responses")?
                        .getattr("StreamingResponse")?
                )?);
                let body = collect.call1((response.getattr("body_iterator")?,))?;
                event_loop
                    .call_method1("run_until_complete", (body,))?
                    .extract()
            };
            assert_eq!(read(command)?, chunks);
            let refused = read(denied)?;
            assert_eq!(refused.len(), 1);
            assert!(refused[0].starts_with("PermissionError: ") && !refused[0].contains(denied));
        }
        wire.call_method0("assert_not_called")?;
        let login = api.getattr("web_login")?;
        assert!(login.is(&item(&modules, "pagermaid.web.api.web_login")?));
        assert!(login
            .getattr("web_login")?
            .is_instance(&login.getattr("WebLogin")?)?);
        let passkey = api.getattr("web_login_passkey")?;
        assert!(passkey.is(&item(&modules, "pagermaid.web.api.web_login_passkey")?));
        assert!(passkey.is(&item(&shared, "pagermaid.web.api.web_login_passkey")?));
        assert!(api
            .getattr("authentication")?
            .is(&api.getattr("utils")?.getattr("authentication")?));
        let login_model = api.getattr("login")?.getattr("UserModel")?;
        assert!(login_model.call0()?.getattr("password")?.is_none());
        assert!(!login_model.is(&login.getattr("UserModel")?));
    }
    event_loop.call_method1(
        "run_until_complete",
        (item(&shared, "client")?.call_method0("aclose")?,),
    )?;
    item(&shared, "sqlite")?.call_method0("close")?;
    event_loop.call_method0("close")?;
    asyncio.call_method1("set_event_loop", (py.None(),))?;
    Ok(())
}

fn check_templates(py: Python<'_>, html: &Bound<'_, PyAny>, root: &Path) -> PyResult<()> {
    assert_eq!(
        html.getattr("PRODUCT_NAME")?.extract::<String>()?,
        "PagerMaid"
    );
    let base = html.getattr("html_base_path")?;
    let path = py.import("pathlib")?.getattr("Path")?;
    let inspect = py.import("inspect")?;
    let signature = inspect.call_method1("signature", (html.getattr("get_html")?,))?;
    let parameter = signature.getattr("parameters")?.get_item("path")?;
    assert!(parameter.getattr("annotation")?.is(&path));
    let path_module: String = path.getattr("__module__")?.extract()?;
    assert_eq!(
        signature.str()?.to_str()?,
        format!("(path: {path_module}.Path) -> str")
    );
    let original = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../pagermaid/web/html");
    for (getter, file) in [
        ("get_logo", "logo.html"),
        ("get_github_logo", "github_logo.html"),
        ("get_footer", "footer.html"),
        ("get_web_login_html", "web_login.html"),
        ("get_web_login_passkey_html", "web_login_passkey.html"),
    ] {
        let function = html.getattr(getter)?;
        assert!(!inspect
            .call_method1("iscoroutinefunction", (&function,))?
            .is_truthy()?);
        assert_eq!(
            inspect
                .call_method1("signature", (&function,))?
                .str()?
                .to_str()?,
            "() -> str"
        );
        let expected = path
            .call1((original.join(file),))?
            .call_method1("read_text", ("utf-8",))?;
        assert!(html.call_method0(getter)?.eq(&expected)?);
        assert!(html
            .call_method1("get_html", (base.call_method1("joinpath", (file,))?,))?
            .eq(&expected)?);
    }
    let custom = root.join("plugin-template.html");
    fs::write(&custom, "测试\r\n")?;
    assert_eq!(
        html.call_method1("get_html", (path.call1((custom,))?,))?
            .extract::<String>()?,
        "测试\n"
    );
    assert!(html
        .call_method1("get_html", (root.join("logo.html"),))
        .unwrap_err()
        .is_instance_of::<PyFileNotFoundError>(py));
    let overrides = root.join("templates");
    fs::create_dir_all(&overrides)?;
    fs::write(overrides.join("logo.html"), "custom logo\r\n")?;
    html.setattr("html_base_path", path.call1((overrides,))?)?;
    assert_eq!(
        html.call_method0("get_logo")?.extract::<String>()?,
        "custom logo\n"
    );
    html.setattr("html_base_path", base)?;
    Ok(())
}

#[test]
#[ignore = "requires the optional Starlette Web dependency"]
fn legacy_management_views_match_both_reference_dialects() {
    crate::run_embedded_test(|py| {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let mock = py.import("unittest.mock")?;
        let instance = tempfile::tempdir()?;
        let shared = PyDict::new(py);
        let fixture = PyModule::from_code(
            py,
            &std::ffi::CString::new(include_str!("../../tests/fixtures/web_management/views.py"))
                .unwrap(),
            pyo3::ffi::c_str!("views.py"),
            pyo3::ffi::c_str!("web_management_test"),
        )?;
        let observed: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/web_management/responses.json"
        ))
        .unwrap();
        let expected = python_value(py, &observed["responses"])?;
        for dialect in ["pyro", "modify"] {
            let bridge = mock.call_method0("Mock")?;
            let modules = crate::service_modules(py, instance.path(), &bridge, dialect, &shared)?
                .into_bound(py);
            let comparison = fixture.call_method1(
                "check",
                (
                    item(&modules, "pagermaid.web.api")?,
                    bridge.getattr("wire")?,
                    &expected,
                ),
            )?;
            event_loop.call_method1("run_until_complete", (comparison,))?;
        }
        event_loop.call_method1(
            "run_until_complete",
            (item(&shared, "client")?.call_method0("aclose")?,),
        )?;
        item(&shared, "sqlite")?.call_method0("close")?;
        event_loop.call_method0("close")?;
        asyncio.call_method1("set_event_loop", (py.None(),))?;
        Ok(())
    });
}
