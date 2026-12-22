use super::*;

const PROBE: &str = r#"
import asyncio
import inspect
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock, patch

from pagermaid import bot
from pagermaid.enums import Message
from pagermaid.enums.command import CommandHandler
from pagermaid import listener
from pagermaid.modules import avoid, lang, reload, sudo
from pagermaid.static import read_context
from pagermaid.utils import lang as public_lang
from pagermaid.version import pgm_telethon

assert lang is public_lang
assert inspect.signature(sudo.check_parameter_length).parameters["length"].annotation is int
assert inspect.signature(sudo.check_parameter_length).parameters["check_permission"].annotation is bool
assert isinstance(avoid.set_read_acknowledgement, CommandHandler)
assert isinstance(avoid.message_removal, CommandHandler)
assert inspect.iscoroutinefunction(reload.clear_read_context_cron)
assert reload.read_context is read_context
bot.maintenance_cron = reload.clear_read_context_cron

@listener.listener(command=Path(__file__).stem, ignore_edited=True)
async def probe(message):
    check = TestCase()
    chat = 41
    sdk = SimpleNamespace(read_chat_history=AsyncMock(), send_read_acknowledge=AsyncMock())
    event = SimpleNamespace(parameter=[], chat_id=chat, chat=SimpleNamespace(id=chat), client=sdk,
                            reply_to_message=None, reply_to_msg_id=None, safe_delete=AsyncMock())
    failure, success = object(), object()
    edit = AsyncMock(return_value=failure)
    accepted = AsyncMock(return_value=success)
    with patch.object(sudo, "edit_delete", edit), patch.object(sudo, "lang", lambda key: key), patch.object(sudo, "get_sudo_list", return_value=[chat]):
        guard = sudo.check_parameter_length(check_permission=True, length=1)(func=accepted)
        assert inspect.signature(guard).parameters["message"].annotation is Message
        assert await guard(message=event) is failure
        edit.assert_awaited_once_with(event, "arg_error")
        accepted.assert_not_called()
        event.parameter = ["user"]
        assert await guard(event) is success
        accepted.assert_awaited_once_with(event)
        with patch.object(sudo, "get_sudo_list", return_value=[]):
            assert await guard(event) is failure
            edit.assert_awaited_with(event, "__sudo_no__")
            assert await sudo.check_parameter_length(1, False)(accepted)(event) is success

    async def read():
        if pgm_telethon:
            return await avoid.set_read_acknowledgement(context=event)
        return await avoid.set_read_acknowledgement(client=sdk, message=event)
    ack = sdk.send_read_acknowledge if pgm_telethon else sdk.read_chat_history
    assert await read() is None
    assert await avoid.message_removal(event) is None
    ack.assert_not_called()
    event.safe_delete.assert_not_called()
    with patch.object(avoid, "sqlite", {"ghosted.chat_id.41": True, "denied.chat_id.41": 1}):
        assert await read() is None
        assert await avoid.message_removal(event) is None
        ack.assert_awaited_once_with(chat)
        event.safe_delete.assert_awaited_once_with()
        ack.side_effect = ValueError("unavailable")
        if pgm_telethon:
            assert await read() is None
        else:
            with check.assertRaises(ValueError):
                await read()
        ack.side_effect = RuntimeError("fixture failure")
        with check.assertRaises(RuntimeError):
            await read()

    key = (message.chat_id if pgm_telethon else message.chat.id, message.id)
    assert key in read_context
    read_context["orphan"] = "fixture"
    async with listener._lock:
        cleanup = asyncio.create_task(reload.clear_read_context_cron())
        await asyncio.sleep(0)
        assert not cleanup.done() and "orphan" in read_context
    assert await cleanup is None
    assert key in read_context and "orphan" not in read_context
    bot.maintenance_checked = True
"#;

#[test]
#[ignore = "requires the pinned legacy SDKs"]
fn permissions_chat_rules_and_cron_use_the_active_plugin_context() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::create_dir(root.path().join("data"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"rules_pyro":"pyro","rules_modify":"modify"}"#,
        )?;
        for name in ["rules_pyro", "rules_modify"] {
            fs::write(plugins.join(format!("{name}.py")), PROBE)?;
        }
        let clients = clients(py)?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        let cleanup = clients.pyro.getattr("maintenance_cron")?;
        assert!(cleanup.is(&clients.modify.getattr("maintenance_cron")?));
        let shared = runtime.getattr("shared")?;
        let job = shared
            .get_item("scheduler")?
            .call_method1("get_job", ("reload.clear_read_context",))?;
        assert!(job.getattr("func")?.is(&cleanup));
        for (name, event, bot) in [
            (
                "rules_pyro",
                pyro_message(py, &clients, ",rules_pyro")?,
                &clients.pyro,
            ),
            (
                "rules_modify",
                modify_event(py, &clients, ",rules_modify")?,
                &clients.modify,
            ),
        ] {
            dispatch(
                &runtime,
                &clients,
                &row(&runtime, name, "message", Some(name))?,
                &event,
            )?;
            assert!(bot.getattr("maintenance_checked")?.is_truthy()?);
            assert_eq!(shared.get_item("read_context")?.len()?, 0);
        }
        clients.drive(runtime.call_method0("shutdown")?)?;
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}
