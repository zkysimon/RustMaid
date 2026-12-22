//! Exercise the actual classes published to four discovered local plugins.
//! Each dialect has two independent import scopes in the same worker.
use pyo3::{prelude::*, types::PyModule};
use std::{ffi::CString, fs};

const PROBE: &str = include_str!("fixtures/command_handler.py");
const PLUGIN: &str = r#"
import inspect
from pathlib import Path
from types import SimpleNamespace
from pagermaid import bot
import pagermaid.enums.command as commands
import pagermaid.listener as listeners
from pagermaid.enums.command import CommandHandler
from pagermaid.modules.help import help_raw_command
from pagermaid.modules.prune import self_prune, selfprune
from pagermaid.version import pgm_telethon
from pyrogram import ContinuePropagation

plugin = Path(__file__).stem
@listeners.listener(command=plugin, ignore_edited=True)
async def parent(message):
    message.called = plugin

@parent.sub_command(command="child", ignore_edited=True)
async def child(message):
    message.called = plugin + "_child"

assert type(parent) is type(child) is CommandHandler
assert inspect.iscoroutinefunction(parent.get_handler())
assert getattr(parent.get_handler(), "_ignore_sub_commands", False) is pgm_telethon
try:
    child.sub_command(command="grandchild")
except ValueError as exc:
    assert "without a command" in str(exc)
else:
    raise AssertionError("a registered child was exposed as a new parent")

async def run_probe():
    result = await observe(CommandHandler, commands, listeners, pgm_telethon, bot)
    # Each local built-in must consult this plugin's current injector even
    # when another plugin with the same dialect has already installed the type.
    assert isinstance(help_raw_command, CommandHandler)
    assert isinstance(self_prune, CommandHandler)
    assert (help_raw_command.get_handler() is None) is pgm_telethon
    event = SimpleNamespace()
    class Injected(Exception):
        pass
    original = commands.inject
    try:
        peer = next(callback for name, (_, callback) in bot.command_probes.items() if name != plugin)
        for entry in (parent, help_raw_command, self_prune, CommandHandler(len, None), CommandHandler(peer, None)):
            def fail(message, function):
                assert message is event and function is entry.func()
                raise Injected(plugin)
            commands.inject = fail
            try:
                if pgm_telethon:
                    await entry.handler(context=event)
                else:
                    await entry.handler(client=bot, message=event)
            except Injected as error:
                assert error.args == (plugin,)
            else:
                raise AssertionError(("missing scoped injection", entry))
    finally:
        commands.inject = original
    from unittest.mock import AsyncMock
    bad = SimpleNamespace(parameter=["invalid"], edit=AsyncMock())
    await selfprune(context=bad)
    assert bad.edit.await_count == 1
    raw = parent.get_handler()
    for invalid in (lambda: raw(), lambda: raw(event, event, event)):
        try:
            unexpected = invalid()
        except TypeError:
            pass
        else:
            unexpected.close()
            raise AssertionError("the raw callback deferred SDK argument binding")
    text = "," + plugin
    event = SimpleNamespace(id=77, chat_id=501, chat=SimpleNamespace(id=501),
                            out=True, outgoing=True, raw_text=text, text=text)
    invoked = []
    async def override(*args):
        invoked.append(args)
    parent.handler = override
    try:
        if pgm_telethon:
            assert await raw(event) is None
            event.raw_text += " extra"
            assert await raw(event) is None and invoked == [(event,)]
        else:
            supplied = object()
            try:
                await raw(supplied, event)
            except ContinuePropagation:
                pass
            assert invoked == [(supplied, event)]
    finally:
        del parent.handler
    return result

if not hasattr(bot, "command_probes"):
    bot.command_probes = {}
bot.command_probes[plugin] = (CommandHandler, run_probe)
"#;

const CLIENTS: &str = r#"
import asyncio
import json
from types import SimpleNamespace
from pyrogram import Client
from telethon import TelegramClient
from telethon.sessions import MemorySession
loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
bridge = SimpleNamespace(
    pyro=Client("command-types", api_id=1, api_hash="offline", in_memory=True, no_updates=True, fetch_topics=False),
    modify=TelegramClient(MemorySession(), 1, "offline"),
)
def exercise(runtime):
    assert not runtime.issues(), runtime.issues()
    for dialect in ("pyro", "modify"):
        client = getattr(bridge, dialect)
        seen = None
        for name, (ty, probe) in sorted(client.command_probes.items()):
            if seen is not None:
                assert seen is ty
            seen = ty
            children = [row for row in runtime.registrations()
                        if row.get("parent") == name and row["command"] == "child"]
            assert len(children) == 1 and children[0]["plugin"] == name and children[0]["dialect"] == dialect
            # Rust's test runner captures this JSON for same-input reference runs.
            print("COMMAND_HANDLER", name, json.dumps(loop.run_until_complete(probe()), sort_keys=True), flush=True)
    loop.run_until_complete(runtime.shutdown())
    loop.close()
"#;

#[test]
#[ignore = "requires the two pinned SDKs and legacy service dependencies"]
fn command_handler_methods_and_plugin_scopes() {
    Python::with_gil(|py| check(py).inspect_err(|error| error.print(py))).unwrap();
}

fn check(py: Python<'_>) -> PyResult<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
    fs::create_dir(root.path().join("data"))?;
    let mut dialects = serde_json::Map::new();
    for dialect in ["modify", "pyro"] {
        for suffix in ["first", "second"] {
            let name = format!("{dialect}_{suffix}");
            fs::write(
                plugins.join(format!("{name}.py")),
                format!("{PROBE}\n{PLUGIN}"),
            )?;
            dialects.insert(name, dialect.into());
        }
    }
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        serde_json::to_vec(&dialects).unwrap(),
    )?;
    let module = PyModule::from_code(
        py,
        &CString::new(CLIENTS).unwrap(),
        pyo3::ffi::c_str!("command_clients.py"),
        pyo3::ffi::c_str!("command_clients"),
    )?;
    let facade = pagermaid_legacy_facade::install(py, root.path(), &module.getattr("bridge")?)?;
    module.call_method1("exercise", (facade,))?;
    Ok(())
}
