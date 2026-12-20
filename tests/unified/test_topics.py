"""Offline layer-233 forum routing on the unified dispatch and RPC paths."""

import asyncio
import gc
import threading
import unittest
import weakref
from contextlib import ExitStack
from copy import copy
from itertools import count
from unittest.mock import patch

import pyrogram
from pyrogram import raw
from pyrogram.handlers import MessageHandler
from pyrogram.raw.all import layer
from telethon import events, functions, types, utils
from telethon.tl import TLRequest
from telethon.tl.alltlobjects import LAYER
from telethon.tl.custom import InlineResult

from pagermaid_compat import dispatcher
from pagermaid_compat.context import EventViews
from pagermaid_compat.transport import get_client, to_pyrogram

from .service_fixtures import service_instance
from .test_transport import NOW, OWNER, SENDER, OfflineSession, decoded

FORUM = types.Channel(
    324,
    "Forum",
    types.ChatPhotoEmpty(),
    NOW,
    megagroup=True,
    forum=True,
    username="offline_forum",
    access_hash=4321,
)
PEER = types.PeerChannel(FORUM.id)
DEST = types.InputPeerChannel(FORUM.id, FORUM.access_hash)
OTHER = types.InputPeerChannel(543, 814)
TOPIC = 42
COMMAND = 107


def packet(
    header, *, number=COMMAND, peer=PEER, kind=types.UpdateNewChannelMessage, **fields
):
    message = types.Message(
        number,
        peer,
        NOW,
        ",respond",
        from_id=types.PeerUser(OWNER.id),
        out=True,
        reply_to=header,
        **fields,
    )
    return kind(message, number, 1)


def forum_header(root=TOPIC, **fields):
    return types.MessageReplyHeader(forum_topic=True, reply_to_msg_id=root, **fields)


class TopicTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.assertEqual((layer, LAYER), (233, 233))
        stack = ExitStack()
        self.addCleanup(stack.close)
        workdir = stack.enter_context(service_instance())  # blocks external sockets
        from pagermaid import _runtime_backend

        self.prepare_loop = _runtime_backend.prepare_loop
        p = self.primary = pyrogram.Client(
            "topics",
            api_id=123,
            api_hash="offline",
            in_memory=True,
            workdir=workdir,
            fetch_topics=False,
            fetch_replies=False,
            workers=2,
            skip_updates=True,
        )
        self.addCleanup(p.executor.shutdown)
        self.prepare_loop(p)
        await p.storage.open()
        self.addAsyncCleanup(p.storage.close)
        await p.storage.dc_id(2)
        await p.storage.user_id(OWNER.id)
        await p.storage.is_bot(False)
        await p.fetch_peers([decoded(OWNER), decoded(SENDER), decoded(FORUM)])
        p.me = pyrogram.types.User(
            id=OWNER.id,
            first_name="Owner",
            is_self=True,
            raw=decoded(OWNER),
            client=p,
        )
        self.session = p.session = OfflineSession(2)
        p.is_connected = True
        self.view = get_client(p)
        self.session.respond = self.respond

    def respond(self, request):
        while isinstance(getattr(request, "query", None), TLRequest):
            request = request.query
        if isinstance(request, functions.messages.GetMessagesRequest):
            source = types.Message(
                request.id[0].id, types.PeerUser(SENDER.id), NOW, "copy me"
            )
            return types.messages.Messages([source], [], [], [SENDER])

        # Return ordinary server message-ID mappings for real high-level SDK calls.
        updates = []
        if isinstance(request, functions.messages.SendMultiMediaRequest):
            items = [(m.random_id, m.message) for m in request.multi_media]
        elif isinstance(request, functions.messages.ForwardMessagesRequest):
            items = [(r, "forwarded") for r in request.random_id]
        elif isinstance(
            request,
            (
                functions.messages.SendMessageRequest,
                functions.messages.SendMediaRequest,
                functions.messages.SendInlineBotResultRequest,
            ),
        ):
            items = [(request.random_id, getattr(request, "message", "inline"))]
        elif isinstance(
            request,
            (
                functions.messages.EditMessageRequest,
                functions.messages.SendScheduledMessagesRequest,
            ),
        ):
            items = []
        else:
            self.fail(f"Unexpected offline RPC {type(request).__name__}")
        for random_id, text in items:
            peer = utils.get_peer(getattr(request, "to_peer", None) or request.peer)
            number = 1000 + 10 * len(self.session.calls) + len(updates)
            message = types.Message(
                number, peer, NOW, text, out=True, from_id=types.PeerUser(OWNER.id)
            )
            kind = (
                types.UpdateNewChannelMessage
                if isinstance(peer, types.PeerChannel)
                else types.UpdateNewMessage
            )
            updates.extend(
                [types.UpdateMessageID(number, random_id), kind(message, number, 1)]
            )
        return types.Updates(updates, [OWNER, SENDER], [FORUM], NOW, 1)

    def context(self, update=None):
        if update is None:
            update = packet(forum_header())
        return EventViews(self.primary, decoded(update), {}, {FORUM.id: decoded(FORUM)})

    async def test_default_matches_explicit_sdk_bytes_for_all_send_shapes(self):
        p = self.primary
        photo = "https://offline.invalid/photo.jpg"
        album = [
            pyrogram.types.InputMediaPhoto(photo, caption=c) for c in ("one", "two")
        ]

        async def send(method, args, options, **topic_args):
            with patch.object(p, "rnd_id", count(84).__next__):
                await method(
                    "@offline_forum",
                    *args,
                    schedule_date=NOW,
                    disable_notification=True,
                    **options,
                    **topic_args,
                )
            return self.session.calls[-1][1]

        for method, args, options, constructor in [
            (p.send_message, ("**answer**",), {"effect_id": 71}, "SendMessage"),
            (
                p.send_photo,
                (photo,),
                {"caption": "caption", "has_spoiler": True},
                "SendMedia",
            ),
            (p.send_media_group, (album,), {"protect_content": True}, "SendMultiMedia"),
            (p.send_poll, ("Ready?", ["yes", "no"]), {}, "SendMedia"),
            (
                p.forward_messages,
                (SENDER.id, [19, 23]),
                {"hide_sender_name": True},
                "ForwardMessages",
            ),
            (p.copy_message, (SENDER.id, 11), {}, "SendMessage"),
            (p.send_inline_bot_result, (874, "chosen"), {}, "SendInlineBotResult"),
        ]:
            with self.subTest(method=method.__name__):
                explicit = await send(method, args, options, message_thread_id=TOPIC)
                with self.context():
                    inherited = await send(method, args, options)
                self.assertIsInstance(
                    inherited, getattr(functions.messages, constructor + "Request")
                )
                self.assertEqual(inherited.reply_to, types.InputReplyToMessage(TOPIC))
                if constructor == "ForwardMessages":
                    self.assertEqual(inherited.top_msg_id, TOPIC)
                self.assertEqual(bytes(inherited), bytes(explicit))

    async def test_telethon_media_album_inline_and_native_overrides(self):
        photo = types.InputPhoto(92, 43, b"ref")
        inline = InlineResult(
            self.view,
            types.BotInlineResult(
                "chosen", "article", types.BotInlineMessageText("text")
            ),
            query_id=76,
            entity=DEST,
        )
        with self.context():
            await self.view.send_file(DEST, photo, caption="one", schedule=NOW)
            await self.view.send_file(
                DEST, [photo, photo], caption=["one", "two"], schedule=NOW
            )
            await inline.click(hide_via=True)
            await self.view.forward_messages(DEST, [1, 2], from_peer=OTHER)
            await self.view.forward_messages(DEST, 3, from_peer=OTHER, top_msg_id=1)
            await self.primary.send_message(
                "@offline_forum", "General", message_thread_id=1
            )
            await self.view.send_message("@offline_forum", "other topic", reply_to=721)
            await self.primary.send_message(SENDER.id, "private")
            await self.view.send_message(OTHER, "other channel")

        media, album, chosen, forward, general, *texts = [
            rpc for _, rpc, _ in self.session.calls
        ]
        self.assertEqual((media.schedule_date, album.schedule_date), (NOW, NOW))
        self.assertEqual([entry.message for entry in album.multi_media], ["one", "two"])
        self.assertEqual(
            (chosen.id, chosen.query_id, chosen.hide_via), ("chosen", 76, True)
        )
        for rpc in (media, album, chosen, forward):
            self.assertEqual(rpc.reply_to, types.InputReplyToMessage(TOPIC))
        self.assertEqual(
            (forward.top_msg_id, forward.from_peer, forward.id), (TOPIC, OTHER, [1, 2])
        )
        self.assertEqual((general.top_msg_id, general.reply_to), (1, None))
        self.assertEqual(
            [rpc.reply_to for rpc in texts],
            [
                types.InputReplyToMessage(1),
                types.InputReplyToMessage(721),
                None,
                None,
            ],
        )

    async def test_two_workers_native_callbacks_sync_and_detached_tasks(self):
        p = self.primary
        dispatcher.install(p)
        arrived = set()
        together = asyncio.Event()
        release_later = asyncio.Event()
        children, sync_threads = [], []
        loop_thread = threading.get_ident()

        async def later(number):
            await release_later.wait()
            await self.view.send_message("@offline_forum", f"later {number}")

        async def pyro(client, message):
            arrived.add(message.id)
            if len(arrived) == 2:
                together.set()
            await together.wait()
            await client.send_message("@offline_forum", f"pyro {message.id}")
            children.append(asyncio.create_task(later(message.id)))

        def sync(client, message):
            # Native Pyrogram invoke must still bridge this thread back to its loop.
            result = client.invoke(
                raw.functions.messages.SendMessage(
                    peer=to_pyrogram(DEST),
                    message=f"sync {message.id}",
                    random_id=message.id,
                )
            )
            if isinstance(result, raw.types.Updates):
                sync_threads.append(threading.get_ident())

        async def modify(event):
            await event.respond(f"respond {event.id}")
            await event.reply(f"reply {event.id}")
            await self.view(
                functions.messages.SendMessageRequest(
                    "@offline_forum", f"raw {event.id}"
                )
            )

        p.add_handler(MessageHandler(pyro), 0)
        p.add_handler(MessageHandler(sync), 1)
        self.view.add_event_handler(modify, events.NewMessage)
        await p.dispatcher.start()
        try:
            await p.handle_updates(
                decoded(
                    types.Updates(
                        [
                            packet(forum_header(93, reply_to_top_id=TOPIC), number=107),
                            packet(forum_header(83), number=108),
                        ],
                        [OWNER],
                        [FORUM],
                        NOW,
                        1,
                    )
                )
            )
            await asyncio.wait_for(together.wait(), 5)
        finally:
            together.set()
            await asyncio.wait_for(p.dispatcher.stop(), 10)

        await p.send_message("@offline_forum", "outside")
        release_later.set()
        await asyncio.gather(*children)
        self.assertEqual(len(sync_threads), 2)
        self.assertNotIn(loop_thread, sync_threads)
        replies = {rpc.message: rpc.reply_to for _, rpc, _ in self.session.calls}
        expected = {"outside": None}
        for number, topic in [(107, TOPIC), (108, 83)]:
            for method in ("pyro", "sync", "respond", "raw", "later"):
                expected[f"{method} {number}"] = types.InputReplyToMessage(topic)
            expected[f"reply {number}"] = types.InputReplyToMessage(
                number, top_msg_id=topic
            )
        self.assertEqual(replies, expected)

    async def test_which_incoming_packets_establish_a_topic(self):
        root = types.MessageService(
            TOPIC,
            PEER,
            NOW,
            action=types.MessageActionTopicCreate("Topic", 123),
        )
        for update, expected in [
            (types.UpdateNewChannelMessage(root, 1, 1), TOPIC),
            (types.UpdateShort(packet(forum_header()), NOW), TOPIC),
            (types.UpdateNewScheduledMessage(packet(forum_header()).message), TOPIC),
            (
                packet(
                    forum_header(95, reply_to_top_id=TOPIC),
                    kind=types.UpdateEditChannelMessage,
                ),
                TOPIC,
            ),
            (packet(forum_header(95, reply_to_top_id=1)), None),
            (packet(forum_header(1)), None),
            (packet(forum_header(None)), None),
            (packet(forum_header(reply_to_ephemeral=True)), None),
            (packet(forum_header(reply_to_scheduled=True)), None),
            (packet(None), None),
            (packet(types.MessageReplyHeader(reply_to_msg_id=TOPIC)), None),
            (
                packet(
                    types.MessageReplyHeader(reply_to_msg_id=95, reply_to_top_id=TOPIC)
                ),
                None,
            ),
            (packet(forum_header(), peer=types.PeerUser(FORUM.id)), None),
            (packet(forum_header(), peer=types.PeerChat(FORUM.id)), None),
            (packet(forum_header(), saved_peer_id=types.PeerUser(SENDER.id)), None),
            (
                packet(
                    forum_header(
                        95, reply_to_peer_id=types.PeerChannel(OTHER.channel_id)
                    )
                ),
                None,
            ),
            (
                packet(
                    forum_header(
                        95, reply_to_top_id=TOPIC, reply_to_peer_id=types.PeerUser(5)
                    )
                ),
                TOPIC,
            ),
            (types.UpdateChannelTooLong(FORUM.id), None),
        ]:
            with self.subTest(update=str(update)), self.context(update):
                await self.view.send_message(DEST, "probe")
                self.assertEqual(
                    self.session.calls[-1][1].reply_to,
                    types.InputReplyToMessage(expected)
                    if expected is not None
                    else None,
                )

        direct = copy(FORUM)
        direct.forum, direct.monoforum = False, True
        for chats in ([decoded(direct)], {direct.id: decoded(direct)}):
            with EventViews(self.primary, decoded(packet(forum_header())), {}, chats):
                await self.view.send_message(DEST, "channel direct messages")
                self.assertIsNone(self.session.calls[-1][1].reply_to)

        with self.context(
            types.UpdateNewScheduledMessage(packet(forum_header()).message)
        ):
            await self.view.send_message(
                DEST, "delivered message with same ID", reply_to=COMMAND
            )
            self.assertEqual(
                self.session.calls[-1][1].reply_to, types.InputReplyToMessage(COMMAND)
            )

    async def test_raw_reply_precedence_and_identity_on_both_views(self):
        quote = types.InputReplyToMessage(
            COMMAND,
            quote_text="test",
            quote_entities=[types.MessageEntityItalic(0, 4)],
            quote_offset=0,
            todo_item_id=11,
            poll_option=b"a",
        )
        for reply in [
            quote,
            types.InputReplyToMessage(1),
            types.InputReplyToMessage(61),
            types.InputReplyToMessage(COMMAND, top_msg_id=1),
            types.InputReplyToMessage(COMMAND, top_msg_id=74),
            types.InputReplyToMessage(COMMAND, reply_to_peer_id=OTHER),
            types.InputReplyToMessage(
                COMMAND, monoforum_peer_id=types.InputPeerUser(6, 7)
            ),
            types.InputReplyToMonoForum(types.InputPeerUser(6, 7)),
            types.InputReplyToStory(OTHER, 5),
            types.InputReplyToEphemeralMessage(7),
        ]:
            with self.subTest(reply=str(reply)):
                request = functions.messages.SendMessageRequest(
                    DEST,
                    "text",
                    reply_to=reply,
                    random_id=-722,
                    schedule_date=NOW,
                    entities=[types.MessageEntityBold(0, 4)],
                    silent=True,
                    effect=37,
                )
                target = copy(request)
                if reply is quote:
                    target.reply_to = copy(reply)
                    target.reply_to.top_msg_id = TOPIC
                await self.check_raw(request, target)

        for top, reply in [
            (1, None),
            (84, None),
            (None, types.InputReplyToMessage(92)),
        ]:
            request = functions.messages.ForwardMessagesRequest(
                OTHER,
                [101],
                DEST,
                random_id=[918],
                top_msg_id=top,
                reply_to=reply,
            )
            await self.check_raw(request, request)
        for existing in [
            functions.messages.EditMessageRequest(DEST, 982, message="edited"),
            functions.messages.SendScheduledMessagesRequest(DEST, [914, 915]),
        ]:
            await self.check_raw(existing, existing)

    async def check_raw(self, request, expected):
        original = bytes(request)
        native = to_pyrogram(request)
        with self.context():
            for submit, query in [(self.primary.invoke, native), (self.view, request)]:
                await submit(query)
                outgoing, wire, _ = self.session.calls[-1]
                self.assertEqual(outgoing.write(), bytes(expected))
                self.assertEqual(bytes(wire), bytes(expected))
                self.assertEqual(native.write(), original)
                self.assertEqual(bytes(request), original)

    async def test_nested_wrappers_and_forward_destination(self):
        def wrapped(reply_to=None):
            inner = functions.messages.SendMessageRequest(
                DEST,
                "nested",
                random_id=9817,
                reply_to=reply_to,
                background=True,
            )
            return functions.InvokeWithoutUpdatesRequest(
                functions.InvokeAfterMsgRequest(17, inner)
            )

        await self.check_raw(wrapped(), wrapped(types.InputReplyToMessage(TOPIC)))
        for peer, expected in [
            (OTHER, None),
            (types.InputPeerUser(FORUM.id, 77), None),
            (types.InputPeerChat(FORUM.id), None),
            (types.InputPeerChannelFromMessage(DEST, COMMAND, OTHER.channel_id), None),
            (types.InputPeerChannelFromMessage(OTHER, 522, FORUM.id), TOPIC),
        ]:
            request = functions.messages.ForwardMessagesRequest(
                DEST,
                [27, 29],
                peer,
                random_id=[19, 23],
                schedule_date=NOW,
                drop_author=True,
            )
            target = copy(request)
            if expected:
                target.top_msg_id = expected
                target.reply_to = types.InputReplyToMessage(expected)
            await self.check_raw(request, target)

    async def test_startup_wraps_replaced_invoke_and_context_releases_packet(self):
        class WeakPacket(raw.types.UpdateNewChannelMessage):
            pass

        msg = decoded(packet(forum_header())).message
        update = WeakPacket(message=msg, pts=1, pts_count=1)
        reference = weakref.ref(update)
        # The application offline harness replaces primary.invoke before main prepares the loop.
        with patch.object(self.primary, "invoke", self.session.invoke):
            self.prepare_loop(self.primary)
            installed = self.primary.invoke
            self.prepare_loop(self.primary)
            self.assertIs(self.primary.invoke, installed)
            with EventViews(self.primary, update, {}, {}):
                with (
                    self.assertRaises(ValueError),
                    self.context(types.UpdateChannelTooLong(FORUM.id)),
                ):
                    await self.view.send_message(DEST, "unrelated nested update")
                    raise ValueError
                task = asyncio.create_task(
                    self.primary.send_message("@offline_forum", "after exit")
                )
            del update, msg
            gc.collect()
            self.assertIsNone(reference())
            await task
            await self.view.send_message(DEST, "outside")
            self.assertEqual(
                [rpc.reply_to for _, rpc, _ in self.session.calls],
                [None, types.InputReplyToMessage(TOPIC), None],
            )


if __name__ == "__main__":
    unittest.main()
