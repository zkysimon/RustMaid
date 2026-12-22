use std::{fs, path::Path};

use pagermaid_legacy_services::service_modules;
use pyo3::{exceptions::PyValueError, prelude::*, types::PyDict};

fn namespace<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    py.import("types")?.call_method0("SimpleNamespace")
}

fn clients<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    let bridge = namespace(py)?;
    // Neither SDK opens a connection. Real classes catch type substitutions.
    let options = PyDict::new(py);
    options.set_item("in_memory", true)?;
    options.set_item("api_id", 1)?;
    options.set_item("api_hash", "0123456789abcdef0123456789abcdef")?;
    let pyro = py
        .import("pyrogram")?
        .getattr("Client")?
        .call(("legacy-services",), Some(&options))?;
    let me = namespace(py)?;
    me.setattr("id", 123)?;
    pyro.setattr("me", me)?;
    bridge.setattr("pyro", pyro)?;
    let memory = py
        .import("telethon.sessions")?
        .call_method0("MemorySession")?;
    bridge.setattr(
        "modify",
        py.import("telethon")?.call_method1(
            "TelegramClient",
            (memory, 1, "0123456789abcdef0123456789abcdef"),
        )?,
    )?;
    Ok(bridge)
}

fn value<'py>(map: &Bound<'py, PyDict>, module: &str, attr: &str) -> PyResult<Bound<'py, PyAny>> {
    map.get_item(module)?.unwrap().getattr(attr)
}

fn setup_root(root: &Path) {
    fs::create_dir(root.join("data")).unwrap();
    fs::write(
        root.join("data/config.yml"),
        "timezone: UTC\napplication_language: sample\nweb_interface: {port: 3456}\n",
    )
    .unwrap();
    fs::write(root.join("data/alias.json"), r#"{"ping":"p"}"#).unwrap();
    fs::create_dir_all(root.join("languages/built-in")).unwrap();
    fs::write(
        root.join("languages/built-in/sample.yml"),
        "hello: Bonjour\n",
    )
    .unwrap();
    fs::write(
        root.join("languages/built-in/en.yml"),
        "fallback: English\n",
    )
    .unwrap();
}

fn catalog(py: Python<'_>, modules: &Bound<'_, PyDict>, source: &str) -> PyResult<()> {
    let catalog = py
        .import("json")?
        .call_method1("loads", (source,))?
        .get_item("exports")?
        .downcast_into::<PyDict>()?;
    let mut differences = Vec::new();
    for (target, shape) in catalog.iter() {
        let target: String = target.extract()?;
        let (module, attr) = target.split_once(':').unwrap();
        if !(module.starts_with("pagermaid") || module == "httpx")
            || matches!(module, "pagermaid.listener" | "pagermaid.enums.command")
        {
            continue;
        }
        let view = modules
            .get_item(module)?
            .unwrap_or_else(|| panic!("missing module {module}"));
        if !attr.is_empty() {
            let obj = view
                .getattr(attr)
                .unwrap_or_else(|error| panic!("missing {target}: {error}"));
            if shape
                .get_item("type")
                .ok()
                .and_then(|v| v.extract::<String>().ok())
                .as_deref()
                == Some("builtins.function")
            {
                let inspect = py.import("inspect")?;
                let expected = shape.get_item("signature")?.extract::<String>()?;
                let actual = inspect
                    .call_method1("signature", (&obj,))
                    .and_then(|s| s.str()?.extract::<String>())
                    .unwrap_or_default();
                if !inspect.call_method1("isfunction", (&obj,))?.is_truthy()? || expected != actual
                {
                    differences.push(format!("{target} {actual} (expected {expected})"));
                }
            }
            if matches!(attr, "Config" | "Hook" | "Sub") {
                let expected = shape.get_item("signature")?.extract::<String>()?;
                let actual = py
                    .import("inspect")?
                    .call_method1("signature", (&obj,))
                    .and_then(|s| s.str()?.extract::<String>())
                    .unwrap_or_default();
                if actual != expected {
                    differences.push(format!("{target} {actual} (expected {expected})"));
                }
            }
            if shape
                .downcast::<PyDict>()?
                .get_item("async")?
                .is_some_and(|v| v.is_truthy().unwrap())
            {
                assert!(
                    py.import("inspect")?
                        .call_method1("iscoroutinefunction", (obj,))?
                        .is_truthy()?,
                    "{target} must be async"
                );
            }
        }
    }
    assert!(
        differences.is_empty(),
        "catalog signature differences: {differences:#?}"
    );
    Ok(())
}

fn close(
    py: Python<'_>,
    shared: &Bound<'_, PyDict>,
    bridge: &Bound<'_, PyAny>,
    event_loop: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let close = shared.get_item("client")?.unwrap().call_method0("aclose")?;
    event_loop.call_method1("run_until_complete", (close,))?;
    shared.get_item("sqlite")?.unwrap().call_method0("close")?;
    bridge
        .getattr("pyro")?
        .getattr("executor")?
        .call_method0("shutdown")?;
    event_loop.call_method0("close")?;
    py.import("asyncio")?
        .call_method1("set_event_loop", (py.None(),))?;
    Ok(())
}

fn sdk_behavior<'py>(
    py: Python<'py>,
    map: &Bound<'py, PyDict>,
    bot: &Bound<'py, PyAny>,
    event_loop: &Bound<'py, PyAny>,
    dialect: &str,
) -> PyResult<()> {
    let mock = py.import("unittest.mock")?;
    let c = value(map, "pagermaid.enums", "Client")?;
    let m = value(map, "pagermaid.enums", "Message")?;
    let fields = PyDict::new(py);
    fields.set_item("id", 91)?;
    if dialect == "pyro" {
        let chat = PyDict::new(py);
        chat.set_item("id", 7)?;
        chat.set_item(
            "type",
            py.import("pyrogram.enums")?
                .getattr("ChatType")?
                .getattr("PRIVATE")?,
        )?;
        fields.set_item(
            "chat",
            py.import("pyrogram.types")?
                .getattr("Chat")?
                .call((), Some(&chat))?,
        )?;
        fields.set_item("client", bot)?;
    } else {
        fields.set_item(
            "peer_id",
            py.import("telethon.tl.types")?
                .call_method1("PeerUser", (7,))?,
        )?;
    }
    let message = m.call((), Some(&fields))?;
    assert!(message.is_instance(&value(map, "pagermaid.enums._client", "OldMessage")?)?);
    message.setattr("arguments", "local text")?;
    let run = |v: Bound<'py, PyAny>| event_loop.call_method1("run_until_complete", (v,));
    let text = message.call_method0("obtain_message")?;
    let text = if dialect == "modify" {
        run(text)?
    } else {
        text
    };
    assert_eq!(text.extract::<String>()?, "local text");
    let delete = mock.call_method0("AsyncMock")?;
    delete.setattr("return_value", 17)?;
    if dialect == "pyro" {
        bot.setattr("delete_messages", &delete)?;
    } else {
        message.setattr("delete", &delete)?;
    }
    assert_eq!(
        run(message.call_method0("safe_delete")?)?.extract::<i64>()?,
        17
    );
    if dialect == "pyro" {
        let opts = PyDict::new(py);
        opts.set_item("chat_id", 7)?;
        opts.set_item("message_ids", 91)?;
        opts.set_item("revoke", true)?;
        delete.call_method("assert_awaited_once_with", (), Some(&opts))?;
        assert_eq!(message.call_method0("obtain_user")?.extract::<i64>()?, 7);
        run(message.call_method1("delay_delete", (60,))?)?;
        let scheduler = value(map, "pagermaid.services", "scheduler")?;
        assert!(!scheduler
            .call_method1("get_job", ("7|91|delete_message",))?
            .is_none());
        scheduler.call_method1("remove_job", ("7|91|delete_message",))?;
        let listen = mock.call_method0("AsyncMock")?;
        listen.setattr("return_value", &message)?;
        bot.setattr("listen", &listen)?;
        assert!(run(c.call_method1("listen", (bot, 7))?)?.is(&message));
        listen.call_method1("assert_awaited_once_with", (7, py.None(), py.None()))?;
    } else {
        delete.call_method0("assert_awaited_once_with")?;
    }
    let stream = mock.call_method0("MagicMock")?;
    stream
        .getattr("__aiter__")?
        .setattr("return_value", vec!["native dialog"])?;
    let history = mock.call_method0("Mock")?;
    history.setattr("return_value", stream)?;
    bot.setattr(
        if dialect == "pyro" {
            "get_dialogs"
        } else {
            "iter_dialogs"
        },
        &history,
    )?;
    let dialogs = run(c.call_method1("get_dialogs_list", (bot,))?)?;
    assert_eq!(dialogs.extract::<Vec<String>>()?, vec!["native dialog"]);
    let bound = c
        .getattr("get_dialogs_list")?
        .call_method1("__get__", (bot, &c))?;
    assert!(run(bound.call0()?)?.is(&dialogs));
    history.call_method0("assert_called_once_with")?;
    let inspect = py.import("inspect")?;
    let parameter = inspect.getattr("Parameter")?;
    let mut params = Vec::new();
    for (name, annotation) in [("telegram", &c), ("event", &m)] {
        let opts = PyDict::new(py);
        opts.set_item("annotation", annotation)?;
        params.push(parameter.call((name, 1), Some(&opts))?);
    }
    let callback = mock.call_method0("Mock")?;
    callback.setattr(
        "__signature__",
        inspect.call_method1("Signature", (params,))?,
    )?;
    let injected = value(map, "pagermaid.inject", "inject")?.call1((&message, callback))?;
    assert!(injected.get_item("telegram")?.is(bot));
    assert!(injected.get_item("event")?.is(&message));
    Ok(())
}

#[test]
fn catalog_service_identity_and_persistent_values() {
    let root = tempfile::tempdir().unwrap();
    setup_root(root.path());
    Python::with_gil(|py| -> PyResult<()> {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let bridge = clients(py)?;
        let shared = PyDict::new(py);
        let database = root.path().join("data/data.sqlite");
        let account_db = py
            .import("sqlite3")?
            .call_method1("connect", (&database,))?;
        account_db
            .call_method1("execute", ("PRAGMA journal_mode=WAL",))?
            .call_method0("fetchone")?;
        let opts = PyDict::new(py);
        opts.set_item("journal_mode", "WAL")?;
        let existing = py
            .import("sqlitedict")?
            .getattr("SqliteDict")?
            .call((&database,), Some(&opts))?;
        existing.set_item("before.install", ("stored", 1514))?;
        existing.call_method0("commit")?;
        existing.call_method0("close")?;
        let patch = py.import("unittest.mock")?.getattr("patch")?;
        let env = PyDict::new(py);
        env.set_item("WEB_PORT", "5678")?;
        env.set_item("PGM_LANGUAGE", "sample")?;
        let patch = patch.call_method1("dict", (py.import("os")?.getattr("environ")?, env))?;
        patch.call_method0("start")?;
        let pyro = service_modules(py, root.path(), &bridge, "pyro", &shared);
        patch.call_method0("stop")?;
        let pyro = pyro?.into_bound(py);
        let modify = service_modules(py, root.path(), &bridge, "modify", &shared)?.into_bound(py);
        catalog(
            py,
            &pyro,
            include_str!("../../../tests/unified/catalog/pyro-v1.5.14.json"),
        )?;
        catalog(
            py,
            &modify,
            include_str!("../../../tests/unified/catalog/modify-v1.5.14.json"),
        )?;
        assert!(pyro.get_item("pagermaid.listener")?.is_none());
        let command = modify.get_item("pagermaid.enums.command")?.unwrap();
        assert!(!command.hasattr("CommandHandler")?);
        assert!(command.call_method1("CommandHandlerDecorator", (&bridge,))?.is(&bridge));
        for map in [&pyro, &modify] {
            assert!(map.get_item("httpx")?.unwrap().is(&py.import("httpx2")?));
            for attr in ["scheduler", "sqlite", "client"] {
                let instance = shared.get_item(attr)?.unwrap();
                assert!(value(map, "pagermaid.services", attr)?.is(&instance));
                assert!(value(map, "pagermaid.dependence", attr)?.is(&instance));
            }
            assert!(value(map, "pagermaid", "redis")?.is_none());
            assert!(!value(map, "pagermaid", "redis_status")?
                .call0()?
                .is_truthy()?);
            assert_eq!(value(map, "pagermaid", "user_id")?.extract::<i64>()?, 123);
            let directory=value(map,"pagermaid.static","working_dir")?;
            assert!(directory.get_type().is(&py.import("builtins")?.getattr("str")?));
            assert!(directory.eq(py.import("os")?.call_method1("fspath",(root.path(),))?)?);
        }
        for (set, dialect, sdk, cls, message) in [
            (&pyro, "pyro", "pyrogram", "Client", "pyrogram.types"),
            (
                &modify,
                "modify",
                "telethon",
                "TelegramClient",
                "telethon.tl.patched",
            ),
        ] {
            assert!(value(set, "pagermaid", "bot")?.is(&bridge.getattr(dialect)?));
            assert!(value(set, "pagermaid.services", "get")?
                .call1(("Bot",))?
                .is(&bridge.getattr(dialect)?));
            let original_client = py.import(sdk)?.getattr(cls)?;
            let original_message = py.import(message)?.getattr("Message")?;
            let client_class = value(set, "pagermaid.enums", "Client")?;
            let message_class = value(set, "pagermaid.enums", "Message")?;
            // Both original _client.py modules declared real SDK subclasses,
            // and exposed the untouched SDK classes under their Old* names.
            assert!(value(set, "pagermaid.enums._client", "OldClient")?.is(&original_client));
            assert!(value(set, "pagermaid.enums._client", "OldMessage")?.is(&original_message));
            assert!(bridge.getattr(dialect)?.is_instance(&original_client)?);
            assert!(client_class.getattr("__bases__")?.get_item(0)?.is(&original_client));
            assert!(message_class.getattr("__bases__")?.get_item(0)?.is(&original_message));
            assert!(value(set, "pagermaid.utils", "Message")?.is(&message_class));
            let again=service_modules(py, root.path(), &bridge, dialect, &shared)?.into_bound(py);
            assert!(value(&again,"pagermaid.enums","Client")?.is(&client_class));
            assert!(value(&again,"pagermaid.enums","Message")?.is(&message_class));
            assert_eq!(py.import("inspect")?.call_method1("signature", (&client_class,))?.str()?.to_str()?, "(*args, **kwargs)");
            sdk_behavior(py,set,&bridge.getattr(dialect)?,&event_loop,dialect)?;
            let bad=namespace(py)?;
            bad.setattr("parameter",vec!["invalid"])?;
            let edit=py.import("unittest.mock")?.call_method0("AsyncMock")?;
            bad.setattr("edit",&edit)?;
            let prune=value(set,"pagermaid.modules.prune","self_prune")?;
            let direct=if dialect=="pyro" {prune.call1((bridge.getattr(dialect)?, &bad))?} else {prune.call1((&bad,))?};
            event_loop.call_method1("run_until_complete",(direct,))?;
            event_loop.call_method1("run_until_complete",(prune.call_method1("handler",(&bad,))?,))?;
            assert_eq!(edit.getattr("await_count")?.extract::<i64>()?,2);
        }
        for (module, attr) in [
            ("pagermaid.static", "read_context"),
            ("pagermaid.config", "Config"),
            ("pagermaid", "persistent_vars"),
            ("pagermaid.hook", "Hook"),
            ("pagermaid.utils", "Sub"),
        ] {
            assert!(value(&pyro, module, attr)?.is(&value(&modify, module, attr)?));
        }
        let session=value(&pyro,"pagermaid.utils","SessionFileManager")?;
        assert!(session.is(&value(&modify,"pagermaid.utils._session_manager","SessionFileManager")?));
        assert_eq!(session.call_method0("get_session_file_path")?.extract::<std::path::PathBuf>()?,root.path().join("data/pagermaid.session"));
        assert_eq!(session.call_method0("get_session_file_stem")?.extract::<String>()?,"pagermaid");
        let old_session=root.path().join("data/pagermaid_telethon.session");
        let local=py.import("sqlite3")?.call_method1("connect",(&old_session,))?;
        local.call_method1("executescript",("CREATE TABLE version (version INTEGER PRIMARY KEY); INSERT INTO version VALUES(8);",))?;
        local.call_method0("close")?;
        let before=fs::read(&old_session)?;
        assert_eq!(session.call_method0("get_session_file_path_telethon")?.extract::<std::path::PathBuf>()?,old_session);
        assert_eq!(fs::read(&old_session)?,before);
        let fields=PyDict::new(py);fields.set_item("dc_id",203)?;
        let td=value(&pyro,"pagermaid.utils","TDSession")?.call((),Some(&fields))?;
        assert_eq!(td.getattr("server_address")?.str()?.to_str()?,"91.105.192.100");
        assert!(!td.repr()?.to_str()?.contains("auth_key"));
        let config = value(&modify, "pagermaid", "config")?;
        assert_eq!(config.get_item("timezone")?.extract::<String>()?, "UTC");
        let patch = PyDict::new(py);
        patch.set_item("setting", 8)?;
        assert!(py
            .import("operator")?
            .call_method1("ior", (&config, patch))?
            .is(&config));
        assert!(config.is_instance(&py.import("collections.abc")?.getattr("MutableMapping")?)?);
        assert_eq!(
            value(&pyro, "pagermaid.config", "config")?
                .get_item("setting")?
                .extract::<u8>()?,
            8
        );
        assert_eq!(
            config
                .getattr("Config")?
                .getattr("WEB_PORT")?
                .extract::<u16>()?,
            5678
        );
        let lang = value(&modify, "pagermaid.utils", "lang")?;
        for (key, expected) in [
            ("hello", "Bonjour"),
            ("fallback", "English"),
            ("unknown", "unknown"),
        ] {
            assert_eq!(lang.call1((key,))?.extract::<String>()?, expected);
        }
        assert_eq!(
            value(&pyro, "pagermaid.utils", "alias_command")?
                .call1(("ping",))?
                .extract::<String>()?,
            "p"
        );
        let db = value(&pyro, "pagermaid.single_utils", "sqlite")?;
        assert_eq!(
            db.get_item("before.install")?.extract::<(String, i64)>()?,
            ("stored".into(), 1514)
        );
        assert_eq!(
            db.getattr("journal_mode")?
                .extract::<String>()?
                .to_ascii_lowercase(),
            "wal"
        );
        let payload = PyDict::new(py);
        payload.set_item("counts", (1, 2))?;
        db.set_item("legacy.value", &payload)?;
        assert!(value(&modify, "pagermaid.services", "sqlite")?
            .get_item("legacy.value")?
            .eq(&payload)?);
        let sub = value(&modify, "pagermaid.sub_utils", "Sub")?.call1(("sample",))?;
        assert!(sub.call_method1("add_id", (42,))?.is_truthy()?);
        assert!(!sub.call_method1("add_id", (42,))?.is_truthy()?);
        assert_eq!(db.get_item("sample.sub")?.extract::<Vec<i64>>()?, vec![42]);
        assert!(sub.call_method1("del_id", (42,))?.is_truthy()?);
        sub.call_method0("clear_subs")?;
        assert!(!db.contains("sample.sub")?);
        let check = value(&modify, "pagermaid.group_manager", "enforce_permission")?;
        let policy = root.path().join("data/gm_policy.csv");
        fs::write(
            &policy,
            "p, staff, modules.sample, access, allow\ng, 42, staff\n",
        )?;
        assert!(check.call1((42, "modules.sample"))?.is_truthy()?);
        fs::write(policy, "p, other, modules.sample, access, allow\n")?;
        assert!(!check.call1((42, "modules.sample"))?.is_truthy()?);
        let roles=modify.get_item("pagermaid.group_manager")?.unwrap();
        let registered=value(&pyro,"pagermaid.static","all_permissions")?;
        let perm=roles.getattr("Permission")?;
        for name in ["plugins.clock","plugins.clockset","plugins.other"]{
            registered.call_method1("append",(perm.call1((name,))?,))?;
        }
        let wildcard=perm.call1(("plugins.clock*",))?;
        assert_eq!(roles.call_method1("parse_pen",(&wildcard,))?.len()?,2);
        roles.call_method1("add_permission_for_group",("writers",&wildcard))?;
        roles.call_method1("add_user_to_group",("42","writers"))?;
        roles.call_method1("rename_group",("writers","editors"))?;
        assert!(check.call1((42,"plugins.clockset"))?.is_truthy()?);
        assert!(!check.call1((42,"plugins.other"))?.is_truthy()?);
        let deny=perm.call1(("-plugins.clock",))?;
        roles.call_method1("add_permission_for_user",("42",&deny))?;
        assert!(!check.call1((42,"plugins.clock"))?.is_truthy()?);
        roles.call_method1("remove_permission_for_user",("42",deny))?;
        assert!(check.call1((42,"plugins.clock"))?.is_truthy()?);
        roles.call_method1("remove_permission_for_group",("editors",wildcard))?;
        assert!(!check.call1((42,"plugins.clock"))?.is_truthy()?);
        let errors=pyro.get_item("pagermaid.errors")?.unwrap();
        for (name,text) in [("AlreadyInConversationError","Cannot open exclusive conversation in a chat that already has one open conversation"),("TimeoutConversationError","Response read timed out"),("ListenerCanceled","Listener was canceled")] {
            let kind=errors.getattr(name)?;
            assert!(kind.is(&shared.get_item("_dialog_errors")?.unwrap().getattr(name)?));
            assert_eq!(kind.call0()?.str()?.to_str()?,text);
        }
        let invalid = service_modules(py, root.path(), &bridge, "unknown", &shared).unwrap_err();
        assert!(invalid.is_instance_of::<PyValueError>(py));
        close(py, &shared, &bridge, &event_loop)?;
        account_db.call_method0("close")?;
        let reopened = py
            .import("sqlitedict")?
            .call_method1("SqliteDict", (root.path().join("data/data.sqlite"),))?;
        assert!(reopened.get_item("legacy.value")?.eq(payload)?);
        reopened.call_method0("close")?;
        Ok(())
    })
    .unwrap_or_else(|err| {
        Python::with_gil(|py| {
            err.print(py);
            panic!("service test failed")
        })
    });
}

#[test]
fn paste_helper_shares_the_client_and_preserves_form_and_errors() -> PyResult<()> {
    let root = tempfile::tempdir()?;
    setup_root(root.path());
    Python::with_gil(|py| {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let shared = PyDict::new(py);
        let bridge = clients(py)?;
        let modify = service_modules(py, root.path(), &bridge, "modify", &shared)?.into_bound(py);
        let pyro = service_modules(py, root.path(), &bridge, "pyro", &shared)?.into_bound(py);
        let common = pyro.get_item("pagermaid.common.system")?.unwrap();
        let paste = common.getattr("paste_pb")?;
        for modules in [&modify, &pyro] {
            assert!(value(modules, "pagermaid.common.system", "paste_pb")?.is(&paste));
            assert!(value(modules, "pagermaid.modules.system", "paste_pb")?.is(&paste));
            let client = value(modules, "pagermaid.services", "client")?;
            assert!(client.is(&common.getattr("httpx_client")?));
        }

        let scope = PyDict::new(py);
        py.run(
            pyo3::ffi::c_str!(include_str!("fixtures/paste.py")),
            Some(&scope),
            None,
        )?;
        let check = scope.get_item("check_paste")?.unwrap().call1((common,))?;
        let result = event_loop.call_method1("run_until_complete", (check,));
        close(py, &shared, &bridge, &event_loop)?;
        result.map(|_| ()).inspect_err(|err| err.print(py))
    })
}

#[test]
fn lifecycle_hooks_and_scheduled_native_deletion() {
    let root = tempfile::tempdir().unwrap();
    setup_root(root.path());
    Python::with_gil(|py| -> PyResult<()> {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let bridge = clients(py)?;
        let shared = PyDict::new(py);
        let modify = service_modules(py, root.path(), &bridge, "modify", &shared)?.into_bound(py);
        let pyro = service_modules(py, root.path(), &bridge, "pyro", &shared)?.into_bound(py);
        let scheduler = value(&pyro, "pagermaid.services", "scheduler")?;
        let mock = py.import("unittest.mock")?;
        let startup = mock.call_method0("AsyncMock")?;
        let shutdown = mock.call_method0("AsyncMock")?;
        for (view, phase, function) in [
            (&modify, "on_startup", &startup),
            (&pyro, "on_shutdown", &shutdown),
        ] {
            let decorator = value(view, "pagermaid.hook", "Hook")?.call_method0(phase)?;
            assert!(decorator.call1((function,))?.is(function));
        }
        let deleted = asyncio.call_method0("Event")?;
        let options = PyDict::new(py);
        options.set_item("side_effect", deleted.getattr("set")?)?;
        let delete = mock.getattr("AsyncMock")?.call((), Some(&options))?;
        let message = namespace(py)?;
        message.setattr("chat_id", -77)?;
        message.setattr("id", 9)?;
        message.setattr("delete", &delete)?;
        value(&modify, "pagermaid.dependence", "add_delete_message_job")?.call1((&message, 0))?;
        let job = scheduler.call_method1("get_job", ("-77|9|delete_message",))?;
        assert!(job.getattr("args")?.get_item(0)?.is(&message));
        let hooks = shared.get_item("hooks")?.unwrap();
        let registered = PyDict::new(py);
        registered.set_item("permission", "plugins.notice")?;
        let list = mock.call_method0("Mock")?;
        list.setattr("return_value", vec![registered])?;
        let runtime = namespace(py)?;
        runtime.setattr("registrations", list)?;
        bridge.setattr("runtime", runtime)?;
        event_loop.call_method1("run_until_complete", (hooks.call_method0("startup")?,))?;
        let roles = pyro.get_item("pagermaid.group_manager")?.unwrap();
        let wildcard = roles.call_method1("Permission", ("plugins.not*",))?;
        let matched = roles.call_method1("parse_pen", (wildcard,))?;
        assert_eq!(
            matched.get_item(0)?.getattr("name")?.extract::<String>()?,
            "plugins.notice"
        );
        assert!(scheduler.getattr("running")?.is_truthy()?);
        event_loop.call_method1(
            "run_until_complete",
            (asyncio.call_method1("wait_for", (deleted.call_method0("wait")?, 5))?,),
        )?;
        delete.call_method0("assert_awaited_once")?;
        startup.call_method0("assert_awaited_once")?;
        event_loop.call_method1(
            "run_until_complete",
            (hooks.call_method1("shutdown", (py.None(),))?,),
        )?;
        event_loop.call_method1(
            "run_until_complete",
            (asyncio.call_method1("sleep", (0,))?,),
        )?;
        assert!(!scheduler.getattr("running")?.is_truthy()?);
        shutdown.call_method0("assert_awaited_once")?;
        close(py, &shared, &bridge, &event_loop)
    })
    .unwrap_or_else(|err| {
        Python::with_gil(|py| {
            err.print(py);
            panic!("hook test failed")
        })
    });
}

#[test]
fn configured_redis_and_message_helpers() {
    let root = tempfile::tempdir().unwrap();
    setup_root(root.path());
    fs::write(
        root.path().join("data/config.yml"),
        "timezone: UTC\nredis: {host: redis.invalid, port: 6381, db: 6}\n",
    )
    .unwrap();
    Python::with_gil(|py| -> PyResult<()> {
        let asyncio = py.import("asyncio")?;
        let event_loop = asyncio.call_method0("new_event_loop")?;
        asyncio.call_method1("set_event_loop", (&event_loop,))?;
        let bridge = clients(py)?;
        let shared = PyDict::new(py);
        let modules = service_modules(py, root.path(), &bridge, "modify", &shared)?.into_bound(py);
        let redis = value(&modules, "pagermaid", "redis")?;
        let mock = py.import("unittest.mock")?;
        let probe = value(&modules, "pagermaid", "redis_status")?;
        if py
            .import("importlib.util")?
            .call_method1("find_spec", ("redis",))?
            .is_none()
        {
            assert!(redis.is_none());
            assert!(!probe.call0()?.is_truthy()?);
        } else {
            assert!(redis.is_instance(&py.import("redis")?.getattr("StrictRedis")?)?);
            let settings = redis
                .getattr("connection_pool")?
                .getattr("connection_kwargs")?;
            assert_eq!(
                settings.get_item("host")?.extract::<String>()?,
                "redis.invalid"
            );
            assert_eq!(settings.get_item("port")?.extract::<i32>()?, 6381);
            assert_eq!(settings.get_item("db")?.extract::<i32>()?, 6);
            assert!(!settings.get_item("decode_responses")?.is_truthy()?);
            let ping = mock.call_method0("Mock")?;
            ping.setattr("return_value", true)?;
            redis.setattr("ping", &ping)?;
            assert!(probe.call0()?.is_truthy()?);
            ping.setattr(
                "side_effect",
                py.import("builtins")?.call_method0("ConnectionError")?,
            )?;
            assert!(!probe.call0()?.is_truthy()?);
        }
        let wire = namespace(py)?;
        let framework = mock.call_method0("AsyncMock")?;
        framework.setattr("return_value", "host receipt")?;
        wire.setattr("framework", &framework)?;
        bridge.setattr("wire", wire)?;
        let reload = value(&modules, "pagermaid.common.reload", "reload_all")?;
        let receipt = event_loop.call_method1("run_until_complete", (reload.call0()?,))?;
        assert!(receipt.is_none());
        let params = PyDict::new(py);
        params.set_item("notify", false)?;
        framework.call_method1("assert_awaited_once_with", ("command", "reload", params))?;
        framework.setattr(
            "side_effect",
            py.import("builtins")?
                .call_method1("PermissionError", ("no owner dispatch",))?,
        )?;
        let denied = event_loop
            .call_method1("run_until_complete", (reload.call0()?,))
            .unwrap_err();
        assert!(denied.is_instance_of::<pyo3::exceptions::PyPermissionError>(py));
        let utils = modules.get_item("pagermaid.utils")?.unwrap();
        assert_eq!(
            utils
                .call_method1("clear_emojis", ("a🇨🇳b✅c",))?
                .extract::<String>()?,
            "abc"
        );
        let message = namespace(py)?;
        let quoted = namespace(py)?;
        quoted.setattr("text", "quoted text")?;
        let sent = namespace(py)?;
        let delete = mock.call_method0("AsyncMock")?;
        delete.setattr("return_value", 42)?;
        sent.setattr("delete", &delete)?;
        let reply = mock.call_method0("AsyncMock")?;
        reply.setattr("return_value", &sent)?;
        quoted.setattr("reply", &reply)?;
        let get_reply = mock.call_method0("AsyncMock")?;
        get_reply.setattr("return_value", &quoted)?;
        message.setattr("get_reply_message", get_reply)?;
        message.setattr("arguments", "")?;
        message.setattr("sender_id", 7)?;
        let text = utils.call_method1("obtain_message", (&message,))?;
        assert_eq!(
            event_loop
                .call_method1("run_until_complete", (text,))?
                .extract::<String>()?,
            "quoted text"
        );
        value(&modules, "pagermaid.services", "sqlite")?.set_item("sudo_list", vec![7])?;
        let edited = utils.call_method1("edit_delete", (&message, "ack", 0))?;
        assert_eq!(
            event_loop
                .call_method1("run_until_complete", (edited,))?
                .extract::<i32>()?,
            42
        );
        let kwargs = PyDict::new(py);
        kwargs.set_item("link_preview", py.None())?;
        kwargs.set_item("parse_mode", ())?;
        reply.call_method("assert_awaited_once_with", ("ack",), Some(&kwargs))?;
        delete.call_method0("assert_awaited_once")?;

        let edit = mock.call_method0("AsyncMock")?;
        message.setattr("edit", &edit)?;
        message.setattr("parameter", vec!["invalid"])?;
        let prune = value(&modules, "pagermaid.modules.prune", "self_prune")?
            .call_method1("handler", (message,))?;
        event_loop.call_method1("run_until_complete", (prune,))?;
        edit.call_method1(
            "assert_awaited_once_with",
            (utils.call_method1("lang", ("arg_error",))?,),
        )?;
        close(py, &shared, &bridge, &event_loop)
    })
    .unwrap_or_else(|err| {
        Python::with_gil(|py| {
            err.print(py);
            panic!("helper test failed")
        })
    });
}
