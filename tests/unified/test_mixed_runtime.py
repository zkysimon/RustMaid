"""Run with python tests/unified/test_mixed_runtime.py -v.

Set PAGERMAID_TEST_CATALOG_DIR to the directory containing the pinned catalog
ZIPs to run the two checksum-verified published plugins in this instance too.
"""

import asyncio
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


class MixedRuntime(unittest.TestCase):
    def test_one_running_product(self):
        with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
            from compare import child_environment

        with tempfile.TemporaryDirectory(prefix="pagermaid-mixed-") as name:
            directory = Path(name).resolve()
            (directory / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", directory / "data/config.yml")
            shutil.copytree(
                ROOT / "languages/built-in", directory / "languages/built-in"
            )
            (directory / "plugins").mkdir()
            (
                directory / "plugins/__init__.py"
            ).touch()  # Shield any installed plugins package.
            for leaf in ("remember.py", "recall.py"):
                shutil.copyfile(HERE / "fixtures" / leaf, directory / "plugins" / leaf)
            pinned = {}
            archives = os.environ.get("PAGERMAID_TEST_CATALOG_DIR")
            if archives:
                with patch.object(sys, "path", [str(HERE), *sys.path]):
                    from catalog_check import reviewed_sample

                for dialect, expected in [
                    ("pyro", "get_status.py"),
                    ("modify", "hyperlink.py"),
                ]:
                    filename, source = reviewed_sample(Path(archives), dialect)
                    self.assertEqual(filename, expected)
                    installed = directory / "plugins" / filename
                    installed.write_bytes(source)
                    pinned[installed] = source
            result = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    "-X",
                    "utf8",
                    str(Path(__file__).resolve()),
                    "--instance",
                ],
                cwd=directory,
                env=child_environment(directory),
                capture_output=True,
                encoding="utf-8",
                errors="replace",
                check=False,
                timeout=180,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            for installed, original in pinned.items():
                self.assertEqual(installed.read_bytes(), original)
            print(result.stdout.strip(), flush=True)

    async def instance(self):
        sys.path.insert(0, str(HERE))
        from offline import product

        async with product(ROOT) as (stream, view, services):
            from pyrogram import Client, types
            from telethon import TelegramClient, events
            from telethon.tl.patched import Message as TeleMessage
            from telethon.tl.types import User as TeleUser
            from yaml import safe_dump, safe_load

            from pagermaid import modules
            from pagermaid.common.plugin import plugin_manager
            from pagermaid.config import CONFIG_PATH, Config
            from pagermaid.utils import lang
            from pagermaid_compat.transport import get_client

            missing = [
                name
                for name in modules.module_list
                if f"pagermaid.modules.{name}" not in sys.modules
            ]
            self.assertEqual(missing, [], "Built-ins failed during normal startup")
            published = (
                {"get_status", "hyperlink"}
                if Path("plugins/get_status.py").is_file()
                else set()
            )
            active = {"remember", "recall"} | published
            self.assertEqual(set(modules.plugin_list), active)
            pyro = sys.modules["plugins.remember"]
            modify = sys.modules["plugins.recall"]
            self.assertIs(pyro.Client, Client)
            self.assertIs(pyro.NativeMessage, types.Message)
            self.assertIs(modify.NativeMessage, TeleMessage)
            self.assertIs(modify.events, events)
            self.assertTrue(issubclass(modify.Client, TelegramClient))
            self.assertTrue(issubclass(pyro.Message, types.Message))
            self.assertTrue(issubclass(modify.Message, TeleMessage))
            self.assertIs(get_client(stream.primary), view)
            self.assertIsNot(view, stream.primary)
            account = await view.get_me()
            self.assertIsInstance(account, TeleUser)
            self.assertIsInstance(stream.primary.me, types.User)
            self.assertEqual(account.id, stream.primary.me.id)

            for module, name, client in [
                (pyro, "remember", stream.primary),
                (modify, "recall", view),
            ]:
                self.assertEqual(
                    Path(module.__file__).resolve(),
                    Path(f"plugins/{name}.py").resolve(),
                )
                self.assertIs(sys.modules[name], module)
                self.assertTrue(plugin_manager.get_local_plugin(name).load_status)
                self.assertIs(module.bot, client)
                ((loaded_client, config, store, scheduler),) = module.loaded_services
                self.assertIs(loaded_client, client)
                self.assertIs(config, Config)
                self.assertIs(store, services.sqlite)
                self.assertIs(scheduler, services.scheduler)
                self.assertCountEqual(module.lifecycle, ["loaded", "started"])
            self.assertIsNotNone(
                services.scheduler.get_job("reload.clear_read_context")
            )
            self.assertTrue(Path("data/data.sqlite").is_file())

            self.check_handlers(stream, view, pyro, modify)
            if published:
                await self.check_published(stream)
            await self.check_commands(stream, view, services, pyro, modify)
            await self.check_native_filters(stream, view, pyro, modify)
            await self.check_prefixes(stream)
            await self.check_sudo(stream, services, pyro, modify)

            # Change a plugin on disk and reload while the same worker is running.
            plugin_file = Path(modify.__file__)
            source = plugin_file.read_text(encoding="utf-8")
            self.assertIn('label = "Recall"', source)
            plugin_file.write_text(
                source.replace('label = "Recall"', 'label = "Reload"'), encoding="utf-8"
            )
            settings = safe_load(CONFIG_PATH.read_text(encoding="utf-8"))
            settings["time_form"] = "%H:%M mixed"
            CONFIG_PATH.write_text(safe_dump(settings), encoding="utf-8")
            previous = modify.notice
            await self.output(stream, ",reload", lang("reload_ok"))
            pyro, modify = (
                sys.modules["plugins.remember"],
                sys.modules["plugins.recall"],
            )
            self.assertIsNot(modify.notice, previous)
            for module in (pyro, modify):
                self.assertEqual(module.lifecycle, ["loaded"])
                self.assertIs(module.Config, Config)
                self.assertEqual(module.Config.TIME_FORM, "%H:%M mixed")
            await self.output(stream, ",remember green", "Remembered green")
            await self.output(stream, "-recall again", "Reload again green")
            await self.check_native_filters(stream, view, pyro, modify)
            await self.clock(stream, "-time 0")

            disabled = f"{lang('apt_plugin')} recall {lang('apt_disable')}"
            await self.output(stream, "-apt disable recall", disabled)
            self.assertEqual(set(modules.plugin_list), active - {"recall"})
            self.assertFalse(plugin_manager.get_local_plugin("recall").load_status)
            self.assertTrue(plugin_file.with_suffix(".py.disabled").is_file())
            self.assertIs(services.sqlite, pyro.sqlite)
            self.assertEqual(services.sqlite["mixed.word"], "green")
            await self.output(stream, "-recall disabled")
            await self.output(stream, "-stamp unique", "Pyro stamp unique")
            await self.output(stream, "/stamp unique", "Pyro stamp unique", sender=202)
            old_notices = len(modify.notices)
            await self.output(stream, "notice remaining", sender=202)
            self.assertEqual(len(modify.notices), old_notices)
            pyro = sys.modules["plugins.remember"]
            self.assertEqual([row[2] for row in pyro.notices], ["remaining"])
            await self.output(stream, ",remember final", "Remembered final")
            await self.clock(stream, ",time 0")
            self.assertEqual(len(pyro.commands), 1)

    async def output(self, stream, command, *expected, **options):
        requests = await stream.send(command, **options)
        self.assertEqual(
            [request.message for request in requests], list(expected), command
        )
        return requests

    async def clock(self, stream, command, **options):
        requests = await stream.send(command, **options)
        self.assertEqual(len(requests), 1, command)
        self.assertTrue(requests[0].message.startswith("UTC time"), requests[0].message)

    def check_handlers(self, stream, view, pyro, modify):
        from pyrogram.handlers import MessageHandler
        from telethon.events import NewMessage

        native = [
            handler
            for group in stream.primary.dispatcher.groups.values()
            for handler in group
            if getattr(handler, "user_callback", handler.callback) is pyro.notice
        ]
        self.assertEqual([type(handler) for handler in native], [MessageHandler])
        self.assertEqual(
            [
                type(builder)
                for callback, builder in view.list_event_handlers()
                if callback is modify.notice
            ],
            [NewMessage],
        )

    async def check_published(self, stream):
        from pyrogram import raw

        status = sys.modules["plugins.get_status"]
        hyperlink = sys.modules["plugins.hyperlink"]
        self.assertIs(status.GetUsers, raw.functions.users.GetUsers)
        self.assertTrue(hyperlink.version.pgm_telethon)
        reads = stream.telegram.status_reads
        (edit,) = await self.output(stream, ",get_status", "你的自定义 emoji 状态是 🔥")
        self.assertEqual(stream.telegram.status_reads, reads + 1)
        self.assertEqual([entity.document_id for entity in edit.entities], [17])
        url = "https://example.invalid/word"
        edits = await stream.send(f"-hl {url}")
        self.assertEqual(len(edits), 2)
        self.assertEqual(edits[0].message, "正在生成 . . .")
        self.assertTrue(
            all(
                isinstance(query, raw.functions.messages.EditMessage) for query in edits
            )
        )
        self.assertEqual([query.id for query in edits], [stream.next_id] * 2)
        self.assertEqual([entity.url for entity in edits[1].entities], [url])

    async def check_commands(self, stream, view, services, pyro, modify):
        from pyrogram import raw, types
        from telethon import events

        for command, expected, module, client in [
            (",remember blue", "Remembered blue", pyro, stream.primary),
            ("-recall first", "Recall first blue", modify, view),
        ]:
            (request,) = await self.output(stream, command, expected)
            self.assertIsInstance(request, raw.functions.messages.EditMessage)
            self.assertEqual((request.peer.user_id, request.id), (202, stream.next_id))
            self.assertEqual(len(module.commands), 1)
            injected, message, store, loop = module.commands[0]
            self.assertIs(injected, client)
            self.assertIs(store, services.sqlite)
            self.assertIs(loop, asyncio.get_running_loop())
            self.assertEqual(message.id, stream.next_id)
            self.assertEqual(message.parameter, command.split()[1:])
            if module is pyro:
                self.assertIsInstance(message, types.Message)
                self.assertIs(message._client, stream.primary)
            else:
                self.assertIsInstance(message, events.NewMessage.Event)
                self.assertIsInstance(message.message, modify.NativeMessage)
                self.assertIs(message.client, view)
        await self.clock(stream, ",time 0")
        await self.clock(stream, "-time 0")

    async def check_native_filters(self, stream, view, pyro, modify):
        from pyrogram import types
        from telethon import events

        # The literal word, without a command prefix, must reach both native decorators.
        await self.output(stream, "notice shared", sender=202)
        number = stream.next_id
        for module, expected_client in [(pyro, stream.primary), (modify, view)]:
            self.assertEqual(len(module.notices), 1, module.__name__)
            client, message, match, loop = module.notices[0]
            self.assertIs(client, expected_client)
            self.assertIs(loop, asyncio.get_running_loop())
            self.assertEqual((message.id, match), (number, "shared"))
            if module is pyro:
                self.assertIsInstance(message, types.Message)
                self.assertEqual((message.chat.id, message.from_user.id), (202, 202))
            else:
                self.assertIsInstance(message, events.NewMessage.Event)
                self.assertIsInstance(message.message, modify.NativeMessage)
                self.assertEqual((message.chat_id, message.sender_id), (202, 202))

        for text, options in [
            ("notice wrong sender", {"sender": 303}),
            ("notice outgoing", {}),
            ("notice group", {"sender": 202, "chat": -404}),
            ("notice edited", {"sender": 202, "edited": True}),
            ("different text", {"sender": 202}),
            ("Notice wrong case", {"sender": 202}),
            (",notice prefixed", {"sender": 202}),
            ("-notice prefixed", {"sender": 202}),
        ]:
            await self.output(stream, text, **options)
        self.assertEqual(len(pyro.notices), 1)
        self.assertEqual(len(modify.notices), 1)

        # The SDKs make independent decisions on the same stream, including an
        # asynchronous Telethon builder predicate that must be awaited.
        await self.output(stream, "notice pyro-only", sender=202)
        await self.output(stream, "notice modify-only", sender=202)
        self.assertEqual([row[2] for row in pyro.notices], ["shared", "pyro-only"])
        self.assertEqual([row[2] for row in modify.notices], ["shared", "modify-only"])

    async def check_prefixes(self, stream):
        # A unique command accepts either legacy owner's prefix. A collision is
        # resolved by that prefix. Authored regular expressions are kept literal.
        await self.output(stream, "-remember coral", "Remembered coral")
        await self.output(stream, ",recall unique", "Recall unique coral")
        await self.output(stream, "，recall wide", "Recall wide coral")
        for prefix, owner in [(",", "Pyro"), ("，", "Pyro"), ("-", "Modify")]:
            await self.output(stream, f"{prefix}stamp shared", f"{owner} stamp shared")
        await self.output(stream, ",literal text", "Pyro literal text")
        await self.output(stream, "-literal text", "Modify literal text")
        await self.output(stream, "，literal text")
        await self.output(stream, "/literal text")

    async def check_sudo(self, stream, services, pyro, modify):
        from offline import PEER, STRANGER

        from pagermaid.group_manager import Permission, add_permission_for_user

        initial_pyro = len(pyro.commands)
        initial_modify = len(modify.commands)
        store = services.sqlite
        store["sudo_list"] = [PEER]
        store["sudo_enable"] = False
        await self.output(stream, ",remember forged", sender=PEER)
        await self.output(stream, "-recall forged", sender=PEER)
        await self.output(stream, "/remember inactive", sender=PEER)
        await self.output(stream, "/recall inactive", sender=PEER)
        store["sudo_enable"] = True
        await self.output(stream, "/remember denied", sender=PEER)
        await self.output(stream, "/recall denied", sender=PEER)
        self.assertEqual(
            (len(pyro.commands), len(modify.commands)), (initial_pyro, initial_modify)
        )

        for user in [PEER, STRANGER]:
            add_permission_for_user(str(user), Permission("plugins.remember"))
        await self.output(stream, "/remember unlisted", sender=STRANGER)
        await self.output(stream, "/remember amber", "Remembered amber", sender=PEER)
        await self.output(stream, "/recall denied", sender=PEER)
        for user in [PEER, STRANGER]:
            add_permission_for_user(str(user), Permission("plugins.recall"))
        await self.output(stream, "/recall unlisted", sender=STRANGER)
        await self.output(
            stream, "/recall allowed", "Recall allowed amber", sender=PEER
        )
        add_permission_for_user(str(PEER), Permission("modules.time"))
        await self.clock(stream, "/time 0", sender=PEER)
        self.assertEqual(
            (len(pyro.commands), len(modify.commands)),
            (initial_pyro + 1, initial_modify + 1),
        )

        # Identically named plugins deliberately require *different* original
        # permissions. A namespace selects a handler, it does not grant access.
        await self.output(stream, "/pyro:stamp denied", sender=PEER)
        await self.output(stream, "/modify:stamp denied", sender=PEER)
        add_permission_for_user(str(PEER), Permission("plugins.stamp"))
        await self.output(
            stream, "/modify:stamp member", "Modify stamp member", sender=PEER
        )
        await self.output(stream, "/pyro:stamp denied", sender=PEER)
        add_permission_for_user(str(PEER), Permission("plugins_root.stamp"))
        await self.output(
            stream, "/pyro:stamp member", "Pyro stamp member", sender=PEER
        )
        await self.output(stream, "/stamp ambiguous", sender=PEER)
        for scope, permission in [
            ("pyro", "plugins_root.stamp"),
            ("modify", "plugins.stamp"),
        ]:
            add_permission_for_user(str(STRANGER), Permission(permission))
            await self.output(stream, f"/{scope}:stamp unlisted", sender=STRANGER)
        store["sudo_enable"] = False
        for scope in ["pyro", "modify"]:
            await self.output(stream, f"/{scope}:stamp inactive", sender=PEER)
        store["sudo_enable"] = True


if __name__ == "__main__":
    if sys.argv[1:] == ["--instance"]:
        asyncio.run(MixedRuntime().instance())
    else:
        unittest.main()
