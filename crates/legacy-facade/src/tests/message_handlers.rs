use super::{clients, dispatch, install, issue_map, pyro_message, row, run};
use pyo3::prelude::*;
use std::{fs, path::Path};

fn plugin(root: &Path, name: &str, source: &str) -> PyResult<()> {
    let directory = root.join("plugins");
    fs::create_dir_all(&directory)?;
    fs::write(directory.join(format!("{name}.py")), source)?;
    Ok(())
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn public_handlers_follow_the_sdk_and_managed_dispatch_paths() {
    run(|py| {
        let root = tempfile::tempdir()?;
        plugin(
            root.path(),
            "handlers",
            include_str!("../../tests/fixtures/message_handlers.py"),
        )?;
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        clients.drive(clients.pyro.call_method0("handler_independent")?)?;
        let event = pyro_message(py, &clients, "once")?;
        clients.drive(
            clients
                .pyro
                .call_method1("handler_managed", (&runtime, event))?,
        )?;
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

const FIRST: &str = r#"
import asyncio
from unittest import TestCase
from pagermaid import bot
from pyrogram import Client, errors
from pyrogram.handlers import MessageHandler
from pyromod.utils.conversation import Conversation
from pyromod.utils.errors import AlreadyInConversationError, ListenerCanceled, TimeoutConversationError

async def check_lease_waits():
    child = Client("leased-sdk", api_id=1, api_hash="offline", in_memory=True, no_updates=True)
    try:
        assert type(child.conversation(51)) is Conversation
        assert errors.ListenerCanceled is ListenerCanceled
        for client in (bot, child):
            wait = asyncio.create_task(client.listen(51))
            await asyncio.sleep(0)
            with TestCase().assertRaises(AlreadyInConversationError):
                await client.listen(51)
            client.cancel_listener(51)
            with TestCase().assertRaises(ListenerCanceled):
                await wait
            with TestCase().assertRaises(TimeoutConversationError):
                await client.listen(51, timeout=0)
    finally:
        child.executor.shutdown()

bot.check_lease_waits = check_lease_waits
async def first(client, message):
    message.first = True
def late_clear():
    bot.dispatcher.remove_all_handlers()
bot.add_handler(MessageHandler(first), 12)
bot.saved_dispatcher = bot.dispatcher
bot.late_clear = late_clear
"#;

const FAILED_CLEAR: &str = r#"
from pagermaid import bot
from pyrogram.handlers import MessageHandler
from pyromod.listen.listen import Dispatcher
before = bot.dispatcher.groups
bot.failed_clear = bot.dispatcher.remove_all_handlers
assert Dispatcher.remove_all_handlers(bot.dispatcher) is None
assert not bot.dispatcher.groups
bot.add_handler(MessageHandler(lambda *_: None), 77)
assert set(bot.dispatcher.groups) == {77} and 77 not in before
raise RuntimeError("failed after clearing")
"#;

const REPLACE: &str = r#"
from pagermaid import bot
from pyrogram.handlers import MessageHandler
from pyromod.listen.listen import Dispatcher
before = bot.dispatcher.groups
assert 12 in before
Dispatcher.remove_all_handlers(self=bot.dispatcher)
assert not bot.dispatcher.groups
@bot.on_message(group=88)
async def replacement(client, message):
    message.replacement = True
assert set(bot.dispatcher.groups) == {88} and 12 in before
"#;

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn clear_is_transactional_and_scoped_to_the_dispatcher_generation() {
    run(|py| {
        let first = tempfile::tempdir()?;
        plugin(first.path(), "a_first", FIRST)?;
        plugin(first.path(), "b_broken", FAILED_CLEAR)?;
        plugin(first.path(), "c_another", "from pagermaid import bot\n@bot.on_edited_message(group=12)\nasync def edited(client, message): pass")?;
        let next = tempfile::tempdir()?;
        plugin(next.path(), "a_first", FIRST)?;
        plugin(next.path(), "b_modify", "from pagermaid import bot\nfrom telethon import events\n@bot.on(events.NewMessage)\nasync def same_account(event): pass")?;
        plugin(next.path(), "c_replace", REPLACE)?;
        let clients = clients(py)?;
        let native = clients.pyro.getattr("dispatcher")?;
        let handlers = py.import("pyrogram.handlers")?;
        let native_message = handlers.getattr("MessageHandler")?;
        let native_edited = handlers.getattr("EditedMessageHandler")?;
        let native_dispatcher = native.get_type().into_any();
        let mut originals = Vec::new();
        for (class, names) in [
            (
                &native_message,
                &[
                    "__init__",
                    "old__init__",
                    "check",
                    "oldcheck",
                    "resolve_listener",
                    "oldresolve_listener",
                    "_pagermaid_route_check",
                ][..],
            ),
            (
                &native_edited,
                &[
                    "__init__",
                    "old__init__",
                    "check",
                    "oldcheck",
                    "resolve_listener",
                    "oldresolve_listener",
                    "_pagermaid_route_check",
                ][..],
            ),
            (
                &native_dispatcher,
                &["remove_all_handlers", "oldremove_all_handlers"][..],
            ),
        ] {
            let attrs = class.getattr("__dict__")?;
            for name in names {
                originals.push((
                    class,
                    *name,
                    attrs.contains(*name)?,
                    attrs.call_method1("get", (*name,))?,
                ));
            }
        }
        let mock = py.import("unittest.mock")?.getattr("AsyncMock")?.call0()?;
        let original_handler = native_message.call1((&mock,))?;
        native.call_method1("add_handler", (&original_handler, 42))?;
        let native_groups = native.getattr("groups")?;
        let a = install(py, first.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&a)?;
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues["b_broken"].contains("failed after clearing"));
        let rejected = clients.pyro.call_method0("failed_clear").unwrap_err();
        assert!(rejected.is_instance_of::<pyo3::exceptions::PyImportError>(py));
        let initial = a.call_method0("_wire_registrations")?;
        assert_eq!(initial.len()?, 2);
        let a_view = clients.pyro.getattr("saved_dispatcher")?;
        let a_late = clients.pyro.getattr("late_clear")?;
        let a_clear = native.getattr("remove_all_handlers")?;
        assert_eq!(a_view.getattr("groups")?.get_item(12)?.len()?, 2);
        assert!(!a_view.getattr("groups")?.contains(77)?);
        let original_resolver = native_message.getattr("resolve_listener")?;
        let b = install(py, next.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&b)?;
        assert!(issues.is_empty(), "{issues:?}");
        assert!(native_message
            .getattr("resolve_listener")?
            .is(&original_resolver));
        let event = pyro_message(py, &clients, "valid")?;
        dispatch(&a, &clients, &row(&a, "a_first", "message", None)?, &event)?;
        dispatch(
            &b,
            &clients,
            &row(&b, "c_replace", "message", None)?,
            &event,
        )?;
        assert!(event.getattr("first")?.is_truthy()? && event.getattr("replacement")?.is_truthy()?);
        assert_eq!(b.call_method0("registrations")?.len()?, 2);
        let b_view = clients.pyro.getattr("saved_dispatcher")?;
        assert!(!a_view.is(&b_view));
        assert!(b_view.getattr("groups")?.contains(88)?);
        // A saved bound method and the physical SDK dispatcher have independent leases.
        a_clear.call0()?;
        assert_eq!(a.call_method0("registrations")?.len()?, 0);
        assert!(a.call_method0("_wire_registrations")?.eq(&initial)?);
        for old in initial.try_iter()? {
            let old = old?;
            assert_eq!(
                dispatch(&a, &clients, &old, &event)?.extract::<String>()?,
                "skipped"
            );
        }
        assert_eq!(b.call_method0("registrations")?.len()?, 2);
        clients.drive(a.call_method0("shutdown")?)?;
        a_late.call0()?;
        a_clear.call0()?;
        clients.drive(clients.pyro.call_method0("check_lease_waits")?)?;
        assert_eq!(b.call_method0("registrations")?.len()?, 2);
        assert!(native.getattr("groups")?.is(&native_groups));
        assert!(native_message
            .getattr("resolve_listener")?
            .is(&original_resolver));
        assert!(clients
            .drive(original_handler.call_method1("check", (&clients.pyro, &event))?)?
            .is_truthy()?);
        assert!(original_handler.getattr("callback")?.is(&mock));
        native_dispatcher.call_method1("remove_all_handlers", (&native,))?;
        let retained = b.call_method0("registrations")?;
        assert_eq!(retained.len()?, 1);
        assert!(retained.get_item(0)?.get_item("dialect")?.eq("modify")?);
        clients.drive(b.call_method0("shutdown")?)?;
        assert!(native.getattr("groups")?.is(&native_groups));
        assert!(!native
            .getattr("__dict__")?
            .contains("remove_all_handlers")?);
        assert!(!clients.pyro.hasattr("_pagermaid_message_api")?);
        assert!(!clients.pyro.hasattr("_pagermaid_legacy_types")?);
        for (class, name, present, value) in originals {
            let attrs = class.getattr("__dict__")?;
            assert_eq!(attrs.contains(name)?, present, "{name}");
            assert!(attrs.call_method1("get", (name,))?.is(&value), "{name}");
        }
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn detached_plugin_cannot_clear_a_former_account_while_another_worker_uses_the_sdk() {
    run(|py| {
        let original = clients(py)?;
        let other = clients(py)?;
        let root = tempfile::tempdir()?;
        plugin(root.path(), "first", FIRST)?;
        let next = tempfile::tempdir()?;
        plugin(next.path(), "second", FIRST)?;
        let native = original.pyro.getattr("dispatcher")?;
        native.call_method1("add_handler", ("sdk-owned", 91))?;
        let groups = native.getattr("groups")?;
        let a = install(py, root.path(), &original.bridge)?.into_bound(py);
        let late = original.pyro.getattr("late_clear")?;
        let b = install(py, next.path(), &other.bridge)?.into_bound(py);
        original.drive(a.call_method0("shutdown")?)?;
        assert!(native.hasattr("remove_all_handlers")?);
        late.call0()?;
        other.drive(other.pyro.call_method0("check_lease_waits")?)?;
        assert!(native.getattr("groups")?.is(&groups));
        assert_eq!(b.call_method0("registrations")?.len()?, 1);
        other.drive(b.call_method0("shutdown")?)?;
        original.event_loop.call_method0("close")?;
        other.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn failed_only_import_releases_the_sdk_before_shutdown() {
    run(|py| {
        let root = tempfile::tempdir()?;
        plugin(root.path(), "broken", FAILED_CLEAR)?;
        let clients = clients(py)?;
        let class = py.import("pyrogram.handlers")?.getattr("MessageHandler")?;
        let original = class.getattr("check")?;
        let dispatcher = clients.pyro.getattr("dispatcher")?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues["broken"].contains("failed after clearing"));
        assert!(class.getattr("check")?.is(&original));
        assert!(!dispatcher.hasattr("remove_all_handlers")?);
        assert!(!clients.pyro.hasattr("_pagermaid_dialogs")?);
        assert_eq!(runtime.call_method0("registrations")?.len()?, 0);
        // An explicitly listed plugin can acquire a fresh lease in this same worker.
        plugin(
            root.path(),
            "recovered",
            r#"
from pagermaid import bot
from pyrogram.dispatcher import Dispatcher as Native
from pyromod.listen.listen import Dispatcher, MessageHandler
assert Dispatcher.remove_all_handlers is Native.remove_all_handlers
bot.add_handler(MessageHandler(lambda *_: None))
"#,
        )?;
        runtime
            .getattr("shared")?
            .get_item("_legacy_active_plugins")?
            .call_method1("append", ("recovered",))?;
        let receipt = clients.event_loop.call_method0("create_future")?;
        receipt.call_method1("set_result", (py.None(),))?;
        let wire = py.import("unittest.mock")?.getattr("Mock")?.call0()?;
        wire.getattr("publish_registrations")?
            .setattr("return_value", &receipt)?;
        clients.bridge.setattr("wire", &wire)?;
        clients.drive(runtime.call_method1("refresh_plugins", ("load_all",))?)?;
        assert_eq!(runtime.call_method0("registrations")?.len()?, 1);
        assert_eq!(issue_map(&runtime)?.len(), 1);
        assert!(dispatcher.hasattr("remove_all_handlers")?);
        clients.drive(runtime.call_method0("shutdown")?)?;
        assert!(class.getattr("check")?.is(&original));
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}
