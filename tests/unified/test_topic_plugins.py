"""Offline layer-233 acceptance for legacy plugins sending into concurrent forum topics."""

import asyncio
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from contextlib import AsyncExitStack
from io import BytesIO
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

if __package__:
    from .offline import DATE, OWNER, PEER, Stream, Telegram
else:
    sys.path.insert(0, str(HERE))
    from offline import DATE, OWNER, PEER, Stream, Telegram

FORUM = -1_000_000_000_901
OTHER = -1_000_000_000_902
PLAIN = -1_000_000_000_903
FIRST, SECOND = 17, 29


class ForumTelegram(Telegram):
    """One Session.send endpoint. Assertions inspect deserialized outbound TL requests."""

    def __init__(self):
        from pyrogram import raw, utils

        super().__init__()
        for chat in (FORUM, OTHER, PLAIN):
            channel = utils.get_raw_peer_id(chat)
            self.chats.append(
                raw.types.Channel(
                    id=channel,
                    access_hash=channel,
                    title=f"Group {channel}",
                    photo=raw.types.ChatPhotoEmpty(),
                    date=DATE,
                    megagroup=True,
                    forum=chat != PLAIN,
                )
            )
        self.edit_arrivals = asyncio.Queue()
        self.resume_edits = asyncio.Event()
        self.message_ids = {}

    def command(self, number, text, chat, *, parent, top=None, forum=True):
        from pyrogram import raw, utils

        message = raw.types.Message(
            id=number,
            message=text,
            date=DATE,
            out=True,
            from_id=raw.types.PeerUser(user_id=OWNER),
            peer_id=raw.types.PeerChannel(channel_id=utils.get_raw_peer_id(chat)),
            reply_to=raw.types.MessageReplyHeader(
                forum_topic=forum,
                reply_to_msg_id=parent,
                reply_to_top_id=top,
            ),
        )
        return raw.types.UpdateNewChannelMessage(
            message=message, pts=number, pts_count=1
        )

    async def send(self, data, **kwargs):
        from pyrogram import raw

        query = raw.core.TLObject.read(BytesIO(data.write()))
        rpc = raw.functions.messages
        if not isinstance(
            query,
            (rpc.SendMessage, rpc.EditMessage, rpc.SendMedia, rpc.ForwardMessages),
        ):
            return await super().invoke(query)

        self.sent.append(query)
        sequence = 10_000 + len(self.sent)
        edit = isinstance(query, rpc.EditMessage)
        forward = isinstance(query, rpc.ForwardMessages)
        destination = query.to_peer if forward else query.peer
        if edit and not self.resume_edits.is_set():
            self.edit_arrivals.put_nowait(query.id)
            await self.resume_edits.wait()

        if isinstance(destination, raw.types.InputPeerChannel):
            peer = raw.types.PeerChannel(channel_id=destination.channel_id)
            kind = (
                raw.types.UpdateEditChannelMessage
                if edit
                else raw.types.UpdateNewChannelMessage
            )
        else:
            peer = raw.types.PeerUser(user_id=destination.user_id)
            kind = raw.types.UpdateEditMessage if edit else raw.types.UpdateNewMessage
        number = query.id if edit else sequence
        message = self.message(
            number, "forward" if forward else query.message, OWNER, peer
        ).message
        if isinstance(query, rpc.SendMedia):
            message.media = raw.types.MessageMediaPhoto(
                photo=raw.types.PhotoEmpty(id=number)
            )
        updates = [kind(message=message, pts=sequence, pts_count=1)]
        if not edit:
            random_id = query.random_id[0] if forward else query.random_id
            self.message_ids[random_id] = number
            updates.insert(0, raw.types.UpdateMessageID(id=number, random_id=random_id))
        return self.envelope(updates, sequence)


async def enqueue(stream, updates):
    """Retain receipts from the actual worker, including its observed C++ Router.match."""
    packet = stream.telegram.envelope(updates, updates[-1].pts)
    receipts = []
    for update in packet.updates:
        receipt = asyncio.get_running_loop().create_future()
        stream.pending[update.message.id] = receipt, update
        receipts.append(receipt)
    await stream.primary.handle_updates(packet)
    return asyncio.gather(*receipts)


def install_explicit_controls(primary, view):
    """Keep explicit SDK destinations out of both legacy plugin fixtures."""
    from pyrogram import filters
    from telethon import events

    @primary.on_message(filters.regex(r"^pyro override (\d+)$"), group=-100)
    async def override_pyro(client, message):
        target = int(message.matches[0][1])
        await client.send_message(
            message.chat.id, f"override {message.id}", message_thread_id=target
        )
        await message.forward(message.chat.id, message_thread_id=target)

    @view.on(events.NewMessage(pattern=r"^modify override (\d+)$"))
    async def override_modify(event):
        target = int(event.pattern_match[1])
        # Telethon targets a topic root with reply_to on sends and top_msg_id on forwards.
        await view.send_message(event.chat_id, f"override {event.id}", reply_to=target)
        await event.forward_to(event.chat_id, top_msg_id=target)


class TopicPluginTests(unittest.TestCase):
    def test_both_sdks_in_two_topics_on_one_account(self):
        with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
            from compare import child_environment

        with tempfile.TemporaryDirectory(prefix="pagermaid-topics-") as temp:
            stage = Path(temp).resolve()
            (stage / "data").mkdir()
            shutil.copyfile(ROOT / "config.gen.yml", stage / "data/config.yml")
            shutil.copytree(ROOT / "languages/built-in", stage / "languages/built-in")
            plugins = stage / "plugins"
            plugins.mkdir()
            (plugins / "__init__.py").touch()
            for name in ("topic_pyro.py", "topic_modify.py"):
                shutil.copyfile(HERE / "fixtures" / name, plugins / name)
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
                cwd=stage,
                env=child_environment(stage),
                capture_output=True,
                encoding="utf-8",
                errors="replace",
                check=False,
                timeout=120,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            print(result.stdout.strip(), flush=True)

    async def instance(self):
        self.assertTrue(sys.flags.isolated)
        self.assertEqual(Path.cwd(), Path(os.environ["TMPDIR"]))
        sys.path[:0] = [str(Path.cwd()), str(ROOT)]
        network = []

        def block_network(event, args):
            if event in {
                "socket.connect",
                "socket.bind",
                "socket.sendto",
                "socket.sendmsg",
                "socket.getaddrinfo",
            }:
                network.append(event)
                raise AssertionError(f"Unexpected network I/O: {event}")

        sys.addaudithook(block_network)
        async with AsyncExitStack() as stack:
            stack.enter_context(patch("socket.has_ipv6", False))
            import _pagermaid_native as native
            from pyrogram import raw
            from pyrogram.session import Session
            from telethon.tl.alltlobjects import LAYER

            from pagermaid import services
            from pagermaid._runtime_backend import current_user, prepare_loop
            from pagermaid.common.reload import load_all
            from pagermaid_compat import dispatcher
            from pagermaid_compat.transport import get_client

            self.assertEqual((raw.all.layer, LAYER), (233, 233))
            primary = services.bot
            prepare_loop(primary)
            primary.workers = 4
            # The incoming reply header supplies the thread ID even on a cold topic cache.
            primary.fetch_replies = primary.fetch_topics = False
            stack.callback(primary.executor.shutdown)
            stack.callback(services.sqlite.close)
            stack.push_async_callback(services.client.aclose)
            await primary.storage.open()
            stack.push_async_callback(primary.storage.close)
            key = bytes(range(256))
            await primary.storage.auth_key(key)
            await primary.storage.is_bot(False)
            wire = ForumTelegram()
            session = primary.session = Session(
                primary, 2, "127.0.0.1", 443, key, False
            )
            stack.enter_context(patch.object(session, "send", wire.send))
            session.is_started.set()
            primary.is_connected = True
            dispatcher.install(primary)
            await primary.dispatcher.start()
            stack.push_async_callback(primary.dispatcher.stop)
            primary.me = await current_user(primary)
            services.scheduler.start(paused=True)
            stack.callback(services.scheduler.shutdown, wait=False)
            await load_all()

            view = get_client(primary)
            pyro = sys.modules["plugins.topic_pyro"]
            modify = sys.modules["plugins.topic_modify"]
            self.assertIs(pyro.bot, primary)
            self.assertIs(modify.bot, view)
            self.assertIs(view._sender.endpoint, primary)
            self.assertIsNone(view.session.auth_key)
            self.assertEqual(primary.me.id, (await view.get_me()).id)
            self.assertEqual(primary.me.id, OWNER)
            self.assertEqual(len(list(Path.cwd().rglob("*.session"))), 1)
            install_explicit_controls(primary, view)
            stream = Stream(primary, wire, native, dispatcher.dispatch_packet)
            stack.enter_context(
                patch.object(dispatcher, "dispatch_packet", stream.observed)
            )
            await self.exercise(stream, view, pyro, modify)
            self.assertIs(primary.session, session)
            self.assertFalse(network, network)
            self.assertFalse(wire.unexpected, wire.unexpected)
            print(
                f"TL 233: {len(stream.calls)} updates through Router.match, "
                f"{len(wire.sent)} outgoing RPCs on one Session, zero network connects. "
                f"Both SDKs overlapped in topics {FIRST} and {SECOND}."
            )

    async def exercise(self, stream, view, pyro, modify):
        wire = stream.telegram
        # Both SDKs see both possible topic headers. The nested reply's immediate
        # parent (116) is deliberately different from the topic root (29).
        concurrent = [
            wire.command(501, ",pyrotopic", FORUM, parent=FIRST),
            wire.command(502, "-modifytopic", FORUM, parent=116, top=SECOND),
            wire.command(503, ",pyrotopic", FORUM, parent=116, top=SECOND),
            wire.command(504, "-modifytopic", FORUM, parent=FIRST),
        ]
        complete = await enqueue(stream, concurrent)
        try:
            arrivals = await asyncio.wait_for(
                asyncio.gather(*(wire.edit_arrivals.get() for _ in concurrent)), 10
            )
            self.assertCountEqual(arrivals, [501, 502, 503, 504])
            self.assertFalse(complete.done())
        finally:
            wire.resume_edits.set()
        await asyncio.wait_for(complete, 10)

        controls = {
            507: ("pyro", SECOND),
            508: ("modify", SECOND),
            509: ("pyro", 1),
            510: ("modify", 1),
        }
        extra = [
            wire.command(505, ",pyrotopic", PLAIN, parent=77, forum=False),
            wire.command(506, "-modifytopic", PLAIN, parent=77, top=41, forum=False),
        ]
        extra.extend(
            wire.command(number, f"{sdk} override {target}", FORUM, parent=FIRST)
            for number, (sdk, target) in controls.items()
        )
        await asyncio.wait_for(await enqueue(stream, extra), 10)
        self.assertEqual(stream.calls, Counter(range(501, 511)))
        # The originating callbacks and dispatch packets have all finished. Release
        # their child tasks only after several unrelated packets crossed the worker.
        self.assertEqual((len(pyro.followups), len(modify.followups)), (3, 3))
        self.assertTrue(
            all(not task.done() for task in pyro.followups + modify.followups)
        )
        pyro.release_followups.set()
        modify.release_followups.set()
        await asyncio.wait_for(asyncio.gather(*pyro.followups, *modify.followups), 10)
        await stream.primary.send_message(FORUM, "outside pyro")
        await view.send_message(FORUM, "outside modify")
        self.check_requests(wire, controls)

    def check_requests(self, wire, controls):
        from pyrogram import raw, utils

        rpc = raw.functions.messages
        messages, forwards = {}, {}
        for query in wire.sent:
            if isinstance(query, rpc.ForwardMessages):
                (number,) = query.id
                self.assertNotIn(number, forwards)
                forwards[number] = query
            else:
                self.assertNotIn(query.message, messages)
                messages[query.message] = query

        def take(text, kind, chat):
            query = messages.pop(text)
            self.assertIsInstance(query, kind, text)
            self.assertEqual(utils.get_peer_id(query.peer), chat, text)
            return query

        def reply(query, parent, topic):
            if parent is None:
                self.assertIsNone(query.reply_to, str(query))
            else:
                self.assertIsInstance(
                    query.reply_to, raw.types.InputReplyToMessage, str(query)
                )
                self.assertEqual(query.reply_to.reply_to_msg_id, parent, str(query))
                self.assertIn(query.reply_to.top_msg_id, (None, topic), str(query))

        def forward(number, source, destination, topic):
            query = forwards.pop(number)
            self.assertEqual(utils.get_peer_id(query.from_peer), source)
            self.assertEqual(utils.get_peer_id(query.to_peer), destination)
            self.assertEqual(query.top_msg_id, topic, str(query))
            if query.reply_to is not None:
                reply(query, topic, topic)

        for number, topic in [
            (501, FIRST),
            (502, SECOND),
            (503, SECOND),
            (504, FIRST),
            (505, None),
            (506, None),
        ]:
            chat = FORUM if topic else PLAIN
            edit = take(f"edit {number}", rpc.EditMessage, chat)
            self.assertEqual(edit.id, number)
            reply(take(f"send {number}", rpc.SendMessage, chat), topic, topic)
            reply(take(f"reply {number}", rpc.SendMessage, chat), number, topic)
            media = take(f"media {number}", rpc.SendMedia, chat)
            self.assertIsInstance(media.media, raw.types.InputMediaPhotoExternal)
            reply(media, topic, topic)
            private = take(f"private {number}", rpc.SendMessage, PEER)
            reply(private, None, None)
            forward(wire.message_ids[private.random_id], PEER, chat, topic)
            forward(number, chat, OTHER, None)
            reply(take(f"other {number}", rpc.SendMessage, OTHER), None, None)
            reply(take(f"later {number}", rpc.SendMessage, chat), topic, topic)
        for number, (_, target) in controls.items():
            reply(take(f"override {number}", rpc.SendMessage, FORUM), target, target)
            forward(number, FORUM, FORUM, target)
        for sdk in ("pyro", "modify"):
            reply(take(f"outside {sdk}", rpc.SendMessage, FORUM), None, None)
        self.assertEqual((messages, forwards), ({}, {}))


if __name__ == "__main__":
    if "--instance" in sys.argv:
        asyncio.run(TopicPluginTests().instance())
    else:
        unittest.main()
