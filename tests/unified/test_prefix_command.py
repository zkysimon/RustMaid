"""Offline callers of the chat prefix command and its rendered help."""

import sys
import unittest
from contextlib import ExitStack
from importlib import import_module
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import yaml
from pyrogram import enums, types
from pyrogram.parser import Parser

from pagermaid_compat import prefixes
from tests.commands.offline import CommandEnvironment, event
from tests.unified.service_fixtures import PRODUCT


class PrefixCommandTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.env = stack.enter_context(CommandEnvironment(PRODUCT, "pyro"))
        stack.enter_context(
            patch.multiple(prefixes, _store={}, _live=None, _needs_repair=False)
        )
        # Use the same self and sudo checks as the normal listener.
        del sys.modules["pagermaid.utils.listener"]
        self.auth = import_module("pagermaid.utils.listener")
        self.catalogs = {
            path.stem: yaml.safe_load(path.read_text("utf-8"))
            for path in (PRODUCT / "languages/built-in").glob("*.yml")
        }
        self.en = self.catalogs["en"]
        sys.modules["pagermaid.utils"].lang = self.en.__getitem__
        self.module = import_module("pagermaid.modules.prefix")

    async def invoke(self, text, *, outgoing=True, is_self=True):
        msg = event(
            text=text,
            arguments=text.partition(" ")[2],
            outgoing=outgoing,
            from_user=SimpleNamespace(id=43, is_self=is_self),
        )
        with prefixes.packet_scope():
            await self.module.prefix(msg)
        return msg

    async def test_commands_show_the_newly_usable_prefix(self):
        for text, active, example in (
            ("-prefix set  !  .", ("!", "."), "!prefix"),
            ("!prefix add ！", ("!", ".", "！"), "!prefix"),
            ("！prefix remove .", ("!", "！"), "！prefix"),
            ("！prefix reset", ("-", ",", "，"), ",prefix"),
            (",prefix !", ("!",), "!prefix"),
            ("!prefix set ! !p", ("!", "!p"), "!pprefix"),
        ):
            with self.subTest(text=text):
                msg = await self.invoke(text)
                self.assertEqual(prefixes.current(), active)
                rendered = msg.edit.await_args.args[0]
                self.assertIn("  ".join(active), rendered)
                self.assertIn(self.en["prefix_next"].format(command=example), rendered)
                self.assertIsNotNone(
                    prefixes.OwnerPattern("prefix", "app").match(example)
                )
                self.assertIs(
                    msg.edit.await_args.kwargs["parse_mode"], enums.ParseMode.DISABLED
                )

    async def test_invalid_change_keeps_working_command(self):
        await self.invoke("-prefix !")
        for args in (
            "set",
            "add",
            "remove",
            "reset X",
            "unknown X",
            "set /",
            "remove ! ?",
            "remove !",
        ):
            with self.subTest(args=args):
                msg = await self.invoke("!prefix " + args)
                self.assertEqual(prefixes.current(), ("!",))
                reply = msg.edit.await_args.args[0]
                self.assertIn(self.en["prefix_invalid"], reply)
                self.assertIn("!prefix reset", reply)

    async def test_sudo_grant_does_not_authorize_an_instance_change(self):
        options = self.env.registrations["prefix",]
        self.assertFalse(options["is_plugin"])
        self.assertTrue(options["outgoing"])
        self.assertTrue(options["need_admin"])
        self.env.sqlite.update(sudo_enable=True, sudo_list=[43])
        with patch.object(self.auth, "enforce_permission", return_value=True):
            guest = await self.invoke("/prefix !", outgoing=False, is_self=False)
            self.assertTrue(await self.auth.sudo_filter("system.prefix")(None, guest))
        guest.edit.assert_not_awaited()
        self.assertEqual(prefixes.current(), prefixes.DEFAULTS)
        await self.invoke("-prefix !", outgoing=False, is_self=True)
        self.assertEqual(prefixes.current(), ("!",))

    async def test_status_uses_the_alias_in_all_four_languages(self):
        self.env.config.alias_dict["prefix"] = "keys"
        for language in ("en", "zh-cn", "zh-tw", "ja"):
            catalog = self.catalogs[language]
            with (
                self.subTest(language=language),
                patch.object(self.module, "lang", catalog.__getitem__),
            ):
                msg = await self.invoke("，keys")
                reply = msg.edit.await_args.args[0]
                self.assertIn(catalog["prefix_active"], reply)
                self.assertIn("  ".join(prefixes.DEFAULTS), reply)
                for args in ("set ! .", "!", "add ！", "remove .", "reset"):
                    self.assertIn(f"，keys {args}", reply)

    async def test_markup_in_prefix_is_literal_in_help_and_in_a_forum_edit(self):
        self.env.config.alias_dict.update(help="guide", status="info")
        self.env.module("pagermaid.hook", HookRunner=object())
        state = sys.modules["pagermaid.static"]
        state.read_context, state.all_permissions = {}, []
        registration = import_module("pagermaid._dispatch").Registration
        options = {
            "command": "status",
            "is_plugin": False,
            "description": "Description",
            "parameters": "<option>",
        }
        registration.from_options(options, "pyro").publish_help(options, "pyro")
        self.assertIn(",info <option>", self.env.help_messages["info"]["use"])

        client = SimpleNamespace(
            edit_message_text=AsyncMock(), send_message=AsyncMock()
        )
        forum = types.Chat(id=-1000000000042, type=enums.ChatType.FORUM)
        source = types.Message(
            client=client,
            id=81,
            from_user=types.User(id=43, is_self=True),
            chat=forum,
            message_thread_id=37,
            outgoing=True,
            text="-prefix `<&",
        )
        source.arguments = "`<&"
        await self.module.prefix(source)
        edit = client.edit_message_text.await_args.kwargs
        self.assertEqual((edit["chat_id"], edit["message_id"]), (forum.id, 81))
        self.assertIn("`<&prefix", edit["text"])
        client.send_message.assert_not_awaited()

        helper = self.env.commands["help"]
        self.assertIn("`<&info <option>", self.env.help_messages["info"]["use"])
        msg = event(text="`<&guide", owner=True)
        with patch.object(helper, "lang", self.en.__getitem__):
            for args, expected in (
                ("", "`<&guide <command>"),
                ("info", "`<&info <option>"),
            ):
                msg.arguments = args
                await helper.help_command(msg)
                call = msg.edit.await_args
                parsed = await Parser(None).parse(
                    call.args[0], call.kwargs.get("parse_mode")
                )
                self.assertIn(expected, parsed["message"])
