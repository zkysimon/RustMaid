"""Exercise the installed built-ins with local callbacks at the Telegram boundary."""

import unittest
from datetime import datetime, timezone
from importlib import import_module
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, call, patch

from pyrogram.enums import ChatType
from pyrogram.parser import Parser
from pyrogram.raw.functions import Ping

from tests.commands.offline import CommandEnvironment, event, history

from .service_fixtures import PRODUCT


class BuiltinBehaviorTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        fixture = CommandEnvironment(PRODUCT, "pyro")
        self.env = fixture.__enter__()
        self.addCleanup(fixture.__exit__, None, None, None)
        self.commands = self.env.commands

    def test_privileged_commands_and_subcommands_require_admin(self):
        for key in (
            ("sudo",),
            ("sudo", "gaddu"),
            ("recovery",),
            ("prune",),
            ("yourprune",),
            ("deny", "true"),
        ):
            with self.subTest(command=key):
                options = self.env.registrations[key]
                self.assertTrue(options["need_admin"])
                self.assertFalse(options["is_plugin"])
        self.assertTrue(self.env.registrations[("alias",)]["disallow_alias"])
        self.assertFalse(self.env.registrations[("help",)].get("need_admin", False))

    async def test_ghost_and_deny_apply_only_to_the_selected_chat(self):
        avoid = self.commands["avoid"]
        message = event()
        other = event(chat=SimpleNamespace(id=15))
        client = SimpleNamespace(
            get_me=AsyncMock(return_value=SimpleNamespace(id=99)),
            read_chat_history=AsyncMock(),
        )
        await avoid.ghost_true(client, message)
        self.assertIs(self.env.sqlite["ghosted.chat_id.14"], True)
        await avoid.set_read_acknowledgement(client, message)
        await avoid.set_read_acknowledgement(client, other)
        client.read_chat_history.assert_awaited_once_with(14)
        await avoid.ghost_status(message)
        message.edit.assert_awaited_with("ghost_e_exist")
        await avoid.deny_true(client, message)
        self.assertIs(self.env.sqlite["denied.chat_id.14"], True)
        message.safe_delete.reset_mock()
        await avoid.message_removal(message)
        await avoid.message_removal(other)
        message.safe_delete.assert_awaited_once_with()
        other.safe_delete.assert_not_awaited()
        await avoid.ghost_false(client, message)
        await avoid.deny_false(client, message)
        await avoid.deny_false(client, message)
        message.edit.assert_awaited_with("deny_e_noexist")
        message.chat.id = 99
        await avoid.deny_true(client, message)
        message.edit.assert_awaited_with("ghost_e_mark")
        self.assertFalse(self.env.sqlite)

    async def test_sudo_membership_guards_group_changes_and_avoids_duplicates(self):
        sudo = self.commands["sudo"]
        message = event(
            reply_to_message=SimpleNamespace(from_user=SimpleNamespace(id=46)),
            parameter=["gaddu", "editors"],
        )
        await sudo.sudo_gaddu(message)
        self.env.groups.add_user_to_group.assert_not_called()
        self.env.bot.edit_delete.assert_awaited_with(message, "__sudo_no__")
        await sudo.sudo_on(message)
        self.assertTrue(self.env.sqlite["sudo_enable"])
        await sudo.sudo_add(message)
        await sudo.sudo_add(message)
        self.assertEqual(self.env.sqlite["sudo_list"], [46])
        self.env.groups.add_user_to_group.assert_called_once_with("46", "default")
        await sudo.sudo_gaddu(message)
        self.env.groups.add_user_to_group.assert_called_with("46", "editors")
        message.edit.assert_awaited_with("sudo_group_add_user")
        await sudo.sudo_remove(message)
        await sudo.sudo_off(message)
        self.assertEqual(self.env.sqlite["sudo_list"], [])
        self.assertNotIn("sudo_enable", self.env.sqlite)

    async def test_help_checks_permission_for_lists_and_individual_commands(self):
        help_module = self.commands["help"]
        for name, permission in (
            ("help", "allowed"),
            ("weather", "allowed"),
            ("secret", "denied"),
        ):
            self.env.help_messages[name] = {
                "permission": permission,
                "use": f"usage {name}",
            }
        message = event(text=",help")
        await help_module.help_command(message)
        edit = message.edit.await_args
        shown = await Parser(None).parse(edit.args[0], edit.kwargs["parse_mode"])
        self.assertEqual(shown["message"].splitlines()[:2], ["help_list:", "weather"])
        self.assertNotIn("secret", shown["message"])
        self.assertIn('",help <command>"', shown["message"])
        self.assertTrue(edit.kwargs["link_preview_options"].is_disabled)
        await help_module.help_raw_command(message)
        edit = message.edit.await_args
        shown = await Parser(None).parse(edit.args[0], edit.kwargs["parse_mode"])
        self.assertEqual(shown["message"].splitlines()[1], "help, weather")
        message.arguments = "secret"
        await help_module.help_command(message)
        message.edit.assert_awaited_with("help_no_permission")
        message.owner = True
        await help_module.help_command(message)
        message.edit.assert_awaited_with("usage secret")

    async def test_clock_resolves_country_names_and_clamps_utc_offsets(self):
        clock = self.commands["clock"]
        self.assertEqual(
            (await clock.get_timezone("Britain (Uk)")).zone, "Europe/London"
        )
        self.assertEqual((await clock.get_timezone("gb")).zone, "Europe/London")
        instant = datetime(2026, 1, 1, 0, 15, tzinfo=timezone.utc)
        with patch.object(clock, "datetime") as fake:
            fake.now.side_effect = lambda zone: instant.astimezone(zone)
            for offset, expected in (
                ("-20", "2025-12-31 12:15"),
                ("0", "2026-01-01 00:15"),
                ("20", "2026-01-01 12:15"),
            ):
                with self.subTest(offset=offset):
                    message = event(parameter=[offset])
                    await clock.time(message)
                    self.assertIn(expected, message.edit.await_args.args[0])
            self.assertEqual(fake.now.call_count, 3)
        message.parameter = ["unknown"]
        await clock.time(message)
        message.edit.assert_awaited_with("arg_error")

    async def test_log_and_repeat_keep_reply_target_thread_and_content_restrictions(
        self,
    ):
        messages = self.commands["message"]
        reply = event(forward=AsyncMock())
        message = event(reply_to_message=reply, arguments="2")
        await messages.uslog(message)
        reply.forward.assert_awaited_once_with(-71)
        message.edit.assert_awaited_with("uslog_success")
        reply.forward.reset_mock()
        await messages.re(message)
        self.assertEqual(
            reply.forward.await_args_list, [call(14, message_thread_id=3)] * 2
        )
        message.safe_delete.assert_awaited_once()
        reply.forward.reset_mock()
        for count, response in (
            ("101", "re_too_big"),
            ("-1", "re_arg_error"),
            ("many", "re_arg_error"),
        ):
            message.arguments = count
            await messages.re(message)
            message.edit.assert_awaited_with(response)
        message.arguments = "1"
        for protected in (message.chat, reply):
            protected.has_protected_content = True
            await messages.re(message)
            message.edit.assert_awaited_with("re_forbidden")
            protected.has_protected_content = False
        reply.forward.assert_not_awaited()
        message.safe_delete.assert_awaited_once()
        self.env.config.LOG = False
        await messages.logging(message)
        message.edit.assert_awaited_with("uslog_log_disable")

    async def test_prune_collects_thread_pages_before_deleting_selected_range(self):
        prune = self.commands["prune"]
        message = event(
            text=",prune",
            id=213,
            reply_to_message=event(id=9),
            topic=SimpleNamespace(id=3),
        )
        available = list(range(214, 7, -1))

        async def pages():
            offset = 0
            while page := available[offset : offset + 100]:
                for number in page:
                    yield SimpleNamespace(id=number)
                offset += len(page)

        def remove(chat_id, ids):
            self.assertEqual(chat_id, 14)
            available[:] = [number for number in available if number not in ids]

        notice = event()
        client = SimpleNamespace(
            get_discussion_replies=Mock(return_value=pages()),
            delete_messages=AsyncMock(side_effect=remove),
            send_message=AsyncMock(return_value=notice),
        )
        with patch.object(
            import_module("pagermaid.common._prune"), "sleep", new_callable=AsyncMock
        ):
            await prune.prune(client, message)
        client.get_discussion_replies.assert_called_once_with(14, 3)
        batches = [entry.args[1] for entry in client.delete_messages.await_args_list]
        self.assertEqual([len(page) for page in batches], [100, 100, 5])
        self.assertEqual(
            [item for page in batches for item in page], list(range(213, 8, -1))
        )
        self.assertEqual(available, [214, 8])
        client.send_message.assert_awaited_once_with(
            14, "spn_deleted 205 / 205 prune_hint2", message_thread_id=3
        )
        notice.delete.assert_awaited_once_with()

    async def test_selfprune_deduplicates_recent_and_search_results(self):
        prune = self.commands["prune"]
        message = event(parameter=["3"], id=30)
        items = [
            SimpleNamespace(id=n, from_user=SimpleNamespace(is_self=True))
            for n in (31, 29, 28, 23)
        ]
        client = SimpleNamespace(
            get_chat_history=Mock(return_value=history(items[:3])),
            search_messages=Mock(return_value=history(items)),
            delete_messages=AsyncMock(),
            send_message=AsyncMock(return_value=event()),
        )
        with patch.object(
            import_module("pagermaid.common._prune"), "sleep", new_callable=AsyncMock
        ):
            await prune.self_prune(client, message)
        client.search_messages.assert_called_once_with(14, from_user="me", min_id=0)
        client.delete_messages.assert_awaited_once_with(14, [29, 28, 23])
        message.delete.assert_awaited_once_with()
        self.env.bot.log.assert_awaited_with("prune_hint1sp_hint 3 / 3 prune_hint2")

    async def test_block_and_unblock_use_the_resolved_contact(self):
        account = self.commands["account"]
        client = SimpleNamespace(
            block_user=AsyncMock(return_value=True),
            unblock_user=AsyncMock(return_value=False),
        )
        message = event(
            parameter=["handle"],
            text=",block handle",
            obtain_user=Mock(return_value=51),
        )
        await account.block_user(client, message)
        client.block_user.assert_awaited_once_with(51)
        message.edit.assert_awaited_with("block_success `51`")
        message.text = ",unblock handle"
        await account.unblock_user(client, message)
        client.unblock_user.assert_awaited_once_with(51)
        message.edit.assert_awaited_with("`51` unblock_exist")
        message.obtain_user.return_value = None
        await account.unblock_user(client, message)
        client.unblock_user.assert_awaited_once()
        message.edit.assert_awaited_with("error_prefixarg_error")

    async def test_stats_classifies_dialogs_and_ping_times_the_request_and_edit(self):
        status = self.commands["status"]
        kinds = [ChatType.PRIVATE, ChatType.BOT, ChatType.SUPERGROUP, ChatType.PRIVATE]
        dialogs = [SimpleNamespace(chat=SimpleNamespace(type=kind)) for kind in kinds]
        client = SimpleNamespace(
            get_dialogs_list=AsyncMock(return_value=dialogs), invoke=AsyncMock()
        )
        message = event()
        await status.stats(client, message)
        text = message.edit.await_args.args[0]
        for row in (
            "dialogs: `4`",
            "private: `2`",
            "bot: `1`",
            "supergroup: `1`",
            "group: `0`",
            "channel: `0`",
        ):
            self.assertIn("stats_" + row, text)
        with patch.object(
            import_module("pagermaid.common._command_status"),
            "perf_counter",
            side_effect=[3, 4.25, 4.375],
        ):
            await status.ping(client, message)
        client.invoke.assert_awaited_once()
        self.assertIsInstance(client.invoke.await_args.args[0], Ping)
        message.edit.assert_awaited_with("Pong!| PING: 1250.0 | MSG: 125.0")
