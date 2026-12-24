use std::{fs, path::PathBuf};

mod maintenance;
mod message_handlers;
mod sdk_listen;
mod system;

use super::install;
use pyo3::{
    exceptions::PyKeyError,
    prelude::*,
    types::{PyDict, PyList},
};

macro_rules! kw {
    ($py:expr; $($key:literal => $value:expr),* $(,)?) => {{
        let values = PyDict::new($py);
        $(values.set_item($key, $value)?;)*
        values
    }};
}

struct Clients<'py> {
    pyro: Bound<'py, PyAny>,
    modify: Bound<'py, PyAny>,
    bridge: Bound<'py, PyAny>,
    event_loop: Bound<'py, PyAny>,
}

impl<'py> Clients<'py> {
    fn drive(&self, coroutine: Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.event_loop
            .call_method1("run_until_complete", (coroutine,))
    }
}

fn clients(py: Python<'_>) -> PyResult<Clients<'_>> {
    let asyncio = py.import("asyncio")?;
    let event_loop = asyncio.call_method0("new_event_loop")?;
    asyncio.call_method1("set_event_loop", (&event_loop,))?;
    let pyro = py.import("pyrogram")?.getattr("Client")?.call(("facade",), Some(&kw!(py;
        "api_id" => 1, "api_hash" => "offline", "in_memory" => true, "no_updates" => true, "fetch_topics" => false)))?;
    let session = py
        .import("telethon.sessions")?
        .getattr("MemorySession")?
        .call0()?;
    let modify = py
        .import("telethon")?
        .getattr("TelegramClient")?
        .call1((session, 1, "offline"))?;
    let bridge = py
        .import("types")?
        .getattr("SimpleNamespace")?
        .call((), Some(&kw!(py; "pyro" => &pyro, "modify" => &modify)))?;
    Ok(Clients {
        pyro,
        modify,
        bridge,
        event_loop,
    })
}

fn pyro_message<'py>(
    py: Python<'py>,
    clients: &Clients<'py>,
    text: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let types = py.import("pyrogram.types")?;
    let private = py
        .import("pyrogram.enums")?
        .getattr("ChatType")?
        .getattr("PRIVATE")?;
    let chat = types
        .getattr("Chat")?
        .call((), Some(&kw!(py; "id" => 202, "type" => private)))?;
    types.getattr("Message")?.call(
        (),
        Some(&kw!(py; "id" => 1, "client" => &clients.pyro,
        "chat" => chat, "text" => text, "outgoing" => true)),
    )
}

fn modify_event<'py>(
    py: Python<'py>,
    clients: &Clients<'py>,
    text: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let types = py.import("telethon.tl.types")?;
    let peer = types.getattr("PeerUser")?.call1((202,))?;
    let message = types.getattr("Message")?.call(
        (),
        Some(&kw!(py; "id" => 2, "peer_id" => peer, "out" => true, "message" => text)),
    )?;
    let event = py
        .import("telethon.events")?
        .getattr("NewMessage")?
        .getattr("Event")?
        .call1((message,))?;
    event.call_method1("_set_client", (&clients.modify,))?;
    Ok(event)
}

fn row<'py>(
    runtime: &Bound<'py, PyAny>,
    plugin: &str,
    kind: &str,
    command: Option<&str>,
) -> PyResult<Bound<'py, PyAny>> {
    selected_row(runtime, plugin, kind, command, None)
}

fn selected_row<'py>(
    runtime: &Bound<'py, PyAny>,
    plugin: &str,
    kind: &str,
    command: Option<&str>,
    priority: Option<i32>,
) -> PyResult<Bound<'py, PyAny>> {
    for row in runtime.call_method0("registrations")?.try_iter()? {
        let row = row?;
        if let Some(group) = priority {
            if row.get_item("priority")?.extract::<i32>()? != group {
                continue;
            }
        }
        if row.get_item("plugin")?.extract::<String>()? == plugin
            && row.get_item("kind")?.extract::<String>()? == kind
            && row
                .get_item("command")?
                .extract::<Option<String>>()?
                .as_deref()
                == command
        {
            return Ok(row);
        }
    }
    Err(PyKeyError::new_err(format!("{plugin} {kind} {command:?}")))
}

fn dispatch<'py>(
    runtime: &Bound<'py, PyAny>,
    clients: &Clients<'py>,
    row: &Bound<'py, PyAny>,
    event: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let call = runtime.call_method1(
        "dispatch",
        (row.get_item("plugin")?, row.get_item("handler")?, event),
    )?;
    clients
        .event_loop
        .call_method1("run_until_complete", (call,))
}

fn run(test: impl FnOnce(Python<'_>) -> PyResult<()>) {
    // Real SDK extension lifetimes and event-loop setup are process-wide in this test interpreter.
    static SDK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = SDK_TESTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Python::with_gil(|py| test(py).inspect_err(|error| error.print(py))).unwrap();
}

#[test]
fn discovery_matches_installed_python_files_and_packages() {
    let dir = tempfile::tempdir().unwrap();
    for file in [
        "_legacy.py",
        "same.py",
        "stale.py.disabled",
        ".hidden.py",
        "tools__init__.py",
        "__init__.py",
    ] {
        fs::write(dir.path().join(file), "").unwrap();
    }
    for name in ["_package", "disabled.disabled", ".hidden", "native", "same"] {
        fs::create_dir(dir.path().join(name)).unwrap();
        fs::write(dir.path().join(name).join("__init__.py"), "").unwrap();
    }
    for name in ["native", "same"] {
        fs::write(dir.path().join(name).join("plugin.toml"), "").unwrap();
    }
    #[cfg(unix)]
    {
        let stale = dir.path().join("retired");
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("__init__.py"), "raise AssertionError('retired')").unwrap();
        std::os::unix::fs::symlink("missing-manifest", stale.join("plugin.toml")).unwrap();
    }
    let listed = crate::imports::entries(dir.path()).unwrap();
    assert_eq!(
        listed.keys().map(String::as_str).collect::<Vec<_>>(),
        ["_legacy", "_package", "same"]
    );
    assert_eq!(listed["same"], dir.path().join("same.py"));
    fs::write(dir.path().join("_package.py"), "").unwrap();
    assert!(crate::imports::entries(dir.path()).is_err());
    fs::remove_file(dir.path().join("_package.py")).unwrap();
    fs::write(dir.path().join("a.b.py"), "").unwrap();
    assert!(crate::imports::entries(dir.path()).is_err());
}

#[test]
fn discovery_uses_python_syntax_and_override_precedence() {
    run(|py| {
        use crate::dialect::{detect, settings, Dialect};
        let root = tempfile::tempdir()?;
        let path = root.path().join("example.py");
        assert!(
            detect(py, b"'import telethon'\nimport pyrogram as client", &path)? == Dialect::Pyro
        );
        assert!(
            detect(
                py,
                b"async def hl(context):\n    return context.arguments",
                &path
            )? == Dialect::Modify
        );
        for (source, wanted) in [
            ("message.edit(x, parse_mode='HTML')", Dialect::Modify),
            (
                "import pyrogram; msg.edit(x, parse_mode='html')",
                Dialect::Pyro,
            ),
            ("message.edit(inner(x, parse_mode='html'))", Dialect::Pyro),
            ("other.message.edit(x, parse_mode='html')", Dialect::Pyro),
            ("message.edit(x, parse_mode=ParseMode.HTML)", Dialect::Pyro),
        ] {
            assert!(detect(py, source.as_bytes(), &path)? == wanted, "{source}");
        }
        let package = root.path().join("package");
        fs::create_dir(&package)?;
        let init = package.join("__init__.py");
        fs::write(&init, "")?;
        fs::write(package.join("helper.py"), "import telethon")?;
        for name in ["native", "off.disabled", ".hidden"] {
            let dir = package.join(name);
            fs::create_dir(&dir)?;
            fs::write(dir.join("plugin.py"), "import pyrogram")?;
        }
        fs::write(package.join("native/plugin.toml"), "")?;
        let mut evidence = crate::dialect::inspect(py, b"", &init)?;
        crate::dialect::inspect_package(py, &init, &mut evidence)?;
        assert!(evidence.dialect() == Dialect::Modify);
        let data = root.path().join("data");
        fs::create_dir(&data)?;
        fs::write(data.join("plugin_origins.json"), r#"{"example":"modify"}"#)?;
        fs::write(
            data.join("plugin_dialects.json"),
            "\u{feff}{\"example\":\"pyro\"}",
        )?;
        assert!(settings(root.path())?["example"] == Dialect::Pyro);
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn native_handlers_and_late_imports_use_the_calling_plugin_scope() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"override":"modify"}"#,
        )?;
        fs::write(
            plugins.join("broken.py.disabled"),
            "raise AssertionError('disabled')",
        )?;
        fs::write(
            plugins.join("helper.py"),
            "from pagermaid.services import bot",
        )?;
        fs::write(
            plugins.join("direct.py"),
            r#"from pyrogram import Client, filters
from pagermaid import bot
import plugins.override as other
assert other.bot is not bot
@bot.on_edited_message(filters.regex("^take$"), group=3)
async def bound(client, msg):
    from . import helper
    from importlib import import_module
    assert helper.bot is client is import_module("pagermaid.services").bot
    msg.stop_propagation()
@Client.on_raw_update(group=7)
async def raw(client, update, users, chats):
    users[42] = update
@bot.on_deleted_messages(group=11)
def removed(client, messages):
    client.removed = [message.id for message in messages]
"#,
        )?;
        fs::write(
            plugins.join("override.py"),
            r#"import pyrogram
from pagermaid import bot
from plugins import direct
assert direct.bot is not bot
@bot.on(__import__("telethon").events.NewMessage(pattern="^take$"))
async def observe(event):
    from . import helper
    assert helper.bot is event.client is bot
    event.observed = event.pattern_match[0]
@bot.on(__import__("telethon").events.MessageDeleted)
async def removed(event):
    bot.removed = event.deleted_ids
"#,
        )?;
        fs::create_dir(plugins.join("direct"))?;
        fs::write(plugins.join("direct/plugin.toml"), "")?;
        fs::write(
            plugins.join("direct/__init__.py"),
            "raise AssertionError('native directory')",
        )?;
        let clients = clients(py)?;
        let builtin = py.import("builtins")?;
        let original_import = builtin.getattr("__import__")?;
        let importlib = py.import("importlib")?;
        let original_dynamic = importlib.getattr("import_module")?;
        let raw_types = py.import("pyrogram.raw.types")?;
        let native_status = raw_types.getattr("EmojiStatus")?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        assert!(builtin.getattr("__import__")?.is(&original_import));
        assert!(importlib.getattr("import_module")?.is(&original_dynamic));
        assert!(raw_types.getattr("EmojiStatus")?.is(&native_status));
        let until = raw_types.getattr("EmojiStatusUntil")?;
        let expires = until.call((), Some(&kw!(py; "document_id" => 6, "until" => 42)))?;
        assert!(expires.get_type().is(&native_status) && expires.is_instance(&until)?);
        let sdk = py.import("pyrogram.types")?;
        let chat_filter = sdk
            .getattr("ChatEventFilter")?
            .call((), Some(&kw!(py; "new_members" => true)))?;
        assert!(chat_filter.is_instance(&sdk.getattr("ChatEventLogFilters")?)?);
        assert!(chat_filter.getattr("member_joins")?.is_truthy()?);
        chat_filter.setattr("new_members", false)?;
        assert!(!chat_filter.getattr("member_joins")?.is_truthy()?);
        assert_eq!(runtime.call_method0("registrations")?.len()?, 5);
        assert!(!clients.pyro.getattr("__dict__")?.contains("add_handler")?);
        assert_eq!(
            clients.modify.call_method0("list_event_handlers")?.len()?,
            0
        );
        let edited = row(&runtime, "direct", "edited", None)?;
        assert_eq!(edited.get_item("priority")?.extract::<i32>()?, 3);
        let rejected = dispatch(
            &runtime,
            &clients,
            &edited,
            &pyro_message(py, &clients, "pass")?,
        )?;
        assert_eq!(rejected.extract::<String>()?, "skipped");
        assert!(dispatch(
            &runtime,
            &clients,
            &edited,
            &pyro_message(py, &clients, "take")?
        )?
        .extract::<bool>()?);
        let tl = row(&runtime, "override", "message", None)?;
        assert_eq!(tl.get_item("dialect")?.extract::<String>()?, "modify");
        let event = modify_event(py, &clients, "take")?;
        assert!(!dispatch(&runtime, &clients, &tl, &event)?.extract::<bool>()?);
        assert_eq!(event.getattr("observed")?.extract::<String>()?, "take");
        let users = PyDict::new(py);
        let update = py
            .import("pyrogram.raw.types")?
            .getattr("UpdateConfig")?
            .call0()?;
        let packet = (&update, &users, PyDict::new(py))
            .into_pyobject(py)?
            .into_any();
        let raw = selected_row(&runtime, "direct", "raw", None, Some(7))?;
        dispatch(&runtime, &clients, &raw, &packet)?;
        assert!(users.get_item(42)?.unwrap().is(&update));
        let py_deleted = selected_row(&runtime, "direct", "raw", None, Some(11))?;
        assert_eq!(
            dispatch(&runtime, &clients, &py_deleted, &packet)?.extract::<String>()?,
            "skipped"
        );
        let removed = py
            .import("pyrogram.raw.types")?
            .getattr("UpdateDeleteMessages")?
            .call(
                (),
                Some(&kw!(py;
            "messages" => vec![19, 22], "pts" => 2, "pts_count" => 2)),
            )?;
        let packet = (removed, PyDict::new(py), PyDict::new(py))
            .into_pyobject(py)?
            .into_any();
        dispatch(&runtime, &clients, &py_deleted, &packet)?;
        assert_eq!(
            clients.pyro.getattr("removed")?.extract::<Vec<i64>>()?,
            [19, 22]
        );
        let removed = py
            .import("telethon.tl.types")?
            .getattr("UpdateDeleteMessages")?
            .call1((vec![13, 15], 4, 2))?;
        removed.setattr("_entities", PyDict::new(py))?;
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "override", "raw", None)?,
            &removed,
        )?;
        assert_eq!(
            clients.modify.getattr("removed")?.extract::<Vec<i64>>()?,
            [13, 15]
        );
        clients.pyro.getattr("executor")?.call_method0("shutdown")?;
        clients
            .event_loop
            .call_method1("run_until_complete", (runtime.call_method0("shutdown")?,))?;
        assert!(!clients.pyro.hasattr("_pagermaid_dialogs")?);
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "set PAGERMAID_REVIEWED_PLUGINS to the two digest-verified original plugins"]
fn reviewed_plugins_make_native_sdk_requests() {
    run(|py| {
        let source = PathBuf::from(
            std::env::var_os("PAGERMAID_REVIEWED_PLUGINS")
                .expect("directory of verified original plugin files"),
        );
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        for (name, expected) in [
            (
                "get_status.py",
                "2d9ce5a786e92c43e8ff2d1db664751297fb4291d23224b808aaab817f721c46",
            ),
            (
                "hyperlink.py",
                "3af8ded48ab34701ffd050e23564ddd8fbfa9c78d21731a7244848400967160d",
            ),
        ] {
            let bytes = fs::read(source.join(name))?;
            let digest = py
                .import("hashlib")?
                .call_method1("sha256", (pyo3::types::PyBytes::new(py, &bytes),))?;
            assert_eq!(
                digest.call_method0("hexdigest")?.extract::<String>()?,
                expected
            );
            fs::write(plugins.join(name), bytes)?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let status_row = row(&runtime, "get_status", "message", Some("get_status"))?;
        let link_row = row(&runtime, "hyperlink", "message", Some("hl"))?;
        assert_eq!(status_row.get_item("dialect")?.extract::<String>()?, "pyro");
        assert!(status_row.get_item("need_admin")?.extract::<bool>()?);
        assert_eq!(link_row.get_item("dialect")?.extract::<String>()?, "modify");
        assert_eq!(runtime.call_method0("registrations")?.len()?, 4);

        let sdk = py.import("pyrogram.types")?;
        let raw = py.import("pyrogram.raw.types")?;
        let user = raw.getattr("User")?;
        let emoji = raw.getattr("EmojiStatus")?.call(
            (),
            Some(&kw!(py; "document_id" => 17, "until" => 1704067200)),
        )?;
        let owner = user.call((), Some(&kw!(py; "id" => 101, "first_name" => "Owner", "premium" => true, "is_self" => true, "emoji_status" => emoji)))?;
        let peer = user.call(
            (),
            Some(&kw!(py; "id" => 202, "first_name" => "Guest", "access_hash" => 202)),
        )?;
        let users = PyList::new(py, [&owner, &peer])?;
        let from = raw
            .getattr("PeerUser")?
            .call((), Some(&kw!(py; "user_id" => 101)))?;
        let to = raw
            .getattr("PeerUser")?
            .call((), Some(&kw!(py; "user_id" => 202)))?;
        let message = raw.getattr("Message")?.call(
            (),
            Some(&kw!(py; "id" => 1, "message" => "edited",
            "date" => 1700000000, "out" => true, "from_id" => from, "peer_id" => to)),
        )?;
        let update = raw.getattr("UpdateEditMessage")?.call(
            (),
            Some(&kw!(py; "message" => message, "pts" => 1, "pts_count" => 1)),
        )?;
        let reply = raw.getattr("Updates")?.call(
            (),
            Some(&kw!(py; "updates" => vec![update], "users" => users,
            "chats" => PyList::empty(py), "date" => 1700000000, "seq" => 1)),
        )?;
        let mock = py.import("unittest.mock")?.getattr("AsyncMock")?;
        // Network replies have gone through the TL decoder, including optional vectors.
        let buffer = py
            .import("io")?
            .call_method1("BytesIO", (reply.call_method0("write")?,))?;
        let reply = py
            .import("pyrogram.raw.core")?
            .getattr("TLObject")?
            .call_method1("read", (buffer,))?;
        let responses = PyList::new(py, [PyList::new(py, [&owner])?.into_any(), reply])?;
        let invoke = mock.call((), Some(&kw!(py; "side_effect" => responses)))?;
        clients.pyro.setattr("invoke", &invoke)?;
        let input_peer = raw
            .getattr("InputPeerUser")?
            .call((), Some(&kw!(py; "user_id" => 202, "access_hash" => 202)))?;
        clients.pyro.setattr(
            "resolve_peer",
            mock.call((), Some(&kw!(py; "return_value" => input_peer)))?,
        )?;
        clients.pyro.setattr(
            "me",
            sdk.getattr("User")?.call(
                (),
                Some(&kw!(py; "id" => 101, "is_self" => true, "is_premium" => true)),
            )?,
        )?;
        dispatch(
            &runtime,
            &clients,
            &status_row,
            &pyro_message(py, &clients, ",get_status")?,
        )?;
        let queries = invoke.getattr("await_args_list")?;
        assert_eq!(queries.len()?, 2);
        let status_query = queries.get_item(0)?.getattr("args")?.get_item(0)?;
        assert!(status_query.is_instance(
            &py.import("pyrogram.raw.functions.users")?
                .getattr("GetUsers")?
        )?);
        assert!(status_query
            .getattr("id")?
            .get_item(0)?
            .is_instance(&raw.getattr("InputUserSelf")?)?);
        let edit = queries.get_item(1)?.getattr("args")?.get_item(0)?;
        assert!(edit.is_instance(
            &py.import("pyrogram.raw.functions.messages")?
                .getattr("EditMessage")?
        )?);
        assert_eq!(
            edit.getattr("peer")?.getattr("user_id")?.extract::<i32>()?,
            202
        );
        assert_eq!(edit.getattr("id")?.extract::<i32>()?, 1);
        assert!(edit
            .getattr("message")?
            .extract::<String>()?
            .contains("2024-01-01 08:00:00"));
        let entity = edit.getattr("entities")?.get_item(0)?;
        assert!(entity.is_instance(&raw.getattr("MessageEntityCustomEmoji")?)?);
        assert_eq!(entity.getattr("document_id")?.extract::<i32>()?, 17);

        let tl = py.import("telethon.tl.types")?;
        let peer = tl.getattr("InputPeerUser")?.call1((202, 202))?;
        clients.modify.setattr(
            "get_input_entity",
            mock.call((), Some(&kw!(py; "return_value" => &peer)))?,
        )?;
        let event = modify_event(py, &clients, "-hl https://example.invalid/catalog")?;
        event.getattr("message")?.setattr("_input_chat", &peer)?;
        let update = tl
            .getattr("UpdateEditMessage")?
            .call1((event.getattr("message")?, 2, 1))?;
        let reply = tl.getattr("UpdateShort")?.call1((update, 1700000000))?;
        let call = mock.call((), Some(&kw!(py; "return_value" => reply)))?;
        clients.modify.setattr("_call", &call)?;
        dispatch(&runtime, &clients, &link_row, &event)?;
        let edits = call.getattr("await_args_list")?;
        assert_eq!(edits.len()?, 2);
        let query = |index: usize| edits.get_item(index)?.getattr("args")?.get_item(1);
        let first = query(0)?;
        assert_eq!(
            first.getattr("message")?.extract::<String>()?,
            "正在生成 . . ."
        );
        let second = query(1)?;
        assert!(second.is_instance(
            &py.import("telethon.tl.functions.messages")?
                .getattr("EditMessageRequest")?
        )?);
        assert_eq!(
            second.getattr("message")?.extract::<String>()?,
            "ㅤ".repeat(7)
        );
        assert!(second.getattr("no_webpage")?.is_truthy()?);
        assert_eq!(second.getattr("id")?.extract::<i32>()?, 2);
        let link = second.getattr("entities")?.get_item(0)?;
        assert!(link.is_instance(&tl.getattr("MessageEntityTextUrl")?)?);
        assert_eq!(
            link.getattr("url")?.extract::<String>()?,
            "https://example.invalid/catalog"
        );
        clients
            .event_loop
            .call_method1("run_until_complete", (runtime.call_method0("shutdown")?,))?;
        assert!(!clients.pyro.hasattr("_pagermaid_dialogs")?);
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn sdk_command_matches_use_literal_prefixes_and_preserve_plugin_captures() {
    const COMMAND: &str = r"(pi)ng(?:\1)?";
    const PLUGIN: &str = r#"from pagermaid.listener import listener
from pagermaid.version import pgm_telethon

async def capture(message):
    match = message.pattern_match if pgm_telethon else message.matches[0]
    message.captured = match.groups(), message.arguments

listener(command=r"(pi)ng(?:\1)?", ignore_edited=True)(capture)
listener(pattern=r"^,pyro:(\w+) (.+)$", ignore_edited=True)(capture)
"#;
    run(|py| {
        for dialect in ["pyro", "modify"] {
            let root = tempfile::tempdir()?;
            fs::create_dir(root.path().join("plugins"))?;
            fs::create_dir(root.path().join("data"))?;
            fs::write(
                root.path().join("data/plugin_dialects.json"),
                serde_json::json!({"probe": dialect}).to_string(),
            )?;
            fs::write(root.path().join("plugins/probe.py"), PLUGIN)?;
            let clients = clients(py)?;
            let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
            runtime.getattr("shared")?.get_item("sqlite")?.set_item(
                "pagermaid.command_prefixes",
                [",", "-", "!", "!p", "!!", "Q."],
            )?;
            let event = |text: &str| {
                if dialect == "pyro" {
                    pyro_message(py, &clients, text)
                } else {
                    modify_event(py, &clients, text)
                }
            };
            let command = row(&runtime, "probe", "message", Some(COMMAND))?;
            // The packet snapshot can outlive a prefix edit. A direct SDK
            // callback without this metadata consults the current settings.
            for (prefix, routed) in [
                (",", false),
                ("-", false),
                ("!!", false),
                ("Q.", false),
                ("👩‍💻!", true),
                ("/", true),
            ] {
                let spelling = format!("PiNg{prefix}");
                let message = event(&format!("{prefix}{spelling}  a\nb"))?;
                if prefix == "/" {
                    if dialect == "pyro" {
                        message.setattr("outgoing", false)?;
                    } else {
                        message.getattr("message")?.setattr("out", false)?;
                    }
                }
                if routed {
                    message.setattr("_pagermaid_match", (prefix, &spelling))?;
                }
                dispatch(&runtime, &clients, &command, &message)?;
                let (groups, args): (Vec<String>, String) =
                    message.getattr("captured")?.extract()?;
                assert_eq!(groups, [prefix, "Pi", " a\nb"]);
                assert_eq!(args, " a\nb");
            }
            let message = event(",ping all first  second")?;
            message.setattr("_pagermaid_match", (",", "ping all"))?;
            dispatch(&runtime, &clients, &command, &message)?;
            let (groups, args): (Vec<String>, String) = message.getattr("captured")?.extract()?;
            assert_eq!(groups, [",", "first  second"]);
            assert_eq!(args, "first  second");
            // Neither the ordinary nor the sudo prefix consumes a dialect name.
            for prefix in [",", "/"] {
                for qualifier in ["pM:", "pYro:", "modİfy:"] {
                    let message = event(&format!("{prefix}{qualifier}ping value"))?;
                    for routed in [false, true] {
                        if routed {
                            message.setattr("_pagermaid_match", (prefix, "ping"))?;
                        }
                        assert!(dispatch(&runtime, &clients, &command, &message)?.eq("skipped")?);
                    }
                }
            }
            for text in ["!ping", "q.ping", "arbitraryping"] {
                assert!(dispatch(&runtime, &clients, &command, &event(text)?)?.eq("skipped")?);
            }
            let raw = row(&runtime, "probe", "message", None)?;
            let message = event(",pyro:ping value")?;
            dispatch(&runtime, &clients, &raw, &message)?;
            let (groups, args): (Vec<String>, String) = message.getattr("captured")?.extract()?;
            assert_eq!(groups, ["ping", "value"]);
            assert_eq!(args, "value");
            clients.drive(runtime.call_method0("shutdown")?)?;
            clients.event_loop.call_method0("close")?;
        }
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn subcommands_sudo_and_conversation_waits() {
    run(|py| {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("plugins"))?;
        fs::write(
            root.path().join("plugins/ask.py"),
            r#"from pyrogram.types import Message
from pagermaid.listener import listener
from pagermaid.static import read_context
@listener(command="book", ignore_edited=True)
async def book(message): pass
@book.sub_command(command="page", priority=12, need_admin=True, ignore_edited=True)
async def page(bot, message: Message, config):
    assert config is not None and read_context[message.chat.id, message.id] is True
    message.capture = message.matches[0].groups(), message.arguments, message.parameter
    await message.edit("asked")
    async with bot.conversation(message.chat.id) as dialog:
        message.answer = await dialog.ask("next?")
"#,
        )?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        clients.drive(runtime.call_method0("startup")?)?;
        let handler = row(&runtime, "ask", "message", Some("page"))?;
        assert_eq!(handler.get_item("parent")?.extract::<String>()?, "book");
        assert_eq!(handler.get_item("priority")?.extract::<i32>()?, 12);
        assert_eq!(
            handler.get_item("permission")?.extract::<String>()?,
            "plugins_root.page"
        );
        let message = pyro_message(py, &clients, "/alias page a  b")?;
        message.setattr("outgoing", false)?;
        message.setattr("_pagermaid_match", ("/", "alias page"))?;
        let mock = py.import("unittest.mock")?.getattr("AsyncMock")?;
        let reply = mock.call((), Some(&kw!(py; "return_value" => &message)))?;
        message.setattr("reply", &reply)?;
        let input_peer = py
            .import("pyrogram.raw.types")?
            .getattr("InputPeerUser")?
            .call((), Some(&kw!(py; "user_id" => 202, "access_hash" => 202)))?;
        let resolve = mock.call((), Some(&kw!(py; "return_value" => input_peer)))?;
        clients.pyro.setattr("resolve_peer", &resolve)?;
        let prompt = pyro_message(py, &clients, "next?")?;
        prompt.setattr("id", 9)?;
        clients.pyro.setattr(
            "send_message",
            mock.call((), Some(&kw!(py; "return_value" => &prompt)))?,
        )?;
        let coroutine =
            runtime.call_method1("dispatch", ("ask", handler.get_item("handler")?, &message))?;
        let task = clients
            .event_loop
            .call_method1("create_task", (coroutine,))?;
        let asyncio = py.import("asyncio")?;
        let dialogs = clients.pyro.getattr("_pagermaid_dialogs")?;
        for _ in 0..12 {
            clients.drive(asyncio.call_method1("sleep", (0,))?)?;
            if dialogs.getattr("pending")?.is_truthy()? {
                break;
            }
            if task.call_method0("done")?.is_truthy()? {
                task.call_method0("result")?;
            }
        }
        assert!(dialogs.getattr("pending")?.is_truthy()?);
        reply.call_method1("assert_awaited_once_with", ("asked",))?;
        assert!(clients
            .drive(clients.pyro.call_method1("listen", (202,))?)
            .is_err());
        clients.drive(dialogs.call_method1("observe", (&prompt,))?)?;
        assert!(!task.call_method0("done")?.is_truthy()?);
        let answer = pyro_message(py, &clients, "go")?;
        answer.setattr("outgoing", false)?;
        clients.drive(dialogs.call_method1("observe", (&answer,))?)?;
        assert!(clients.drive(task)?.extract::<bool>()?);
        assert!(message.getattr("answer")?.is(&answer));
        assert!(answer.getattr("request")?.is(&prompt));
        resolve.call_method1("assert_awaited_once_with", (202,))?;
        let (groups, args, params): ((String, String), String, Vec<String>) =
            message.getattr("capture")?.extract()?;
        assert_eq!(groups, ("/".into(), "a  b".into()));
        assert_eq!(args, "page a  b");
        assert_eq!(params, ["page", "a", "", "b"]);
        assert_eq!(
            runtime.getattr("shared")?.get_item("read_context")?.len()?,
            0
        );
        assert!(!dialogs.getattr("pending")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        assert!(!clients.pyro.hasattr("listen")?);
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn patchable_accepts_func_and_preserves_identity() {
    const PROBE: &str = r#"
from inspect import isfunction, signature
from unittest import TestCase
from pagermaid import bot
from pyromod.utils import patch, patchable
from pyromod.utils.utils import patchable as leaf

def callback(value):
    return value

callback.patchable = False
assert leaf(func=callback) is callback and callback.patchable is True
assert patchable is leaf and isfunction(leaf)
assert leaf.__module__ == "pyromod.utils.utils" and str(signature(leaf)) == "(func)"
assert patchable(callback) is callback and callback(17) == 17

class Target:
    def label(self):
        return "original"

@patch(Target)
class Extension:
    @patchable
    def label(self):
        return self.oldlabel() + " + marked"

assert Target().label() == "original + marked"
with TestCase().assertRaises(TypeError):
    patchable(function=callback)
with TestCase().assertRaises(AttributeError):
    patchable(func=object())

bot.exported_decorator = leaf
"#;
    check_decorator_in_both_dialects(PROBE);
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn patch_accepts_obj_and_retains_original_methods() {
    const PROBE: &str = r#"
from inspect import isfunction, signature
from unittest import TestCase
from pagermaid import bot
from pyromod.utils import patch, patchable
from pyromod.utils.utils import patch as leaf

def check(decorate):
    class Base:
        def score(self, value):
            return 2 * value

    class Target(Base):
        keep = object()

    def extension(increment):
        class Extension:
            keep = None

            @patchable
            def score(self, value):
                return self.oldscore(value) + increment

            @patchable
            def added(self):
                return increment

        return Extension

    keep = Target.keep
    install = decorate(Target)
    assert isfunction(install) and str(signature(install)) == "(container)"
    first = extension(1)
    assert install(container=first) is first
    assert Target.keep is keep and Target.score is first.score
    assert Target().score(5) == 11 and Target.oldscore is Base.score
    assert Target().added() == 1 and Target.oldadded is None

    # The merged loader can recreate methods with the same module and qualified name.
    install(first)
    second = extension(4)
    assert install(second) is second
    assert Target().score(5) == 14 and Target.oldscore is Base.score
    assert Target().added() == 4 and Target.oldadded is None

check(lambda target: leaf(obj=target))
check(patch)
assert patch is leaf and isfunction(patch)
assert patch.__module__ == "pyromod.utils.utils" and str(signature(patch)) == "(obj)"
with TestCase().assertRaises(TypeError):
    patch(target=object())

bot.exported_decorator = patch
"#;
    check_decorator_in_both_dialects(PROBE);
}

fn check_decorator_in_both_dialects(probe: &str) {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"mark_pyro":"pyro","mark_modify":"modify"}"#,
        )?;
        for name in ["mark_pyro.py", "mark_modify.py"] {
            fs::write(plugins.join(name), probe)?;
        }

        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        let decorator = clients.pyro.getattr("exported_decorator")?;
        assert!(decorator.is(&clients.modify.getattr("exported_decorator")?));
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn restored_methods_work_on_sdk_classes_and_managed_instances() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir_all(plugins.join("_package"))?;
        fs::write(
            plugins.join("_package/__init__.py"),
            "from .helpers import Native",
        )?;
        fs::write(
            plugins.join("_package/helpers.py"),
            "from telethon import TelegramClient as Native",
        )?;
        fs::write(
            plugins.join("_pyro.py"),
            r#"import inspect
import pyrogram
from pyrogram.raw.types import EmojiStatusUntil
from pyromod import require_mod_version
from pagermaid.modules import __list_plugins, plugin_list
assert __list_plugins() == plugin_list == ["_package", "_pyro"]
assert require_mod_version()(function=len) is len
try:
    require_mod_version(2 ** 100)
except ImportError:
    pass
else:
    raise AssertionError("unsupported version")
assert str(inspect.signature(EmojiStatusUntil)) == "(*, document_id, until)"
"#,
        )?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        clients.drive(runtime.call_method0("startup")?)?;
        let mock = py.import("unittest.mock")?;
        let inspect = py.import("inspect")?;
        let pyro_class = py.import("pyrogram")?.getattr("Client")?;
        let modify_class = py.import("telethon")?.getattr("TelegramClient")?;
        let python_message = pyro_message(py, &clients, "hello")?;
        let modify_message = modify_event(py, &clients, "world")?.getattr("message")?;
        for (client, native, iter, instance) in [
            (&clients.pyro, &pyro_class, "get_dialogs", &python_message),
            (
                &clients.modify,
                &modify_class,
                "iter_dialogs",
                &modify_message,
            ),
        ] {
            let annotated = client.getattr("_pagermaid_legacy_types")?;
            let facade_class = annotated.getattr("Client")?;
            assert!(facade_class
                .downcast::<pyo3::types::PyType>()?
                .is_subclass(native)?);
            let values = mock.getattr("MagicMock")?.call0()?;
            values
                .getattr("__aiter__")?
                .setattr("return_value", vec![31, 72])?;
            let iterator = mock
                .getattr("Mock")?
                .call((), Some(&kw!(py; "return_value"=>values)))?;
            client.setattr(iter, &iterator)?;
            for cls in [&facade_class, native] {
                assert!(inspect
                    .call_method1("iscoroutinefunction", (cls.getattr("get_dialogs_list")?,))?
                    .is_truthy()?);
                assert_eq!(
                    clients
                        .drive(cls.call_method1("get_dialogs_list", (client,))?)?
                        .extract::<Vec<i32>>()?,
                    [31, 72]
                );
            }
            assert_eq!(
                clients
                    .drive(client.call_method0("get_dialogs_list")?)?
                    .extract::<Vec<i32>>()?,
                [31, 72]
            );
            assert_eq!(iterator.getattr("call_count")?.extract::<usize>()?, 1);
            instance.setattr("arguments", "hello world")?;
            for cls in [
                instance.get_type().into_any(),
                annotated.getattr("Message")?,
            ] {
                assert!(
                    cls.hasattr("safe_delete")?
                        && cls.hasattr("obtain_message")?
                        && cls.hasattr("delay_delete")?
                );
                let value = cls.call_method1("obtain_message", (instance,))?;
                let text = if iter == "iter_dialogs" {
                    clients.drive(value)?
                } else {
                    value
                };
                assert_eq!(text.extract::<String>()?, "hello world");
                clients.drive(cls.call_method1("delay_delete", (instance, 60))?)?;
            }
        }
        let scheduler = runtime.getattr("shared")?.get_item("scheduler")?;
        for id in [1, 2] {
            assert!(!scheduler
                .call_method1("get_job", (format!("202|{id}|delete_message"),))?
                .is_none());
        }
        let deletion = mock
            .getattr("AsyncMock")?
            .call((), Some(&kw!(py; "return_value"=>7)))?;
        clients.pyro.setattr("delete_messages", &deletion)?;
        assert_eq!(
            clients
                .drive(python_message.call_method1("safe_delete", (false,))?)?
                .extract::<i32>()?,
            7
        );
        let opts = deletion.getattr("await_args")?.getattr("kwargs")?;
        assert_eq!(opts.get_item("chat_id")?.extract::<i32>()?, 202);
        assert!(!opts.get_item("revoke")?.is_truthy()?);
        modify_message.setattr("delete",mock.getattr("AsyncMock")?.call((),Some(&kw!(py;
            "side_effect"=>py.import("builtins")?.getattr("ValueError")?.call1(("already deleted",))?)))?)?;
        assert!(!clients
            .drive(modify_message.call_method0("safe_delete")?)?
            .is_truthy()?);

        let typing = clients.pyro.getattr("_pagermaid_legacy_types")?;
        for cls in [&pyro_class, &typing.getattr("Client")?] {
            for name in ["listen", "ask"] {
                assert!(inspect
                    .call_method1("iscoroutinefunction", (cls.getattr(name)?,))?
                    .is_truthy()?);
            }
            let task = clients.event_loop.call_method1(
                "create_task",
                (cls.call_method1("listen", (&clients.pyro, 202))?,),
            )?;
            clients.drive(py.import("asyncio")?.call_method1("sleep", (0,))?)?;
            let waiting = clients.pyro.getattr("listening")?.get_item(202)?;
            assert!(waiting.get_item("future")?.hasattr("done")?);
            clients.drive(
                clients
                    .pyro
                    .getattr("_pagermaid_dialogs")?
                    .call_method1("observe", (&python_message,))?,
            )?;
            assert!(clients.drive(task)?.is(&python_message));
        }

        let raw = py.import("pyrogram.raw.types")?;
        let peer = raw
            .getattr("InputPeerChannel")?
            .call((), Some(&kw!(py;"channel_id"=>233,"access_hash"=>7)))?;
        clients.pyro.setattr(
            "resolve_peer",
            mock.getattr("AsyncMock")?
                .call((), Some(&kw!(py;"return_value"=>peer)))?,
        )?;
        let topic_cls = raw.getattr("ForumTopic")?;
        let topic = topic_cls.call_method1("__new__", (&topic_cls,))?;
        topic.setattr("id", 5)?;
        topic.setattr("top_message", 55)?;
        let forum = py
            .import("types")?
            .getattr("SimpleNamespace")?
            .call((), Some(&kw!(py;"topics"=>vec![topic])))?;
        let replies = PyList::new(
            py,
            [forum, py.None().into_bound(py), py.None().into_bound(py)],
        )?;
        let invoke = mock
            .getattr("AsyncMock")?
            .call((), Some(&kw!(py;"side_effect"=>replies)))?;
        clients.pyro.setattr("invoke", &invoke)?;
        assert!(clients
            .drive(
                pyro_class
                    .call_method1("read_chat_history", (&clients.pyro, -1000000000233_i64, 77))?
            )?
            .is_truthy()?);
        let calls = invoke.getattr("await_args_list")?;
        assert_eq!(calls.len()?, 3);
        let functions = py.import("pyrogram.raw.functions.messages")?;
        assert!(calls
            .get_item(0)?
            .getattr("args")?
            .get_item(0)?
            .is_instance(&functions.getattr("GetForumTopics")?)?);
        let read = calls.get_item(1)?.getattr("args")?.get_item(0)?;
        assert!(read.is_instance(&functions.getattr("ReadDiscussion")?)?);
        assert_eq!(read.getattr("read_max_id")?.extract::<i32>()?, 55);
        assert!(calls
            .get_item(2)?
            .getattr("args")?
            .get_item(0)?
            .is_instance(
                &py.import("pyrogram.raw.functions.channels")?
                    .getattr("ReadHistory")?
            )?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        assert!(!pyro_class.hasattr("ask")? && !modify_class.hasattr("get_dialogs_list")?);
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

fn issue_map(runtime: &Bound<'_, PyAny>) -> PyResult<std::collections::BTreeMap<String, String>> {
    let mut issues = std::collections::BTreeMap::new();
    for row in runtime.call_method0("issues")?.try_iter()? {
        let row = row?;
        assert_eq!(row.len()?, 3);
        assert_eq!(row.get_item("family")?.extract::<String>()?, "legacy");
        assert!(issues
            .insert(
                row.get_item("plugin")?.extract()?,
                row.get_item("error")?.extract()?
            )
            .is_none());
    }
    Ok(issues)
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn startup_isolates_broken_files_routes_hooks_and_jobs() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let files = root.path().join("plugins");
        fs::create_dir_all(files.join("b_broken"))?;
        fs::write(
            files.join("a_pyro.py"),
            r#"import pyrogram
from pagermaid import bot, scheduler
from pagermaid.hook import Hook
from pagermaid.listener import listener
bot.order.append("a_pyro")
@Hook.on_startup()
async def started():
    bot.order.append("healthy hook")
async def common():
    bot.order.append("shared hook")
async def unclaimed():
    bot.order.append("leaked foreign hook")
@scheduler.scheduled_job("interval", seconds=300, id="collision")
async def healthy_job(): pass
@listener(command="first", ignore_edited=True)
async def first(message):
    from importlib import import_module
    try:
        import_module("plugins.b_broken")
    except ImportError:
        message.observed = "pyro"
"#,
        )?;
        fs::write(
            files.join("b_broken/part.py"),
            "from pagermaid.services import bot",
        )?;
        fs::write(
            files.join("b_broken/__init__.py"),
            r#"import pyrogram
from functools import partial
from . import part
from plugins.a_pyro import common, unclaimed, listener as foreign_listener
from pagermaid import bot, scheduler
from pagermaid.hook import Hook, hook_functions
from pagermaid.listener import listener
bot.order.append("b_broken")
bot.unpublished.append(__name__.partition(".")[0])
@listener(command="partial", ignore_edited=True)
async def partial_route(message):
    raise AssertionError("bad route executed")
@bot.on_message(group=7)
async def native(client, message):
    raise AssertionError("bad native handler executed")
@Hook.on_startup()
async def broken_hook():
    bot.order.append("leaked hook")
hook_functions["startup"].add(partial(broken_hook))
Hook.on_startup()(common)
Hook.on_startup()(unclaimed)
foreign_listener(command="foreign", ignore_edited=True)(unclaimed)
scheduler.add_job(print, "interval", seconds=300, id="bad_external")
@scheduler.scheduled_job("interval", seconds=300, id="collision")
async def duplicate_job(): pass
raise RuntimeError("owner registration failed")
"#,
        )?;
        fs::write(
            files.join("c_dependent.py"),
            r#"import pyrogram
from pagermaid import bot
from pagermaid.listener import listener
bot.order.append("c_dependent")
bot.unpublished.append(__name__.partition(".")[0])
@listener(command="also_partial")
async def dependent(message): pass
try:
    from plugins import b_broken
except ImportError:
    pass
"#,
        )?;
        fs::write(files.join("d_syntax.py"), "if (:")?;
        fs::write(
            files.join("e_missing.py"),
            "import no_such_dependency_for_legacy_startup",
        )?;
        fs::write(
            files.join("z_modify.py"),
            r#"from telethon import events
from pagermaid import bot, scheduler
from pagermaid.hook import Hook
from plugins.a_pyro import common
bot.order.append("z_modify")
Hook.on_startup()(common)
@scheduler.scheduled_job("interval", seconds=300, id="second")
async def second_job(): pass
@bot.on(events.NewMessage(pattern="last"))
async def last(event):
    event.observed = "modify"
"#,
        )?;
        let clients = clients(py)?;
        let order = PyList::empty(py);
        clients.pyro.setattr("order", &order)?;
        clients.modify.setattr("order", &order)?;
        let unpublished = PyList::empty(py);
        clients.pyro.setattr("unpublished", &unpublished)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        assert_eq!(
            order.extract::<Vec<String>>()?,
            ["a_pyro", "b_broken", "c_dependent", "z_modify"]
        );
        let errors = issue_map(&runtime)?;
        assert_eq!(
            errors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["b_broken", "c_dependent", "d_syntax", "e_missing"]
        );
        assert!(errors["b_broken"].contains("owner registration failed"));
        assert!(errors["c_dependent"].contains("b_broken"));
        assert!(errors["d_syntax"].contains("SyntaxError"));
        assert!(errors["e_missing"].contains("no_such_dependency"));
        let list = runtime.call_method0("issues")?;
        list.get_item(0)?.set_item("error", "modified by caller")?;
        assert_eq!(issue_map(&runtime)?, errors);
        let loaded: Vec<String> = runtime
            .getattr("shared")?
            .get_item("_legacy_active_plugins")?
            .extract()?;
        assert_eq!(loaded, ["a_pyro", "z_modify"]);
        let modules = py
            .import("sys")?
            .getattr("modules")?
            .downcast_into::<PyDict>()?;
        let private_names: Vec<String> = unpublished.extract()?;
        assert_eq!(private_names.len(), 2);
        assert!(!modules
            .keys()
            .iter()
            .any(|k| k.extract::<String>().is_ok_and(|key| private_names
                .iter()
                .any(|n| key == *n || key.starts_with(&format!("{n}."))))));
        let rows = runtime.call_method0("registrations")?;
        assert_eq!(rows.len()?, 2);
        let message = pyro_message(py, &clients, ",first")?;
        for id in 0..8 {
            let rejected = runtime.call_method1("dispatch", ("b_broken", id.to_string(), &message));
            assert!(rejected.unwrap_err().is_instance_of::<PyKeyError>(py));
        }
        let scheduler = runtime.getattr("shared")?.get_item("scheduler")?;
        let jobs = scheduler.call_method0("get_jobs")?;
        assert_eq!(jobs.len()?, 3);
        assert!(!scheduler
            .call_method1("get_job", ("reload.clear_read_context",))?
            .is_none());
        assert_eq!(
            scheduler
                .call_method1("get_job", ("collision",))?
                .getattr("func")?
                .getattr("__name__")?
                .extract::<String>()?,
            "healthy_job"
        );
        assert!(!scheduler.call_method1("get_job", ("second",))?.is_none());
        clients.drive(runtime.call_method0("startup")?)?;
        let mut hooks = order.extract::<Vec<String>>()?.split_off(4);
        hooks.sort();
        assert_eq!(hooks, ["healthy hook", "shared hook"]);
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "a_pyro", "message", Some("first"))?,
            &message,
        )?;
        assert_eq!(message.getattr("observed")?.extract::<String>()?, "pyro");
        let event = modify_event(py, &clients, "last")?;
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "z_modify", "message", None)?,
            &event,
        )?;
        assert_eq!(event.getattr("observed")?.extract::<String>()?, "modify");
        assert_eq!(
            order
                .extract::<Vec<String>>()?
                .iter()
                .filter(|n| *n == "b_broken")
                .count(),
            1
        );
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn failed_cycle_does_not_replay_or_discard_independent_nested_imports() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let files = root.path().join("plugins");
        let data = root.path().join("data");
        fs::create_dir_all(&files)?;
        fs::create_dir_all(&data)?;
        fs::write(
            data.join("plugin_dialects.json"),
            r#"{"a":"pyro","b":"pyro","c":"pyro","d":"pyro","e":"pyro","f":"pyro","g":"pyro"}"#,
        )?;
        fs::write(files.join("a.py"),"from pagermaid import bot\nbot.order.append('a')\nimport plugins.b\nimport plugins.c.part\nraise RuntimeError('late failure')")?;
        fs::write(
            files.join("b.py"),
            r#"from pagermaid import bot, scheduler
import plugins.a
from pagermaid.listener import listener
bot.order.append("b")
scheduler.add_job(print, "interval", seconds=300, id="bad_nested")
@listener(command="cycle", ignore_edited=True)
async def cycle(message): pass
"#,
        )?;
        fs::create_dir(files.join("c"))?;
        fs::write(files.join("c/__init__.py"), "from . import part")?;
        fs::write(
            files.join("c/part.py"),
            r#"from pagermaid import bot, scheduler
from pagermaid.listener import listener
bot.order.append("c")
scheduler.add_job(print, "interval", seconds=300, id="good_nested")
@listener(command="kept", ignore_edited=True)
async def kept(message): message.kept=True
"#,
        )?;
        fs::write(
            files.join("d.py"),
            "from pagermaid import bot\nbot.order.append('d')\nfrom plugins import b",
        )?;
        fs::write(
            files.join("e.py"),
            "from pagermaid import bot\nbot.order.append('e')\nif False:\n    import plugins.a",
        )?;
        fs::write(files.join("fragile.py"),"from pagermaid import bot\nbot.order.append('fragile')\nraise LookupError('helper broke')")?;
        fs::write(files.join("f.py"), "import fragile")?;
        fs::write(files.join("g.py"), "from plugins import fragile")?;
        let clients = clients(py)?;
        let order = PyList::empty(py);
        clients.pyro.setattr("order", &order)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let errors = issue_map(&runtime)?;
        assert_eq!(
            errors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a", "b", "d", "f", "fragile", "g"]
        );
        assert!(errors["b"].contains("a"));
        assert_eq!(
            order.extract::<Vec<String>>()?,
            ["a", "b", "c", "d", "e", "fragile"]
        );
        let jobs = runtime
            .getattr("shared")?
            .get_item("scheduler")?
            .call_method0("get_jobs")?;
        let ids: Vec<String> = jobs
            .try_iter()?
            .map(|job| job?.getattr("id")?.extract())
            .collect::<PyResult<_>>()?;
        assert_eq!(ids, ["reload.clear_read_context", "good_nested"]);
        assert_eq!(runtime.call_method0("registrations")?.len()?, 1);
        let message = pyro_message(py, &clients, ",kept")?;
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "c", "message", Some("kept"))?,
            &message,
        )?;
        assert!(message.getattr("kept")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        fs::write(data.join("plugin_dialects.json"), "broken configuration")?;
        assert!(install(py, root.path(), &clients.bridge).is_err());
        fs::write(data.join("plugin_dialects.json"), "{}")?;
        clients.pyro.setattr("dispatcher", py.None())?;
        assert!(install(py, root.path(), &clients.bridge).is_err());
        assert!(!clients.pyro.getattr("__dict__")?.contains("add_handler")?);
        assert!(!py
            .import("pyrogram")?
            .getattr("Client")?
            .hasattr("_pagermaid_sdk_extensions")?);
        let empty_root = tempfile::tempdir()?;
        let empty = install(py, empty_root.path(), &clients.bridge)?.into_bound(py);
        assert!(issue_map(&empty)?.is_empty());
        assert_eq!(empty.call_method0("registrations")?.len()?, 0);
        clients.drive(empty.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn load_all_imports_a_copy_of_the_list_in_the_current_generation() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::write(
            plugins.join("kept.py"),
            r#"import sys, pyrogram
from pagermaid import bot
from pagermaid.modules import plugin_list
from pagermaid.common.plugin import plugin_manager
from pagermaid.common.reload import load_all
from pagermaid.hook import Hook, hook_functions
bot.order.append("kept")
bot.kept = sys.modules[__name__]
bot.list_ref = plugin_list
local = plugin_manager.load_local_plugins
def refresh():
    bot.order.append("pyro manager")
    return local()
plugin_manager.load_local_plugins = refresh
@Hook.on_startup()
async def started():
    bot.order.append("startup")
    await load_all()
@bot.on_message()
async def kept(client, message):
    message.kept = client.kept
"#,
        )?;
        let clients = clients(py)?;
        let order = PyList::empty(py);
        clients.pyro.setattr("order", &order)?;
        clients.modify.setattr("order", &order)?;
        let wire = py.import("unittest.mock")?.getattr("Mock")?.call0()?;
        clients.bridge.setattr("wire", &wire)?;
        let publish = wire.getattr("publish_registrations")?;
        let receipt = clients.event_loop.call_method0("create_future")?;
        publish.setattr("return_value", &receipt)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        clients.bridge.setattr("runtime", &runtime)?;
        let original = row(&runtime, "kept", "message", None)?;
        let kept = clients.pyro.getattr("kept")?;
        let callback = kept.getattr("kept")?;
        let listed = clients
            .pyro
            .getattr("list_ref")?
            .downcast_into::<PyList>()?;

        fs::create_dir(plugins.join("z_modify"))?;
        fs::write(plugins.join("z_modify/__init__.py"), "from . import part")?;
        fs::write(
            plugins.join("z_modify/part.py"),
            r#"from telethon import TelegramClient, events
from pagermaid import bot
from pagermaid.modules import plugin_list
from pagermaid.common.plugin import plugin_manager
from pagermaid.hook import Hook, hook_functions
from plugins import kept
assert isinstance(bot, TelegramClient) and kept.bot is not bot
assert kept is kept.bot.kept and plugin_list is kept.plugin_list
assert hook_functions is kept.hook_functions
bot.order.append("z_modify")
import latehelper
assert latehelper.bot is bot
plugin_list.extend(["deferred", "latehelper"])
local = plugin_manager.load_local_plugins
def refresh():
    bot.order.append("modify manager")
    return local()
plugin_manager.load_local_plugins = refresh
@Hook.load_success()
async def loaded(client):
    assert client is bot
    bot.order.append("load success")
@bot.on(events.NewMessage())
async def added(event):
    event.observed = event.client is bot
"#,
        )?;
        fs::write(
            plugins.join("latehelper.py"),
            "from pagermaid import bot\nbot.order.append('helper')",
        )?;
        fs::write(
            plugins.join("deferred.py"),
            "from pagermaid import bot\nfrom plugins import kept\nassert bot is not kept.bot\nbot.order.append('deferred')",
        )?;
        fs::write(
            plugins.join("unlisted.py"),
            "from pagermaid import bot\nbot.order.append('unlisted')",
        )?;
        fs::write(
            plugins.join("a_pyro.py"),
            r#"from pyrogram import Client
from pagermaid import bot
from plugins import kept
from pagermaid.common.plugin import plugin_manager
assert isinstance(bot, Client) and bot is kept.bot
assert plugin_manager is kept.plugin_manager
bot.order.append("a_pyro")
@Client.on_message(group=5)
async def added(client, message):
    message.observed = client is bot
"#,
        )?;
        listed.call_method1(
            "extend",
            (["missing", "z_modify", "a_pyro", "z_modify", "missing"],),
        )?;
        clients.drive(runtime.call_method0("startup")?)?;
        clients.drive(runtime.call_method0("reloaded")?)?;
        assert_eq!(
            order.extract::<Vec<String>>()?,
            ["kept", "pyro manager", "startup", "pyro manager"]
        );
        assert_eq!(publish.getattr("call_count")?.extract::<usize>()?, 0);
        order.call_method0("clear")?;

        let task = clients
            .event_loop
            .call_method1("create_task", (kept.call_method0("load_all")?,))?;
        clients.drive(py.import("asyncio")?.call_method1("sleep", (0,))?)?;
        assert_eq!(
            order.extract::<Vec<String>>()?,
            [
                "z_modify",
                "helper",
                "a_pyro",
                "modify manager",
                "pyro manager"
            ]
        );
        assert_eq!(publish.getattr("call_count")?.extract::<usize>()?, 1);
        assert!(!task.call_method0("done")?.is_truthy()?);
        assert_eq!(runtime.call_method0("registrations")?.len()?, 3);
        receipt.call_method1("set_result", (py.None(),))?;
        clients.drive(task)?;
        assert_eq!(
            &order.extract::<Vec<String>>()?[5..],
            ["load success", "startup"]
        );
        assert!(issue_map(&runtime)?.is_empty());
        assert!(kept.getattr("kept")?.is(&callback));
        assert!(kept.getattr("plugin_list")?.is(&listed));

        assert!(!listed.contains("missing")?);
        fs::write(
            plugins.join("missing.py"),
            "from pagermaid import bot\nbot.order.append('now installed')",
        )?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"deferred":"modify","kept":"modify"}"#,
        )?;
        listed.append("missing")?;
        order.call_method0("clear")?;
        clients.drive(runtime.call_method0("load_all")?)?;
        clients.drive(runtime.call_method0("load_all")?)?;
        assert_eq!(
            order.extract::<Vec<String>>()?,
            [
                "deferred",
                "now installed",
                "modify manager",
                "pyro manager",
                "load success",
                "startup",
                "modify manager",
                "pyro manager",
                "load success",
                "startup",
            ]
        );
        assert_eq!(publish.getattr("call_count")?.extract::<usize>()?, 1);
        assert!(runtime
            .call_method1("refresh_plugins", ("load_all",))?
            .is_none());
        let message = pyro_message(py, &clients, "test")?;
        dispatch(&runtime, &clients, &original, &message)?;
        assert!(message.getattr("kept")?.is(&kept));
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "a_pyro", "message", None)?,
            &message,
        )?;
        assert!(message.getattr("observed")?.is_truthy()?);
        let event = modify_event(py, &clients, "test")?;
        dispatch(
            &runtime,
            &clients,
            &row(&runtime, "z_modify", "message", None)?,
            &event,
        )?;
        assert!(event.getattr("observed")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn load_all_rolls_back_failed_entries_and_retries_only_publication() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir_all(plugins.join("anchor"))?;
        fs::write(
            plugins.join("anchor/__init__.py"),
            r#"from pagermaid import bot, scheduler
from pagermaid.hook import Hook
from pagermaid.listener import listener
on_loaded = Hook.load_success()
schedule = scheduler.add_job
original_job = schedule(print, "interval", seconds=300, id="original")
bot.order.append("anchor")
async def external(): bot.order.append("leaked hook")
@listener(command="anchor", ignore_edited=True)
async def anchored(message): message.anchored = True
"#,
        )?;
        let clients = clients(py)?;
        let order = PyList::empty(py);
        clients.pyro.setattr("order", &order)?;
        let wire = py.import("unittest.mock")?.getattr("Mock")?.call0()?;
        let publish = wire.getattr("publish_registrations")?;
        clients.bridge.setattr("wire", &wire)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        clients.bridge.setattr("runtime", &runtime)?;
        clients.drive(runtime.call_method0("startup")?)?;
        let original = runtime.call_method0("registrations")?;
        let shared = runtime.getattr("shared")?;
        let listed = shared.get_item("_legacy_active_plugins")?;
        let scheduler = shared.get_item("scheduler")?;
        let job = scheduler.call_method1("get_job", ("original",))?;
        fs::write(
            plugins.join("broken.py"),
            r#"from plugins import anchor
from pagermaid import bot, scheduler
bot.order.append("broken")
anchor.on_loaded(anchor.external)
anchor.listener(command="leaked", ignore_edited=True)(anchor.external)
anchor.schedule(print, "interval", seconds=300, id="leaked")
scheduler.add_job(print, "interval", seconds=600, id="original", replace_existing=True)
from plugins.anchor import badpart
"#,
        )?;
        fs::write(
            plugins.join("anchor/badpart.py"),
            "raise ValueError('failed submodule')",
        )?;
        fs::write(plugins.join("dependent.py"), "from plugins import broken")?;
        fs::write(
            plugins.join("off.py.disabled"),
            "raise AssertionError('disabled')",
        )?;
        fs::write(
            root.path().join("outside.py"),
            "from pagermaid import bot\nbot.order.append('escaped')",
        )?;
        fs::create_dir(plugins.join("native"))?;
        fs::write(plugins.join("native/plugin.toml"), "")?;
        fs::write(
            plugins.join("native/__init__.py"),
            "from pagermaid import bot\nbot.order.append('native')",
        )?;
        fs::write(plugins.join("ambiguous.py"), "")?;
        fs::create_dir(plugins.join("ambiguous"))?;
        fs::write(plugins.join("ambiguous/__init__.py"), "")?;
        fs::write(
            plugins.join("unlisted.bad.py"),
            "raise AssertionError('unlisted')",
        )?;
        listed.call_method1(
            "extend",
            ([
                "broken",
                "dependent",
                "../outside",
                "native",
                "off",
                "missing",
                "ambiguous",
                "broken",
            ],),
        )?;
        let rejected = clients.event_loop.call_method0("create_future")?;
        rejected.call_method1(
            "set_exception",
            (py.import("builtins")?
                .getattr("RuntimeError")?
                .call1(("publication refused",))?,),
        )?;
        let cancelled = clients.event_loop.call_method0("create_future")?;
        cancelled.call_method0("cancel")?;
        let accepted = clients.event_loop.call_method0("create_future")?;
        accepted.call_method1("set_result", (py.None(),))?;
        publish.setattr(
            "side_effect",
            PyList::new(py, [&rejected, &cancelled, &accepted])?,
        )?;

        let error = clients
            .drive(runtime.call_method0("load_all")?)
            .unwrap_err();
        assert!(error.to_string().contains("publication refused"));
        let issues = issue_map(&runtime)?;
        assert_eq!(
            issues.keys().map(String::as_str).collect::<Vec<_>>(),
            ["broken", "dependent"]
        );
        assert!(issues["broken"].contains("failed submodule"));
        assert!(listed.is(&shared.get_item("_legacy_active_plugins")?));
        assert_eq!(listed.extract::<Vec<String>>()?, ["anchor"]);
        assert!(runtime.call_method0("registrations")?.eq(&original)?);
        assert_eq!(scheduler.call_method0("get_jobs")?.len()?, 2);
        assert!(!scheduler
            .call_method1("get_job", ("reload.clear_read_context",))?
            .is_none());
        assert!(scheduler.call_method1("get_job", ("original",))?.is(&job));
        clients.drive(runtime.call_method0("startup")?)?;
        clients.drive(runtime.call_method0("reloaded")?)?;
        assert_eq!(publish.getattr("call_count")?.extract::<usize>()?, 1);

        assert!(clients
            .drive(runtime.call_method0("load_all")?)
            .unwrap_err()
            .is_instance(py, &py.import("asyncio")?.getattr("CancelledError")?));
        clients.drive(runtime.call_method0("load_all")?)?;
        listed.call_method1("append", ("broken",))?;
        clients.drive(runtime.call_method0("load_all")?)?;
        assert_eq!(publish.getattr("call_count")?.extract::<usize>()?, 3);
        assert_eq!(order.extract::<Vec<String>>()?, ["anchor", "broken"]);
        assert_eq!(listed.extract::<Vec<String>>()?, ["anchor"]);
        assert_eq!(issue_map(&runtime)?, issues);
        let message = pyro_message(py, &clients, ",anchor")?;
        dispatch(&runtime, &clients, &original.get_item(0)?, &message)?;
        assert!(message.getattr("anchored")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn reacted_filter_accepts_historical_arguments() {
    const PROBE: &str = r#"
from inspect import iscoroutine, iscoroutinefunction, signature
from unittest import TestCase
from pagermaid import bot
from pagermaid.enums import Message
from pagermaid.listener import raw_listener
from pyrogram.filters import Filter
from pyrogram.types import Message as SDKMessage
from pyromod.utils.mod_filters import reacted_filter, reacted

def historical(_, __, m: Message):
    pass

class NoTruthTest:
    def __bool__(self):
        raise AssertionError("the filter tested the truth of reactions")

class ReactionError(Exception):
    pass

class BrokenMessage:
    @property
    def reactions(self):
        raise ReactionError("reading reactions failed")

def check(message, run):
    case = TestCase()
    assert isinstance(reacted, Filter) and issubclass(Message, SDKMessage)
    bound = reacted.__call__
    assert bound.__self__ is reacted and bound.__func__ is reacted_filter
    assert iscoroutinefunction(reacted_filter) and iscoroutinefunction(bound)

    calls = (
        lambda m: reacted_filter(reacted, bot, m),
        lambda m: reacted_filter(_=reacted, __=bot, m=m),
        lambda m: reacted_filter(reacted, __=bot, m=m),
        lambda m: reacted(bot, m),
        lambda m: reacted(__=bot, m=m),
    )
    def check_message(m, expected):
        for call in calls:
            pending = call(m)
            assert iscoroutine(pending)
            if isinstance(expected, type):
                with case.assertRaises(expected):
                    run(pending)
            else:
                case.assertIs(run(pending), expected)

    for value in (None, [], False, ["like"], NoTruthTest()):
        message.reactions = value
        check_message(message, value is not None)
    check_message(object(), AttributeError)
    check_message(BrokenMessage(), ReactionError)

    for target, prefix in ((reacted_filter, (reacted, bot)), (reacted, (bot,))):
        for args, kwargs in (
            (prefix, {}),
            (prefix, {"message": message}),
            (prefix + (message,), {"m": message}),
            (prefix + (message, message), {}),
        ):
            with case.assertRaises(TypeError):
                unexpected = target(*args, **kwargs)
                if iscoroutine(unexpected):
                    unexpected.close()

    case.assertEqual(signature(reacted_filter), signature(historical))
    case.assertEqual(signature(reacted), signature(historical.__get__(reacted)))
    case.assertEqual(reacted_filter.__module__, "pyromod.utils.mod_filters")
    case.assertEqual(reacted_filter.__name__, "reacted_filter")

bot.check_reacted = check

@raw_listener(reacted)
async def observe(message):
    message.reaction_seen = True
"#;
    run(|py| {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("plugins"))?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"reaction_probe":"pyro"}"#,
        )?;
        fs::write(root.path().join("plugins/reaction_probe.py"), PROBE)?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        let message = pyro_message(py, &clients, "probe")?;
        clients.pyro.call_method1(
            "check_reacted",
            (&message, clients.event_loop.getattr("run_until_complete")?),
        )?;

        let listener = row(&runtime, "reaction_probe", "message", None)?;
        message.setattr("reactions", py.None())?;
        assert_eq!(
            dispatch(&runtime, &clients, &listener, &message)?.extract::<String>()?,
            "skipped"
        );
        assert!(!message.hasattr("reaction_seen")?);
        message.setattr("reactions", PyList::empty(py))?;
        dispatch(&runtime, &clients, &listener, &message)?;
        assert!(message.getattr("reaction_seen")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn conversation_aenter_accepts_await_and_async_with() {
    const PROBE: &str = r#"
import asyncio
from inspect import Parameter, Signature, iscoroutinefunction, signature
from unittest import TestCase
from unittest.mock import AsyncMock, patch
from pagermaid import bot
from pyrogram.raw.types import InputPeerChannel, InputPeerChat, InputPeerSelf, InputPeerUser
from pyromod.utils.conversation import Conversation
from pyromod.utils.errors import AlreadyInConversationError

@bot.on_message()
async def probe(client, message):
    case = TestCase()
    case.assertIs(client, bot)
    user_id = message.chat.id
    user = InputPeerUser(user_id=user_id, access_hash=17)
    peers = {
        "alice": user, user_id: user,
        "group": InputPeerChat(chat_id=31),
        "channel": InputPeerChannel(channel_id=41, access_hash=23),
        "me": InputPeerSelf(),
    }
    resolve = AsyncMock(side_effect=peers.__getitem__)
    get_chat = AsyncMock(return_value=message.chat)
    with patch.object(bot, "resolve_peer", resolve), patch.object(bot, "get_chat", get_chat):
        conv = Conversation(bot, "alice")
        case.assertIs(await Conversation.__aenter__(self=conv), conv)
        resolve.assert_awaited_once_with("alice")
        case.assertIs(bot._mod_conversations[user_id], conv)
        await conv.__aexit__(None, None, None)

        case.assertTrue(iscoroutinefunction(Conversation.__aenter__))
        case.assertTrue(iscoroutinefunction(conv.__aenter__))
        case.assertEqual(signature(Conversation.__aenter__),
                         Signature([Parameter("self", Parameter.POSITIONAL_OR_KEYWORD)]))
        case.assertEqual(signature(conv.__aenter__), Signature())
        case.assertIs(await conv.__aenter__(), conv)
        resolve.assert_awaited_with(user_id)
        await conv.__aexit__(None, None, None)

        for address, chat_id in (("group", -31), ("channel", -1_000_000_000_041), ("me", user_id)):
            async with bot.conversation(address) as entered:
                case.assertIsInstance(entered, Conversation)
                case.assertIs(bot._mod_conversations[chat_id], entered)
                resolve.assert_awaited_with(address)
            case.assertNotIn(chat_id, bot._mod_conversations)
        get_chat.assert_awaited_once_with("me")

        class BodyError(Exception):
            pass

        with case.assertRaises(BodyError):
            async with conv as entered:
                case.assertIs(entered, conv)
                with case.assertRaises(AlreadyInConversationError):
                    await bot.conversation("alice").__aenter__()
                case.assertIs(bot._mod_conversations[user_id], conv)
                raise BodyError()

        async with conv as entered:
            case.assertIs(entered, conv)
            conv.cancel()
            case.assertNotIn(user_id, bot._mod_conversations)
            # Cancellation releases the chat, but this object's context is still open.
            with case.assertRaises(AlreadyInConversationError):
                await conv.__aenter__()

        pending = asyncio.get_running_loop().create_future()
        try:
            with patch.dict(bot.listening, {user_id: {"future": pending}}):
                with case.assertRaises(AlreadyInConversationError):
                    await conv.__aenter__()
                case.assertFalse(pending.done())
        finally:
            pending.cancel()
        async with conv as entered:
            case.assertIs(entered, conv)
    message.conversation_checked = True
"#;
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::write(plugins.join("conversation_probe.py"), PROBE)?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        let handler = row(&runtime, "conversation_probe", "message", None)?;
        assert_eq!(handler.get_item("dialect")?.extract::<String>()?, "pyro");
        let message = pyro_message(py, &clients, "probe")?;
        dispatch(&runtime, &clients, &handler, &message)?;
        assert!(message.getattr("conversation_checked")?.is_truthy()?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn retire_passive_single_file_commands_without_replacing_shared_services() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"p":"pyro","m":"modify","other":"pyro"}"#,
        )?;
        for (id, body) in [
            ("p", "from pagermaid.listener import listener\n@listener(command='p')\nasync def p(message):\n    pass\n"),
            ("m", "from pagermaid.listener import listener\n@listener(command='m')\nasync def m(context):\n    pass\n"),
            ("other", "from pagermaid.listener import listener\nfrom pagermaid.services import bot\n@listener(command='other')\nasync def other(message):\n    bot.kept_counter = 7\n"),
        ] {
            fs::write(plugins.join(format!("{id}.py")), body)?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        assert!(!runtime.hasattr("unload")?);
        assert!(!runtime.hasattr("can_unload")?);
        let shared = runtime.getattr("shared")?;
        let scheduler = shared.get_item("scheduler")?;
        let listed = shared.get_item("_legacy_active_plugins")?;
        let other = row(&runtime, "other", "message", Some("other"))?;
        assert!(!crate::can_unload(&runtime, "other")?);
        for (id, kind) in [("p", "pyro"), ("m", "modify")] {
            let old = row(&runtime, id, "message", Some(id))?;
            assert!(old.get_item("dialect")?.eq(kind)?);
            let text = format!("-{id}");
            let message = if id == "p" {
                pyro_message(py, &clients, &text)?
            } else {
                modify_event(py, &clients, &text)?
            };
            // Ordinary facade dispatch is a tracked host lease, unlike a
            // plugin retaining a raw CommandHandler callable.
            dispatch(&runtime, &clients, &old, &message)?;
            assert!(crate::can_unload(&runtime, id)?);
            assert!(!crate::unload(&runtime, id)?);
            assert!(listed.contains(id)?);
            fs::write(plugins.join("other.py"), "# a different entrypoint")?;
            assert!(!crate::can_unload(&runtime, id)?);
            fs::write(plugins.join("other.py"), "from pagermaid.listener import listener\nfrom pagermaid.services import bot\n@listener(command='other')\nasync def other(message):\n    bot.kept_counter = 7\n")?;
            if id == "p" {
                fs::remove_file(plugins.join(format!("{id}.py")))?;
            } else {
                fs::rename(
                    plugins.join(format!("{id}.py")),
                    plugins.join(format!("{id}.py.disabled")),
                )?;
            }
            assert!(crate::unload(&runtime, id)?);
            assert!(!listed.contains(id)?);
            assert!(!crate::can_unload(&runtime, id)?);
            assert!(dispatch(&runtime, &clients, &old, py.None().bind(py))?.eq("skipped")?);
            assert!(row(&runtime, id, "message", Some(id)).is_err());
            assert!(row(&runtime, "other", "message", Some("other"))?.eq(&other)?);
            assert!(shared.get_item("scheduler")?.is(&scheduler));
            assert_eq!(
                runtime.call_method0("_wire_registrations")?.len()?,
                if id == "p" { 4 } else { 2 },
            );
        }
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn retire_declines_importers_and_packages() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(plugins.join("a.py"), "from pagermaid.listener import listener\n@listener(command='a')\nasync def a(message):\n    pass\n")?;
        fs::write(plugins.join("b.py"), "from plugins.a import a\n")?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let before = runtime.call_method0("_wire_registrations")?;
        assert!(!crate::can_unload(&runtime, "a")?);
        assert!(before.eq(runtime.call_method0("_wire_registrations")?)?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn retire_pristine_command_declines_after_first_dispatch_even_before_callback() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        for id in ["unused", "used"] {
            fs::write(
                plugins.join(format!("{id}.py")),
                format!(
                    "import asyncio\nfrom pagermaid.listener import listener\n\n@listener(command='{id}', ignore_edited=True)\nasync def command(message):\n    await asyncio.sleep(0)\n"
                ),
            )?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        assert!(crate::can_unload(&runtime, "unused")?);
        assert!(crate::can_unload(&runtime, "used")?);
        let registration = row(&runtime, "used", "message", Some("used"))?;
        // Construct a dispatch coroutine but don't run its filter, demonstrating
        // admission permanently fences the opaque-body lane.
        let future = runtime.call_method1(
            "dispatch",
            (
                "used",
                registration.get_item("handler")?,
                pyro_message(py, &clients, "never matches")?,
            ),
        )?;
        future.call_method0("close")?;
        assert!(!crate::can_unload(&runtime, "used")?);
        fs::remove_file(plugins.join("unused.py"))?;
        assert!(crate::unload(&runtime, "unused")?);
        assert!(row(&runtime, "used", "message", Some("used")).is_ok());
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires pinned real SDKs"]
fn reconcile_stages_fresh_module_and_preserves_order_and_peer() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"a":"pyro","z":"pyro","m":"modify","n":"modify"}"#,
        )?;
        let source = "from pagermaid.listener import listener\n@listener(command='same')\nasync def equivalent(message): pass\n";
        for name in ["a", "z", "m"] {
            fs::write(plugins.join(format!("{name}.py")), source)?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let entries = || runtime.call_method0("_wire_registrations");
        let original = entries()?;
        let old = row(&runtime, "a", "message", Some("same"))?;
        let peer = row(&runtime, "z", "message", Some("same"))?;
        let original_handler = old.get_item("handler")?.extract::<String>()?;
        let owned = runtime.downcast::<crate::registration::Facade>()?;
        let old_route = owned
            .borrow()
            .callbacks
            .bind(py)
            .get_item(("a", &original_handler))?
            .unwrap();
        // Abandonment and syntax rejection do not mutate the live registry or
        // lose any previous callable, even when candidate bytes differ.
        let modules = py.import("sys")?.getattr("modules")?;
        let private_names = || -> PyResult<Vec<String>> {
            Ok(modules
                .call_method0("keys")?
                .try_iter()?
                .filter_map(|key| {
                    let key: String = key.ok()?.extract().ok()?;
                    key.starts_with("_pagermaid_plugins_").then_some(key)
                })
                .collect())
        };
        let before_private = private_names()?;
        let plan = crate::prepare_reconcile(&runtime, "a")?.expect("passive prepare");
        assert!(entries()?.eq(&original)?);
        assert_eq!(private_names()?, before_private);
        fs::write(
            plugins.join("a.py"),
            source.replace("command='same'", "command='changed'"),
        )?;
        assert!(!crate::commit_reconcile(&runtime, plan.bind(py))?);
        assert!(entries()?.eq(&original)?);
        drop(plan);
        assert_eq!(private_names()?, before_private);
        fs::write(plugins.join("a.py"), "this is not valid (")?;
        assert!(crate::prepare_reconcile(&runtime, "a").is_err());
        assert!(entries()?.eq(&original)?);
        fs::write(plugins.join("a.py"), source)?;
        let plan = crate::prepare_reconcile(&runtime, "a")?.expect("same-source prepare");
        let preview = crate::reconcile_snapshot(&runtime, plan.bind(py))?;
        assert_eq!(preview["registrations"][0]["plugin"], "a");
        assert!(crate::commit_reconcile(&runtime, plan.bind(py))?);
        let fresh = row(&runtime, "a", "message", Some("same"))?;
        assert_ne!(
            fresh.get_item("handler")?.extract::<String>()?,
            original_handler
        );
        assert!(dispatch(&runtime, &clients, &old, py.None().bind(py))?.eq("skipped")?);
        assert!(row(&runtime, "z", "message", Some("same"))?.eq(&peer)?);
        // Retaining an old internal route never remaps its handler ID to the
        // replacement callback. Its original module identity is distinct.
        let active_route = owned
            .borrow()
            .callbacks
            .bind(py)
            .get_item(("a", fresh.get_item("handler")?))?
            .unwrap();
        assert!(!old_route.is(&active_route));
        assert!(clients
            .drive(old_route.call_method1("view", (py.None(),))?)?
            .is_none());
        assert!(clients
            .drive(old_route.call_method1("call", (py.None(), py.None()))?)?
            .is_none());
        fs::write(plugins.join("n.py"), source)?;
        let plan = crate::prepare_reconcile(&runtime, "n")?.expect("new modify install");
        assert!(crate::commit_reconcile(&runtime, plan.bind(py))?);
        assert!(row(&runtime, "n", "message", Some("same"))?
            .get_item("dialect")?
            .eq("modify")?);
        fs::remove_file(plugins.join("n.py"))?;
        assert!(crate::unload(&runtime, "n")?);
        fs::write(plugins.join("n.py"), source)?;
        let plan = crate::prepare_reconcile(&runtime, "n")?.expect("reinstall same name");
        assert!(crate::commit_reconcile(&runtime, plan.bind(py))?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    })
}

#[test]
#[ignore = "requires pinned real SDKs"]
fn reconcile_pristine_replacement_uses_fresh_real_callback() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        let old = "import asyncio\nfrom pagermaid.listener import listener\n@listener(command='probe')\nasync def probe(message): message.reconciled = 'old'\n";
        fs::write(plugins.join("probe.py"), old)?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let row_before = row(&runtime, "probe", "message", Some("probe"))?;
        fs::write(
            plugins.join("probe.py"),
            old.replace("command='probe'", "command='newprobe'")
                .replace("'old'", "'new'"),
        )?;
        let plan = crate::prepare_reconcile(&runtime, "probe")?.expect("pristine replacement");
        assert!(crate::commit_reconcile(&runtime, plan.bind(py))?);
        let row_after = row(&runtime, "probe", "message", Some("newprobe"))?;
        assert!(row_before
            .get_item("handler")?
            .ne(row_after.get_item("handler")?)?);
        assert!(dispatch(&runtime, &clients, &row_before, py.None().bind(py))?.eq("skipped")?);
        let msg = pyro_message(py, &clients, "-newprobe")?;
        msg.setattr("_pagermaid_match", ("-", "newprobe"))?;
        dispatch(&runtime, &clients, &row_after, &msg)?;
        assert!(msg.getattr("reconciled")?.eq("new")?);
        assert!(!crate::can_unload(&runtime, "probe")?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    })
}

#[test]
#[ignore = "requires pinned real SDKs"]
fn global_hot_reconciles_complete_passive_registry() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"a":"pyro","b":"modify","c":"pyro"}"#,
        )?;
        let path = serde_json::to_string(&root.path().join("calls").to_string_lossy()).unwrap();
        let source = |id: &str| {
            format!("from pagermaid.listener import listener\nfrom time import monotonic_ns\n@listener(command='{id}')\nasync def probe(message):\n with open({path},'a') as out: print('{id}',monotonic_ns(),file=out)\n")
        };
        for id in ["a", "b"] {
            fs::write(plugins.join(format!("{id}.py")), source(id))?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        clients.drive(runtime.call_method0("startup")?)?;
        let a = row(&runtime, "a", "message", Some("a"))?;
        let b = row(&runtime, "b", "message", Some("b"))?;
        let sched = runtime.getattr("shared")?.get_item("scheduler")?;
        let msg = pyro_message(py, &clients, "-a")?;
        msg.setattr("_pagermaid_match", ("-", "a"))?;
        dispatch(&runtime, &clients, &a, &msg)?;
        let before = runtime.call_method0("_wire_registrations")?;
        let plan = crate::prepare_reconcile_all(&runtime)?.expect("all passive");
        assert!(runtime.call_method0("_wire_registrations")?.eq(&before)?);
        fs::write(plugins.join("a.py"), source("changed"))?;
        assert!(!crate::commit_reconcile_all(&runtime, plan.bind(py))?);
        drop(plan);
        assert!(runtime.call_method0("_wire_registrations")?.eq(&before)?);
        fs::remove_file(plugins.join("a.py"))?;
        fs::write(plugins.join("c.py"), source("c"))?;
        let plan = crate::prepare_reconcile_all(&runtime)?.expect("add/remove candidate");
        assert!(crate::commit_reconcile_all(&runtime, plan.bind(py))?);
        assert!(row(&runtime, "a", "message", Some("a")).is_err());
        assert!(row(&runtime, "c", "message", Some("c")).is_ok());
        let b2 = row(&runtime, "b", "message", Some("b"))?;
        assert!(b.get_item("handler")?.ne(b2.get_item("handler")?)?);
        assert!(dispatch(&runtime, &clients, &a, py.None().bind(py))?.eq("skipped")?);
        assert!(runtime.getattr("shared")?.get_item("scheduler")?.is(&sched));
        fs::write(plugins.join("c.py"),"import asyncio\nfrom pagermaid.listener import listener\n@listener(command='c')\nasync def c(message): await asyncio.sleep(0)\n")?;
        assert!(crate::prepare_reconcile_all(&runtime)?.is_none());
        assert!(row(&runtime, "c", "message", Some("c")).is_ok());
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    })
}

#[test]
#[ignore = "requires pinned real SDKs"]
fn fully_pinned_flat_imports_preserve_helpers_and_preflight_failures() {
    run(|py| {
        for pinned in [true, false] {
            let root = tempfile::tempdir()?;
            let plugins = root.path().join("plugins");
            fs::create_dir(&plugins)?;
            fs::create_dir(root.path().join("data"))?;
            let overrides = if pinned {
                r#"{"a":"modify","helper":"modify","bad":"modify","encoding":"modify","consumer":"modify"}"#
            } else {
                r#"{"a":"modify","bad":"modify","encoding":"modify","consumer":"modify"}"#
            };
            fs::write(root.path().join("data/plugin_dialects.json"), overrides)?;
            fs::write(plugins.join("helper.py"), "value = 'fixture'\n")?;
            fs::write(plugins.join("a.py"), "from plugins.helper import value\nfrom pagermaid.listener import listener\nassert value == 'fixture'\n@listener(command='a')\nasync def a(message): pass\n")?;
            fs::write(plugins.join("bad.py"), "def invalid(\n")?;
            fs::write(plugins.join("encoding.py"), b"# coding: ascii\n# \xff\n")?;
            fs::write(plugins.join("consumer.py"), "from plugins.bad import invalid\nfrom pagermaid.listener import listener\n@listener(command='consumer')\nasync def f(message): pass\n")?;
            let clients = clients(py)?;
            let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
            let facade = runtime.downcast::<crate::registration::Facade>()?.borrow();
            assert_eq!(facade.scopes.bind(py).contains("helper")?, pinned);
            let issues = facade.state.issues(py)?;
            let mut names = issues
                .iter()
                .map(|row| row.get_item("plugin")?.extract::<String>())
                .collect::<PyResult<Vec<_>>>()?;
            names.sort();
            assert_eq!(names, ["bad", "consumer", "encoding"]);
            assert!(row(&runtime, "a", "message", Some("a"))?
                .get_item("dialect")?
                .eq("modify")?);
            assert!(row(&runtime, "consumer", "message", Some("consumer")).is_err());
            drop(facade);
            clients.drive(runtime.call_method0("shutdown")?)?;
            clients.event_loop.call_method0("close")?;
        }
        Ok(())
    });
}
