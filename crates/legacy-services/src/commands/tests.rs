mod plugin;
mod replay;

use super::*;
use pyo3::types::PyTuple;

fn object<'py>(
    py: Python<'py>,
    name: &str,
    class: &str,
    fields: &[(&str, Bound<'py, PyAny>)],
) -> PyResult<Bound<'py, PyAny>> {
    let kwargs = PyDict::new(py);
    for (key, value) in fields {
        kwargs.set_item(key, value)?;
    }
    py.import(name)?.getattr(class)?.call((), Some(&kwargs))
}

#[test]
fn sdk_commands_use_parent_methods_and_preserve_both_calling_conventions() {
    crate::run_embedded_test(exercise);
}

fn exercise<'py>(py: Python<'py>) -> PyResult<()> {
    let mock = py.import("unittest.mock")?;
    let bridge = mock.call_method0("Mock")?;
    let rpc = mock.call_method0("Mock")?;
    bridge.getattr("wire")?.setattr("framework", &rpc)?;
    let asyncio = py.import("asyncio")?;
    let event_loop = asyncio.call_method0("new_event_loop")?;
    asyncio.call_method1("set_event_loop", (&event_loop,))?;
    let confirmed = event_loop.call_method0("create_future")?;
    confirmed.call_method1("set_result", (py.None(),))?;
    rpc.setattr("return_value", &confirmed)?;
    let options = PyDict::new(py);
    options.set_item("api_id", 1)?;
    options.set_item("api_hash", "0123456789abcdef0123456789abcdef")?;
    options.set_item("in_memory", true)?;
    let pyro = py
        .import("pyrogram")?
        .getattr("Client")?
        .call(("command-test",), Some(&options))?;
    bridge.setattr("pyro", &pyro)?;
    let session = py
        .import("telethon.sessions")?
        .call_method0("MemorySession")?;
    bridge.setattr(
        "modify",
        py.import("telethon")?.call_method1(
            "TelegramClient",
            (session, 1, "0123456789abcdef0123456789abcdef"),
        )?,
    )?;
    let root = tempfile::tempdir()?;
    let shared = PyDict::new(py);
    for modify in [false, true] {
        let dialect = if modify { "modify" } else { "pyro" };
        let modules =
            crate::service_modules(py, root.path(), &bridge, dialect, &shared)?.into_bound(py);
        let id = 12i64.into_pyobject(py)?.into_any();
        let message = if modify {
            let peer = py
                .import("telethon.tl.types")?
                .call_method1("PeerUser", (19,))?;
            object(
                py,
                "telethon.tl.patched",
                "Message",
                &[("id", id), ("peer_id", peer)],
            )?
        } else {
            let ty = py
                .import("pyrogram.enums")?
                .getattr("ChatType")?
                .getattr("PRIVATE")?;
            let chat = object(
                py,
                "pyrogram.types",
                "Chat",
                &[("id", 19i64.into_pyobject(py)?.into_any()), ("type", ty)],
            )?;
            object(
                py,
                "pyrogram.types",
                "Message",
                &[("id", id), ("chat", chat)],
            )?
        };
        message.setattr("arguments", "name  with  spaces")?;
        let account = item(&modules, "pagermaid.modules.account")?;
        let direct = account.getattr("name")?;
        let kw = PyDict::new(py);
        if modify {
            kw.set_item("context", &message)?;
        } else {
            kw.set_item("client", bridge.getattr("pyro")?)?;
            kw.set_item("message", &message)?;
        }
        let run = |v: Bound<'py, PyAny>| event_loop.call_method1("run_until_complete", (v,));
        let pending = event_loop.call_method0("create_future")?;
        rpc.setattr("return_value", &pending)?;
        let task = event_loop.call_method1("create_task", (direct.call((), Some(&kw))?,))?;
        run(asyncio.call_method1("sleep", (0,))?)?;
        assert!(!task.call_method0("done")?.is_truthy()?);
        pending.call_method1("set_result", (py.None(),))?;
        assert!(run(task)?.is_none());
        rpc.setattr("return_value", &confirmed)?;
        let params = PyDict::new(py);
        params.set_item("arguments", "name  with  spaces")?;
        rpc.call_method1("assert_called_with", ("command", "name", &params))?;
        let handler_args = if modify {
            PyTuple::new(py, [&message])?
        } else {
            PyTuple::new(py, [bridge.getattr("pyro")?, message.clone()])?
        };
        let sudo = item(&modules, "pagermaid.modules.sudo")?;
        message.setattr("arguments", "the original plugin tail")?;
        message.setattr("parameter", vec!["glist", "editors"])?;
        run(sudo
            .getattr("sudo_glist")?
            .call_method1("handler", &handler_args)?)?;
        params.set_item("arguments", "editors")?;
        rpc.call_method1("assert_called_with", ("command", "sudo.glist", &params))?;
        run(item(&modules, "pagermaid.modules.avoid")?
            .getattr("ghost_false")?
            .call_method1("handler", &handler_args)?)?;
        params.set_item("arguments", "false")?;
        rpc.call_method1("assert_called_with", ("command", "ghost", &params))?;
        let zone =
            run(item(&modules, "pagermaid.modules.clock")?
                .call_method1("get_timezone", ("Japan",))?)?;
        assert_eq!(zone.getattr("zone")?.extract::<String>()?, "Asia/Tokyo");
        let clock = item(&modules, "pagermaid.modules.clock")?;
        assert!(run(clock.call_method1("get_timezone", ("not a country",))?)?.is_none());
        let inspect = py.import("inspect")?;
        let shape = |cb: &Bound<'py, PyAny>| {
            inspect
                .call_method1("signature", (cb,))?
                .str()?
                .extract::<String>()
        };
        assert_eq!(
            shape(&direct)?,
            if modify {
                "(context)"
            } else {
                "(client, message)"
            }
        );
        let handler = direct.getattr("handler")?;
        assert!(inspect
            .call_method1("iscoroutinefunction", (&handler,))?
            .is_truthy()?);
        assert_eq!(
            shape(&handler)?,
            if modify {
                "(context)"
            } else {
                "(client, message)"
            }
        );
        let sudo_id = sudo.getattr("from_msg_get_sudo_id")?.call1((&message,))?;
        let sudo_id = if modify { run(sudo_id)? } else { sudo_id };
        assert_eq!(sudo_id.extract::<i64>()?, 19);
        assert_eq!(
            item(&modules, "pagermaid.modules.status")?
                .call_method1("readable", (1024,))?
                .extract::<String>()?,
            "1.0KiB"
        );
        let snapshot = PyDict::new(py);
        snapshot.set_item("version", "2.0.0-host")?;
        let health = PyDict::new(py);
        health.set_item("uptime_seconds", 131)?;
        snapshot.set_item("health", health)?;
        let read = event_loop.call_method0("create_future")?;
        read.call_method1("set_result", (snapshot,))?;
        rpc.setattr("return_value", read)?;
        let status = run(item(&modules, "pagermaid.modules.status")?.call_method0("get_status")?)?;
        let common = item(&modules, "pagermaid.common.status")?;
        assert!(status.is_instance(&common.getattr("Status")?)?);
        assert_eq!(
            status.getattr("version")?.extract::<String>()?,
            "2.0.0-host"
        );
        assert!(status
            .getattr("run_time")?
            .eq(run(common.call_method1("human_time_duration", (131,))?)?)?);
        rpc.call_method1("assert_called_with", ("query", "status", PyDict::new(py)))?;
        rpc.setattr("return_value", &confirmed)?;
        plugin::check(
            &modules,
            &message,
            &bridge.getattr("wire")?,
            &event_loop,
            &handler_args,
            root.path(),
            modify,
        )?;
        let error = py
            .import("builtins")?
            .call_method1("PermissionError", ("denied",))?;
        let rejected = event_loop.call_method0("create_future")?;
        rejected.call_method1("set_exception", (error,))?;
        rpc.setattr("return_value", rejected)?;
        assert!(run(direct.call((), Some(&kw))?)
            .unwrap_err()
            .is_instance_of::<pyo3::exceptions::PyPermissionError>(py));
        rpc.setattr("return_value", &confirmed)?;
        check_clock_language_and_status(
            &modules,
            &bridge.getattr(dialect)?,
            &message,
            &rpc,
            &event_loop,
            modify,
        )?;
    }
    let close = item(&shared, "client")?.call_method0("aclose")?;
    event_loop.call_method1("run_until_complete", (close,))?;
    item(&shared, "sqlite")?.call_method0("close")?;
    pyro.getattr("executor")?.call_method0("shutdown")?;
    event_loop.call_method0("close")?;
    asyncio.call_method1("set_event_loop", (py.None(),))?;
    Ok(())
}

fn check_clock_language_and_status<'py>(
    modules: &Bound<'py, PyDict>,
    client: &Bound<'py, PyAny>,
    message: &Bound<'py, PyAny>,
    wire: &Bound<'py, PyAny>,
    event_loop: &Bound<'py, PyAny>,
    modify: bool,
) -> PyResult<()> {
    let py = modules.py();
    let inspect = py.import("inspect")?;
    let with_client: &[&str] = &["client", "message"];
    let context: &[&str] = &["context"];
    let message_only: &[&str] = &["message"];
    message.setattr("arguments", "en")?;
    message.setattr("parameter", vec!["JP"])?;
    // Capture both the historical keyword binding and the exact wire request.
    let cases = [
        ("backup", "backup", "backup", message_only, ""),
        ("backup", "recovery", "recovery", message_only, ""),
        ("clock", "time", "time", message_only, "JP"),
        ("help", "lang_change", "lang", message_only, "en"),
        ("status", "status", "status", message_only, ""),
        ("status", "sysinfo", "sysinfo", message_only, ""),
        ("status", "stats", "stats", with_client, ""),
        (
            "status",
            "connection",
            "connection",
            if modify { context } else { with_client },
            "",
        ),
        ("status", "ping_dc", "pingdc", message_only, ""),
    ];
    for (module, name, method, parameters, arguments) in cases {
        let export = item(modules, &format!("pagermaid.modules.{module}"))?.getattr(name)?;
        let func = if export.hasattr("func")? {
            export.call_method0("func")?
        } else {
            export.clone()
        };
        let signature = inspect.call_method1("signature", (&func,))?;
        let actual = signature
            .getattr("parameters")?
            .try_iter()?
            .map(|name| name?.extract::<String>())
            .collect::<PyResult<Vec<_>>>()?;
        assert_eq!(actual, parameters, "{module}.{name}");
        let kwargs = PyDict::new(py);
        for &parameter in parameters {
            kwargs.set_item(
                parameter,
                if parameter == "client" {
                    client
                } else {
                    message
                },
            )?;
        }
        let result =
            event_loop.call_method1("run_until_complete", (export.call((), Some(&kwargs))?,))?;
        assert!(
            result.is_none(),
            "{module}.{name} exposed a transport receipt"
        );
        let expected = PyDict::new(py);
        expected.set_item("arguments", arguments)?;
        wire.call_method1("assert_called_with", ("command", method, expected))?;
    }
    Ok(())
}
