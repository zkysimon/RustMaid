"""Exercise published Modify import paths and native callbacks in one offline application."""

import asyncio
import inspect
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from importlib import import_module, reload
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[2]


class ModifyFacadeTests(unittest.TestCase):
    def test_shared_runtime_and_native_plugins(self):
        with tempfile.TemporaryDirectory(prefix="pagermaid-modify-facade-") as tmp:
            root = Path(tmp)
            (root / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", root / "data/config.yml")
            shutil.copytree(ROOT / "languages", root / "languages")
            result = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    "-X",
                    "utf8",
                    str(Path(__file__).resolve()),
                    "--worker",
                ],
                cwd=root,
                capture_output=True,
                encoding="utf-8",
                timeout=90,
                env={**os.environ, "PYTHONIOENCODING": "utf-8"},
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


def check_exports():
    import pagermaid
    from pagermaid import services
    from pagermaid_compat import modify
    from pagermaid_compat.modify import enums, utils
    from pagermaid_compat.transport import get_client
    from telethon import TelegramClient
    from telethon.tl.patched import Message

    assert modify.bot is modify.services.bot is get_client(services.bot)
    assert isinstance(modify.bot, TelegramClient)
    assert modify.bot.PARENT_DIR == getattr(
        services.bot, "PARENT_DIR", Path(pagermaid.working_dir)
    )
    with patch.object(services.bot, "me", SimpleNamespace(id=4242), create=True):
        assert modify.user_id == pagermaid.user_id == 4242
    assert issubclass(enums.Message, Message) and issubclass(
        enums.Client, TelegramClient
    )
    assert all(
        modify.services.get(key) is modify.bot
        for key in ("Client", "TelegramClient", "Bot")
    )
    assert utils.Message is enums.Message is modify.single_utils.Message
    assert modify.version.pgm_telethon and not modify.version.pgm_pyrogram
    assert not pagermaid.version.pgm_telethon and pagermaid.version.pgm_pyrogram

    for name in (
        "config",
        "static",
        "group_manager",
        "common.cache",
        "common.alias",
        "common.plugin",
        "common.reload",
        "dependence._sqlite",
        "dependence._request",
        "utils._session_manager",
        "web",
        "web.api.status",
    ):
        assert import_module(f"pagermaid_compat.modify.{name}") is import_module(
            f"pagermaid.{name}"
        ), name
    assert (
        modify.common.ignore.ignore_groups_manager
        is import_module("pagermaid.common.ignore").ignore_groups_manager
    )
    assert modify.hook.Hook is import_module("pagermaid.hook").Hook
    assert modify.modules.plugin_list is pagermaid.modules.plugin_list
    assert modify.modules.module_list is pagermaid.modules.module_list
    assert (
        utils.Sub is pagermaid.utils.Sub
        and utils.SessionFileManager is pagermaid.utils.SessionFileManager
    )
    assert modify.services.sqlite is services.sqlite is modify.single_utils.sqlite
    assert modify.dependence.client is services.client is utils.client
    assert modify.scheduler is services.scheduler is modify.services.scheduler
    assert (
        modify.persistent_vars is pagermaid.persistent_vars
        and modify.redis_status is pagermaid.redis_status
    )
    assert (
        modify.working_dir == pagermaid.working_dir
        and modify.silent == pagermaid.silent
    )
    assert (
        utils.attach_log is utils.bot_utils.attach_log
        and utils.from_self is utils.listener.from_self
    )
    assert utils.clear_emojis is pagermaid.utils.clear_emojis
    assert {"bot", "log", "config", "version", "user_id"} <= set(modify.__all__)
    assert {"Message", "obtain_message", "attach_log", "edit_delete"} <= set(
        utils.__all__
    )

    config = modify.config
    assert config.__spec__.name == "pagermaid.config"
    assert reload(config) is config and modify.listener.config is config.config


async def check_helpers():
    from pagermaid import services
    from pagermaid_compat.modify import modules, utils
    from pagermaid_compat.modify.modules.help import from_msg_get_sudo_uid
    from pagermaid_compat.modify.modules.prune import self_prune, selfprune
    from pagermaid_compat.modify_pyromod.listen import listen
    from telethon.tl import patched

    assert patched.Message.delay_delete is listen.Message.delay_delete
    assert from_msg_get_sudo_uid is utils.listener.from_msg_get_sudo_uid
    assert tuple(inspect.signature(selfprune).parameters) == ("context",)
    assert tuple(inspect.signature(self_prune.func()).parameters) == ("message",)

    async def history(chat, **options):
        assert chat == -77
        assert options == {"from_user": "me", "min_id": 0, "max_id": 10}
        for index in (8, 7, 5):
            yield SimpleNamespace(id=index)

    peer = SimpleNamespace(iter_messages=history, delete_messages=AsyncMock())
    message = SimpleNamespace(
        id=9,
        chat_id=-77,
        parameter=["2"],
        arguments="",
        sender_id=11,
        client=peer,
        delete=AsyncMock(),
        get_reply_message=AsyncMock(return_value=SimpleNamespace(text="quoted")),
    )
    with patch.object(modules.prune, "finish_prune", new_callable=AsyncMock) as finish:
        await selfprune(context=message)
        peer.delete_messages.assert_awaited_once_with(-77, [8, 7])
        message.delete.assert_awaited_once()
        assert finish.await_args.args[1:] == (2, 2, "sp_hint")
    assert await utils.obtain_message(message) == "quoted"
    with patch.object(services.scheduler, "add_job") as add:
        await patched.Message.delay_delete(message, 9)
        assert add.call_args.kwargs["args"] == [message]
        assert add.call_args.kwargs["id"] == "-77|9|delete_message"
        assert add.call_args.kwargs["replace_existing"]


async def check_builtin_calls():
    from pagermaid import services
    from pagermaid_compat import modify
    from pagermaid_compat.modify.modules.status import connection
    from pyrogram.types import Message as PyroMessage
    from telethon import events, types
    from telethon.tl.patched import Message

    assert tuple(inspect.signature(connection.func()).parameters) == ("context",)
    assert connection is modify.modules.status.connection
    assert (
        modify.modules.backup.make_tar_gz
        is import_module("pagermaid.modules.backup").make_tar_gz
    )
    message = Message(
        id=10,
        message="-connection",
        peer_id=types.PeerUser(22),
        from_id=types.PeerUser(11),
        date=datetime.now(timezone.utc),
        out=True,
    )
    event = events.NewMessage.Event(message)
    event._entities = {
        i: types.User(id=i, first_name=str(i), access_hash=i, is_self=i == 11)
        for i in (11, 22)
    }
    event._set_client(modify.bot)
    event.arguments, event.parameter = "", []

    # An imported built-in accepts the old calling convention and invokes its
    # canonical implementation once, over the existing account.
    dc = SimpleNamespace(country="test", this_dc=1, nearest_dc=2)
    with (
        patch.object(
            services.bot, "invoke", new_callable=AsyncMock, return_value=dc
        ) as invoke,
        patch.object(PyroMessage, "edit", new_callable=AsyncMock) as edit,
        patch.object(
            services.bot.storage, "user_id", new_callable=AsyncMock, return_value=11
        ),
        patch.object(
            services.bot.storage, "is_bot", new_callable=AsyncMock, return_value=False
        ),
    ):
        await connection(context=event)
        invoke.assert_awaited_once()
        edit.assert_awaited_once()
        assert "test" in edit.await_args.args[0]


async def check_plugin():
    from pagermaid import services
    from pagermaid._dispatch import Registration
    from pagermaid.config import Config
    from pagermaid.static import help_messages, read_context
    from pagermaid_compat import modify
    from pagermaid_compat.imports import Dialect, ScopedImports
    from pagermaid_compat.modify.enums.command import CommandHandler
    from telethon import events, types
    from telethon.events import StopPropagation
    from telethon.tl.patched import Message

    Config.alias_dict["facadetrial"] = "renamed"
    Config.ERROR_REPORT = False
    plugin = ModuleType("plugins.facade_fixture")
    ScopedImports(plugin, Dialect("modify"), lambda *args, **kwargs: NotImplemented)
    exec(
        """from importlib import import_module
from pagermaid import bot
from pagermaid.enums import Client, Message
from pagermaid.listener import listener
from pagermaid.hook import Hook
from pagermaid.modules.prune import selfprune
from pyromod.utils.handler_priority import HandlerList

services = import_module('.services', 'pagermaid')
prune = import_module('pagermaid.modules.prune')
trace = []

@Hook.on_startup()
async def boot(connection: Client):
    trace.append(connection)

@listener(command='facadetrial', description='example', priority=19, groups_only=True,
          chats=[-77], func=lambda event: event.sender_id != 666)
async def command(context: Message, connection: Client, bot):
    assert bot is connection is services.bot
    trace.append(('command', connection, context, context.parameter, context.arguments))

@command.sub_command(command='show', priority=18, ignore_edited=True)
async def sub(context):
    trace.append(('sub', context.parameter, context.arguments))

@listener(pattern=r'^(any) (.*)$', ignore_edited=True)
async def arbitrary(context):
    trace.append(('regex', context.arguments))
""",
        plugin.__dict__,
    )
    assert plugin.bot is modify.services.bot is plugin.services.bot
    assert plugin.selfprune is plugin.prune.selfprune
    assert isinstance(plugin.command, CommandHandler)
    assert help_messages["renamed"]["permission"] == "plugins.facadetrial"
    assert plugin.command.get_handler()._pagermaid_route == ("renamed", ",，-")
    assert plugin.sub.get_handler()._pagermaid_route == ("renamed show", ",，-")
    assert not hasattr(plugin.arbitrary.get_handler(), "_pagermaid_route")
    registrations = plugin.bot.list_event_handlers()
    sudo = [
        cb._pagermaid_route
        for cb, _ in registrations
        if getattr(cb, "_pagermaid_route", ("", ""))[1] == "/"
    ]
    assert sorted(sudo) == [("renamed", "/"), ("renamed", "/"), ("renamed show", "/")]
    from pagermaid_compat.kernel import Router

    routes = Router([(i, 50, "modify", "new", *hint) for i, hint in enumerate(sudo)])
    assert set(routes.match("new", "/modify:renamed show")) == set(range(len(sudo)))
    assert not routes.match("new", "/unrelated")
    assert {
        type(b) for cb, b in registrations if cb is plugin.command.get_handler()
    } == {
        events.NewMessage,
        events.MessageEdited,
    }
    await modify.hook.HookRunner.startup()
    assert plugin.trace == [plugin.bot]
    plugin.trace.clear()

    async def deliver(
        text, *, outgoing=True, chat=-77, sender=11, via=None, edited=False
    ):
        message = Message(
            id=9,
            message=text,
            peer_id=types.PeerChat(-chat),
            from_id=types.PeerUser(sender),
            date=datetime.now(timezone.utc),
            out=outgoing,
            via_bot_id=via,
        )
        kind = events.MessageEdited if edited else events.NewMessage
        event = kind.Event(message)
        event._entities = {}
        event._set_client(plugin.bot)
        for callback, builder in registrations:
            if type(builder) is not kind:
                continue
            await builder.resolve(plugin.bot)
            passed = builder.filter(event)
            if inspect.isawaitable(passed):
                passed = await passed
            if passed:
                try:
                    await callback(event)
                except StopPropagation:
                    break
        assert not read_context
        return event

    owner = await deliver("-RENAMED", edited=True)
    assert plugin.trace.pop() == ("command", plugin.bot, owner, [], "")
    await deliver("-renamed show A  B")
    assert plugin.trace.pop() == ("sub", ["show", "A", "", "B"], "show A  B")
    await deliver("any text")
    assert plugin.trace.pop() == ("regex", "text")

    for prefix in (",", "，"):
        owner = await deliver(prefix + "renamed")
        assert plugin.trace.pop() == ("command", plugin.bot, owner, [], "")
    await deliver(",any text")
    await deliver("-facadetrial")
    await deliver("-renamed", chat=-88)
    await deliver("-renamed", sender=666)
    await deliver("-renamed", outgoing=False)
    await deliver("-renamed", via=123)
    with patch.object(
        modify.common.ignore.ignore_groups_manager, "check_id", return_value=True
    ):
        await deliver("-renamed")
    assert plugin.trace == []

    services.sqlite["sudo_enable"] = True
    services.sqlite["sudo_list"] = [11]
    with patch.object(
        modify.utils.listener, "enforce_permission", return_value=False
    ) as allowed:
        await deliver("/renamed", outgoing=False)
        allowed.assert_called_once_with(11, "plugins.facadetrial")
        assert plugin.trace == []
        allowed.return_value = True
        await deliver("/renamed", outgoing=False, sender=99)
        await deliver("/renamed", outgoing=False, via=123)
        await deliver("/renamed")
        assert plugin.trace == []
        guest = await deliver("/renamed", outgoing=False)
        assert plugin.trace.pop() == ("command", plugin.bot, guest, [], "")
        collision = {"command": "facadetrial", "description": "Pyro plugin"}
        Registration.from_options(collision, "[,，]").publish_help(collision, ",")
        await deliver("/renamed", outgoing=False)
        await deliver(",renamed")
        await deliver("，renamed")
        assert plugin.trace == []
        owner = await deliver("-renamed")
        assert plugin.trace.pop() == ("command", plugin.bot, owner, [], "")
        guest = await deliver("/modify:renamed", outgoing=False)
        assert plugin.trace.pop() == ("command", plugin.bot, guest, [], "")


async def worker():
    sys.path.insert(0, str(ROOT))

    def offline(event, args):
        if event in {
            "socket.connect",
            "socket.bind",
            "socket.getaddrinfo",
            "socket.sendto",
        }:
            raise AssertionError(f"Unexpected network operation {event}")

    import pyrogram
    from telethon.client.telegrambaseclient import TelegramBaseClient

    sys.addaudithook(offline)
    with (
        patch.object(
            TelegramBaseClient,
            "connect",
            side_effect=AssertionError("Second connection"),
        ) as extra,
        patch.object(
            pyrogram.Client,
            "connect",
            side_effect=AssertionError("Unexpected connection"),
        ),
    ):
        from pagermaid_compat import modify

        assert modify.user_id == 0
        import_module("pagermaid_compat.modify.listener")

        initial_events = list(modify.bot.list_event_handlers())
        check_exports()
        await check_helpers()
        await check_builtin_calls()
        assert modify.bot.list_event_handlers() == initial_events
        try:
            await check_plugin()
        finally:
            from pagermaid import services

            await services.client.aclose()
            services.sqlite.close()
            services.bot.executor.shutdown()
        extra.assert_not_called()


if __name__ == "__main__":
    if sys.argv[1:] == ["--worker"]:
        asyncio.run(worker())
    else:
        unittest.main()
