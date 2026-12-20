"""Exercise the single queue with real Pyrogram and Telethon objects, offline."""

import asyncio
import subprocess
import sys
import threading
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch

from pyrogram import Client, ContinuePropagation, StopPropagation, filters, raw, types
from pyrogram.handlers import (
    EditedMessageHandler,
    ErrorHandler,
    MessageHandler,
    RawUpdateHandler,
    UserStatusHandler,
)
from telethon import events
from telethon.tl import types as tl

from pagermaid_compat import dispatcher, transport

tg = raw.types


class DispatcherTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.primary = Client("offline", api_id=1, api_hash="offline", in_memory=True)
        self.primary.me = types.User(id=7, is_self=True, first_name="Self")
        self.addCleanup(self.primary.executor.shutdown)
        self.primary.invoke = AsyncMock(
            side_effect=AssertionError("unexpected Telegram RPC")
        )
        self.modify = transport.get_client(self.primary)
        dispatcher.install(self.primary)
        self.calls = []
        self.users = {42: tg.User(id=42, first_name="Peer")}

    def message(self, text="hello", number=1, update=tg.UpdateNewMessage, **fields):
        message = tg.Message(
            id=number,
            from_id=tg.PeerUser(user_id=42),
            peer_id=fields.pop("peer_id", tg.PeerUser(user_id=42)),
            message=text,
            date=1,
            restriction_reason=[],
            **fields,
        )
        return update(message=message, pts=number, pts_count=1)

    async def deliver(self, update, chats=None):
        await dispatcher.dispatch_packet(self.primary, update, self.users, chats or {})

    def pyro(
        self, label, group, kind=MessageHandler, condition=None, signal=None, hint=None
    ):
        async def callback(client, event, *args):
            self.calls.append((label, event, dispatcher.current_event()))
            if signal:
                raise signal

        handler = kind(callback, condition)
        if hint:
            handler._pagermaid_route = hint
        self.primary.add_handler(handler, group)
        return handler

    def tele(self, label, priority, builder=None, signal=None, hint=None):
        async def callback(event):
            self.calls.append((label, event, dispatcher.current_event()))
            if signal:
                raise signal

        callback._priority = priority
        if hint:
            callback._pagermaid_route = hint
        self.modify.add_event_handler(callback, builder)
        return callback

    def labels(self):
        return [label for label, _, _ in self.calls]

    async def test_primary_queue_interleaves_ties_and_preserves_group_break(self):
        worker = self.primary.dispatcher.handler_worker
        dispatcher.install(self.primary)
        self.assertIs(self.primary.dispatcher.handler_worker, worker)
        self.assertIs(worker.__self__, self.primary.dispatcher)

        self.pyro("first", 5, signal=ContinuePropagation)
        self.tele("modify", 5, events.NewMessage)
        self.pyro("second", 5)
        self.tele("direct raw", 5)
        self.pyro("closed group", 5)
        self.pyro("pyro raw", 6, RawUpdateHandler)
        self.tele("stop", 7, events.NewMessage, signal=events.StopPropagation)
        self.pyro("after stop", 8)

        update = self.message()
        parser = self.primary.dispatcher.update_parsers[type(update)]
        parser = AsyncMock(wraps=parser)
        self.primary.dispatcher.update_parsers[type(update)] = parser
        self.primary.dispatcher.updates_queue.put_nowait((update, self.users, {}))
        self.primary.dispatcher.updates_queue.put_nowait(None)
        with patch.object(
            transport, "prepare_events", wraps=transport.prepare_events
        ) as prepare:
            await worker()
        parser.assert_awaited_once()
        prepare.assert_awaited_once()
        self.assertEqual(
            self.labels(),
            ["first", "modify", "second", "direct raw", "pyro raw", "stop"],
        )
        self.assertTrue(all(event is active for _, event, active in self.calls))
        self.assertIs(self.calls[0][1], self.calls[2][1])
        self.assertIs(self.calls[1][1], self.calls[-1][1])
        self.assertIsInstance(self.calls[1][1], events.NewMessage.Event)
        self.assertIsInstance(self.calls[3][1], tl.UpdateNewMessage)
        self.assertIs(self.calls[4][1], update)
        self.assertIsNone(dispatcher.current_event())
        self.primary.invoke.assert_not_awaited()

    async def test_native_command_candidates_and_real_permissions(self):
        checked = []

        async def deny(_, client, message):
            checked.append(message.text)
            return False

        self.pyro("forbidden", 1, condition=filters.create(deny), hint=("ping", ",，"))
        self.pyro(
            "literal",
            2,
            condition=filters.regex(r"(?i)^[,，]ping$"),
            hint=("ping", ",，"),
        )

        async def restrict(event):
            checked.append(event.raw_text)
            return event.out

        self.tele(
            "modify sudo",
            3,
            events.NewMessage(pattern=r"(?i)^/modify:ping$", func=restrict),
            hint=("ping", "/"),
        )
        self.tele("raw", 4)
        with patch.object(dispatcher, "Router", wraps=dispatcher.Router) as native:
            await self.deliver(self.message("，PiNg"))
            await self.deliver(self.message("unrelated"))
            await self.deliver(self.message("/modify:ping"))
            await self.deliver(self.message("/modify:PiNg", out=True))
            await self.deliver(self.message("/pyro:ping", out=True))
        native.assert_called_once()
        self.assertEqual(checked, ["，PiNg", "/modify:ping", "/modify:PiNg"])
        self.assertEqual(
            self.labels(), ["literal", "raw", "raw", "raw", "modify sudo", "raw", "raw"]
        )

    async def test_edit_channel_caption_and_reaction_filter(self):
        self.pyro("new only", 0, hint=("cap", ","))
        self.pyro(
            "caption",
            1,
            EditedMessageHandler,
            filters.regex(r"(?i)^,cap$")
            & filters.create(lambda _, c, m: m.reactions is None),
            hint=("cap", ","),
        )
        self.tele(
            "edit", 2, events.MessageEdited(pattern=r"(?i)^,cap$"), hint=("cap", ",")
        )
        channel = tg.Channel(
            id=31,
            title="Channel",
            photo=tg.ChatPhotoEmpty(),
            date=1,
            broadcast=True,
            usernames=[],
            restriction_reason=[],
        )
        media = tg.MessageMediaContact(
            phone_number="123", first_name="Peer", last_name="", user_id=42, vcard=""
        )
        fields = {
            "peer_id": tg.PeerChannel(channel_id=31),
            "media": media,
            "post": True,
        }
        await self.deliver(
            self.message(",CaP", update=tg.UpdateEditChannelMessage, **fields),
            {31: channel},
        )
        await self.deliver(
            self.message(
                ",CaP",
                update=tg.UpdateEditChannelMessage,
                reactions=tg.MessageReactions(results=[]),
                **fields,
            ),
            {31: channel},
        )
        self.assertEqual(self.labels(), ["caption", "edit", "edit"])
        self.assertIsNone(self.calls[0][1].text)
        self.assertEqual(self.calls[0][1].caption, ",CaP")
        self.assertIsInstance(self.calls[1][1], events.MessageEdited.Event)

    async def test_nonmessage_and_unknown_update_with_raw_filters(self):
        self.pyro("status", 1, UserStatusHandler)
        self.tele("status event", 2, events.UserUpdate)
        self.tele("config only", 3, events.Raw(types=tl.UpdateConfig))
        raw_calls = []

        async def raw_handler(client, update, users, chats):
            raw_calls.append((update, users, chats, dispatcher.current_event()))

        check = filters.create(lambda _, c, u: isinstance(u, tg.UpdateConfig))
        self.primary.add_handler(RawUpdateHandler(raw_handler, check), 4)
        await self.deliver(
            tg.UpdateUserStatus(user_id=42, status=tg.UserStatusOffline(was_online=1))
        )
        update = tg.UpdateConfig()
        chats = {}
        await dispatcher.dispatch_packet(self.primary, update, self.users, chats)
        self.assertEqual(self.labels(), ["status", "status event", "config only"])
        self.assertIsInstance(self.calls[0][1], types.User)
        self.assertEqual(raw_calls, [(update, self.users, chats, update)])
        self.assertIs(raw_calls[0][2], chats)
        self.primary.invoke.assert_not_awaited()

    async def test_duplicate_registration_removed_by_sdk_and_custom_event_builder(self):
        handler = self.pyro("pyro", 1, signal=ContinuePropagation)
        self.tele("modify", 1, events.NewMessage)
        self.primary.add_handler(handler, 1)
        self.primary.remove_handler(handler, 1)
        await self.deliver(self.message())
        self.assertEqual(self.labels(), ["modify", "pyro"])

        class ConfigEvent(events.NewMessage):
            @classmethod
            def build(cls, update, others=None, self_id=None):
                if isinstance(update, tl.UpdateConfig):
                    return update
                return None

        @self.modify.on(ConfigEvent)
        async def config_event(event):
            self.calls.append(("custom", event, dispatcher.current_event()))

        await self.deliver(tg.UpdateConfig())
        self.assertEqual(self.labels(), ["modify", "pyro", "custom"])
        self.assertIsInstance(self.calls[-1][1], tl.UpdateConfig)
        self.assertIs(self.calls[-1][1], self.calls[-1][2])
        self.assertEqual(self.modify.remove_event_handler(config_event), 1)

        class BrokenBuilder(events.Raw):
            @classmethod
            def build(cls, update, others=None, self_id=None):
                raise RuntimeError("builder failed")

        self.tele("unreachable", 0, BrokenBuilder)
        with self.assertRaisesRegex(RuntimeError, "builder failed"):
            await self.deliver(tg.UpdateConfig())

    async def test_album_timer_uses_the_same_priority_order_without_redelivery(self):
        ready = asyncio.Event()
        self.pyro("individual", 0)
        self.tele("late", 90, events.Album)

        async def album(event):
            self.calls.append(("album", event, dispatcher.current_event()))
            ready.set()
            raise events.StopPropagation

        album._priority = 2
        self.modify.add_event_handler(album, events.Album)
        await self.deliver(self.message(number=4, grouped_id=81))
        await self.deliver(self.message(number=5, grouped_id=81))
        await asyncio.wait_for(ready.wait(), timeout=3)
        self.assertEqual(self.labels(), ["individual", "individual", "album"])
        event = self.calls[-1][1]
        self.assertIs(event, self.calls[-1][2])
        self.assertEqual([message.id for message in event.messages], [4, 5])

    async def test_nonmatching_sdk_views_are_lazy(self):
        self.pyro("status", 1, UserStatusHandler)
        self.tele(
            "modify command",
            2,
            events.NewMessage(pattern="^,command$"),
            hint=("command", ","),
        )
        self.pyro("raw", 3, RawUpdateHandler)
        update = self.message("hello")
        parser = AsyncMock(side_effect=AssertionError("unexpected message parse"))
        self.primary.dispatcher.update_parsers[type(update)] = parser
        with patch.object(transport, "prepare_events") as prepare:
            await self.deliver(update)
        self.assertEqual(self.labels(), ["raw"])
        parser.assert_not_awaited()
        prepare.assert_not_awaited()

    async def test_reload_in_callback_keeps_this_packet_and_replaces_next(self):
        gate = asyncio.Event()
        resume = asyncio.Event()

        async def reload(client, message):
            if message.id == 1:
                client.remove_handler(old, 20)
                self.pyro("new pyro", 20)
                self.modify._event_builders.clear()
                self.tele("new modify", 30, events.NewMessage)
                gate.set()
                await resume.wait()

        self.primary.add_handler(MessageHandler(reload), 0)
        old = self.pyro("old pyro", 20)
        self.tele("old modify", 30, events.NewMessage)
        with patch.object(dispatcher, "Router", wraps=dispatcher.Router) as native:
            first = asyncio.create_task(self.deliver(self.message(number=1)))
            try:
                await asyncio.wait_for(gate.wait(), 3)
                await self.deliver(self.message(number=2))
            finally:
                resume.set()
                await first
            await self.deliver(self.message(number=3))
        self.assertEqual(native.call_count, 2)
        self.assertEqual(
            self.labels(),
            [
                "new pyro",
                "new modify",
                "old pyro",
                "old modify",
                "new pyro",
                "new modify",
            ],
        )
        self.assertEqual([event.id for _, event, _ in self.calls], [2, 2, 1, 1, 3, 3])

    async def test_real_telethon_conversation_precedes_even_stopping_pyro_handler(self):
        async with self.modify.conversation(tl.InputPeerUser(42, 0)) as conversation:
            response = conversation.get_response(0)
            observed = []

            async def stop(client, message):
                observed.append([item.id for item in conversation._incoming])
                raise StopPropagation

            self.primary.add_handler(MessageHandler(stop), -50)
            self.tele("after stop", 0, events.NewMessage)
            await self.deliver(self.message())
            self.assertEqual(observed, [[1]])
            self.assertEqual((await response).raw_text, "hello")
            self.assertFalse(self.calls)

            self.modify._event_builders.clear()
            response = conversation.get_response(1, timeout=2)
            await self.deliver(self.message(number=2))
            self.assertEqual((await response).id, 2)
        self.primary.invoke.assert_not_awaited()

    async def test_error_handlers_sync_executor_and_task_cancellation(self):
        loop_thread = threading.get_ident()
        observed = []

        def broken(client, update, users, chats):
            observed.append((threading.get_ident(), dispatcher.current_event()))
            raise ValueError("bad callback")

        self.primary.add_handler(RawUpdateHandler(broken), 1)
        self.pyro("closed group", 1)
        error_handler = AsyncMock()
        self.primary.add_handler(ErrorHandler(error_handler, exceptions=ValueError), 2)
        self.tele("still delivered", 3, events.NewMessage)
        update = self.message()
        await self.deliver(update)
        exc, handler, raw_update = error_handler.await_args.args[1:4]
        self.assertIsInstance(exc, ValueError)
        self.assertIs(handler.callback, broken)
        self.assertIs(raw_update, update)
        self.assertIs(observed[0][1], update)
        self.assertNotEqual(observed[0][0], loop_thread)
        self.assertEqual(self.labels(), ["still delivered"])

        self.tele("cancel", -1, events.NewMessage, signal=asyncio.CancelledError)
        with self.assertRaises(asyncio.CancelledError):
            await self.deliver(update)
        self.assertIsNone(dispatcher.current_event())

    async def test_pyromod_wait_bypasses_command_index_for_its_chat(self):
        if "pyromod.listen" not in sys.modules:
            # pyromod patches the SDK classes process-wide. Isolate that import
            # from other suites, using the existing offline app fixture.
            result = await asyncio.to_thread(
                subprocess.run,
                [
                    sys.executable,
                    "-B",
                    "-c",
                    (
                        "from tests.adapters.offline import prepare; prepare(); "
                        "import pyromod.listen, unittest; unittest.main(module=None)"
                    ),
                    f"tests.unified.test_dispatcher.DispatcherTests.{self._testMethodName}",
                ],
                cwd=Path(__file__).resolve().parents[2],
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return

        primary = Client("listening", api_id=1, api_hash="offline", in_memory=True)
        self.addCleanup(primary.executor.shutdown)
        primary.me = self.primary.me
        primary.invoke = AsyncMock(
            side_effect=AssertionError("unexpected Telegram RPC")
        )
        dispatcher.install(primary)
        callback = AsyncMock()
        handler = EditedMessageHandler(callback, filters.regex("^,only$"))
        handler._pagermaid_route = ("only", ",")
        primary.add_handler(handler, 2)
        wait = asyncio.create_task(
            primary.listen(42, filters.regex("reply"), timeout=3)
        )
        await asyncio.sleep(0)
        await dispatcher.dispatch_packet(
            primary, self.message("reply", update=tg.UpdateEditMessage), self.users, {}
        )
        response = await wait
        self.assertEqual(response.text, "reply")
        self.assertEqual(response.matches[0].group(), "reply")
        callback.assert_not_awaited()
        seen = []

        def first(client, event):
            seen.append(dispatcher.current_event())
            raise ContinuePropagation

        primary.dispatcher.add_handler(EditedMessageHandler(first), 2, first=True)
        await dispatcher.dispatch_packet(
            primary, self.message(",only", update=tg.UpdateEditMessage), self.users, {}
        )
        callback.assert_awaited_once()
        self.assertEqual(seen, [callback.await_args.args[1]])
        primary.invoke.assert_not_awaited()


if __name__ == "__main__":
    unittest.main()
