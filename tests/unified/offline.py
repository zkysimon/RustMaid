"""Drive the production worker with decoded Pyrogram updates and offline MTProto replies."""

import asyncio
import os
import sys
from collections import Counter
from contextlib import AsyncExitStack, asynccontextmanager
from functools import wraps
from importlib import import_module
from importlib.machinery import EXTENSION_SUFFIXES
from io import BytesIO
from pathlib import Path
from unittest.mock import patch

OWNER = 101
PEER = 202
STRANGER = 303
GROUP = 404
DATE = 1_700_000_000


class Telegram:
    """Only the primary client's RPC boundary is replaced. SDK parsing stays live."""

    def __init__(self):
        from pyrogram import raw

        self.users = [
            raw.types.User(id=i, first_name=name, access_hash=i, is_self=i == OWNER)
            for i, name in [(OWNER, "Owner"), (PEER, "Guest"), (STRANGER, "Stranger")]
        ]
        self.users[0].premium = True
        self.users[0].emoji_status = raw.types.EmojiStatus(document_id=17)
        self.status_reads = 0
        self.chats = [
            raw.types.Chat(
                id=GROUP,
                title="Test group",
                photo=raw.types.ChatPhotoEmpty(),
                participants_count=3,
                date=DATE,
                version=1,
            )
        ]
        self.sent = []
        self.unexpected = []

    def message(self, number, text, sender, peer, *, edited=False):
        from pyrogram import raw

        message = raw.types.Message(
            id=number,
            message=text,
            date=DATE,
            out=sender == OWNER,
            from_id=raw.types.PeerUser(user_id=sender),
            peer_id=peer,
        )
        kind = raw.types.UpdateEditMessage if edited else raw.types.UpdateNewMessage
        return kind(message=message, pts=number, pts_count=1)

    def envelope(self, updates, seq):
        from pyrogram import raw

        packet = raw.types.Updates(
            updates=updates, users=self.users, chats=self.chats, date=DATE, seq=seq
        )
        # Pass objects as the real TL decoder produces them, including optional fields.
        return raw.core.TLObject.read(BytesIO(packet.write()))

    async def invoke(self, query, *args, **kwargs):
        from pyrogram import raw

        if isinstance(query, raw.functions.users.GetFullUser) and isinstance(
            query.id, raw.types.InputUserSelf
        ):
            return raw.types.users.UserFull(
                full_user=raw.types.UserFull(
                    id=OWNER,
                    settings=raw.types.PeerSettings(),
                    notify_settings=raw.types.PeerNotifySettings(),
                    common_chats_count=0,
                ),
                users=[self.users[0]],
                chats=[],
            )

        if isinstance(
            query,
            (raw.functions.messages.EditMessage, raw.functions.messages.SendMessage),
        ):
            self.sent.append(query)
            edited = isinstance(query, raw.functions.messages.EditMessage)
            number = query.id if edited else 10000 + len(self.sent)
            if isinstance(query.peer, raw.types.InputPeerChat):
                peer = raw.types.PeerChat(chat_id=query.peer.chat_id)
            else:
                peer = raw.types.PeerUser(user_id=query.peer.user_id)
            result = [self.message(number, query.message, OWNER, peer, edited=edited)]
            if not edited:
                result.insert(
                    0, raw.types.UpdateMessageID(id=number, random_id=query.random_id)
                )
            return self.envelope(result, number)

        if (
            isinstance(query, raw.functions.users.GetUsers)
            and len(query.id) == 1
            and isinstance(query.id[0], raw.types.InputUserSelf)
        ):
            self.status_reads += 1
            return [self.users[0]]

        self.unexpected.append(type(query).__name__)
        raise AssertionError(
            f"Unexpected offline MTProto request: {type(query).__name__}"
        )


class Stream:
    """Wait for completion of each actual dispatch, including rejected packets."""

    def __init__(self, primary, telegram, native, dispatch):
        self.primary = primary
        self.telegram = telegram
        self.native = native
        self.dispatch = dispatch
        self.next_id = 0
        self.calls = Counter()
        self.pending = {}

    async def observed(self, primary, update, users, chats):
        number = update.message.id
        self.calls[number] += 1
        future, original = self.pending[number]
        matches = []

        def profile(frame, event, method):
            if (
                event == "c_call"
                and getattr(method, "__name__", None) == "match"
                and isinstance(getattr(method, "__self__", None), self.native.Router)
            ):
                matches.append(method.__self__)
                sys.setprofile(previous)

        previous = sys.getprofile()
        sys.setprofile(profile)
        try:
            assert primary is self.primary and update is original
            assert set(users) == {OWNER, PEER, STRANGER} and GROUP in chats
            result = await self.dispatch(primary, update, users, chats)
            assert matches, f"Packet {number} never called the compiled Router.match"
        except BaseException as exc:
            if not future.done():
                future.set_exception(exc)
            raise
        else:
            if not future.done():
                future.set_result(None)
            return result
        finally:
            sys.setprofile(previous)

    async def send(self, text, *, sender=OWNER, chat=None, edited=False):
        from pyrogram import raw

        self.next_id += 1
        number = self.next_id
        if chat is None:
            chat = PEER if sender == OWNER else sender
        peer = (
            raw.types.PeerChat(chat_id=-chat)
            if chat < 0
            else raw.types.PeerUser(user_id=chat)
        )
        update = self.telegram.message(number, text, sender, peer, edited=edited)
        packet = self.telegram.envelope([update], number)
        future = asyncio.get_running_loop().create_future()
        self.pending[number] = future, packet.updates[0]
        offset = len(self.telegram.sent)
        await self.primary.handle_updates(packet)
        try:
            await asyncio.wait_for(future, 10)
        except asyncio.TimeoutError as exc:
            raise AssertionError(
                f"Production worker did not finish dispatch_packet for {text!r}"
            ) from exc
        return self.telegram.sent[offset:]


@asynccontextmanager
async def product(root, *, telegram_factory=Telegram):
    # Import product code from the canonical tree and discover only the staged plugins.
    directory = Path.cwd()
    assert directory != root and directory == Path(os.environ["TMPDIR"])
    sys.path[:0] = [str(directory), str(root)]
    blocked = []

    def offline(event, args):
        # The Sentry built-in may read the local release id in a Git checkout.
        if event == "subprocess.Popen" and args[1] in (
            ["git", "rev-parse", "HEAD"],
            "git rev-parse HEAD",
        ):
            return
        if event in {
            "socket.connect",
            "socket.bind",
            "socket.sendto",
            "socket.sendmsg",
            "socket.getaddrinfo",
            "socket.gethostbyname",
            "socket.gethostbyaddr",
            "os.system",
            "os.exec",
            "os.posix_spawn",
            "subprocess.Popen",
        }:
            blocked.append(event)
            raise AssertionError(f"Unexpected external I/O: {event}")

    # Linux can run ldconfig while importing Telethon. Cache its local result first.
    sys.path.insert(0, str(root / "tests" / "compat"))
    from system_libraries import native_library_fixture

    async with AsyncExitStack() as stack:
        stack.enter_context(native_library_fixture("modify"))
        stack.enter_context(patch("socket.has_ipv6", False))
        sys.addaudithook(offline)

        import _pagermaid_native as native
        import pyrogram
        from telethon.client.telegrambaseclient import TelegramBaseClient
        from telethon.sessions import MemorySession

        assert any(native.__file__.endswith(suffix) for suffix in EXTENSION_SUFFIXES), (
            native.__file__
        )

        def constructors(cls):
            created = []
            original = cls.__init__

            @wraps(original)
            def tracked(instance, *args, **kwargs):
                created.append(instance)
                original(instance, *args, **kwargs)

            stack.enter_context(patch.object(cls, "__init__", tracked))
            return created

        creations = constructors(pyrogram.Client)
        telethon_clients = constructors(TelegramBaseClient)
        sessions = constructors(MemorySession)
        from telethon.network import MTProtoSender

        forbidden = []
        for cls, method in [
            (TelegramBaseClient, "connect"),
            (MTProtoSender, "connect"),
            (pyrogram.Client, "connect"),
        ]:
            forbidden.append(
                stack.enter_context(
                    patch.object(
                        cls,
                        method,
                        side_effect=AssertionError(
                            f"Unexpected {cls.__name__}.{method}"
                        ),
                    )
                )
            )

        from pagermaid import _runtime_backend, services
        from pagermaid.config import Config

        primary = services.bot
        assert creations == [primary] and isinstance(primary, pyrogram.Client)
        assert not (
            Config.STRING_SESSION
            or Config.ERROR_REPORT
            or Config.ALLOW_ANALYTIC
            or Config.WEB_ENABLE
        )
        stack.callback(primary.executor.shutdown)
        stack.callback(services.sqlite.close)
        stack.push_async_callback(services.client.aclose)
        await primary.storage.open()
        stack.push_async_callback(primary.storage.close)
        key = bytes(range(256))
        existing = await primary.storage.auth_key()
        if existing:
            assert existing == key and await primary.storage.user_id() == OWNER
        else:
            # Model the session metadata normally written on first login. A fresh
            # interpreter must be able to validate and reopen this same session.
            await primary.storage.api_id(Config.API_ID)
            await primary.storage.dc_id(2)
            await primary.storage.server_address("127.0.0.1")
            await primary.storage.port(443)
            await primary.storage.test_mode(False)
            await primary.storage.is_bot(False)
            await primary.storage.date(DATE)
            await primary.storage.auth_key(key)
        telegram = telegram_factory()
        stack.enter_context(patch.object(primary, "invoke", telegram.invoke))
        primary.workers = 1
        primary.skip_updates = True
        services.scheduler.start(paused=True)

        # Run the production entry point on this event loop. Only login, disconnect
        # and network RPCs are offline. main() installs the worker before login and
        # console_bot() loads plugins after resolving the account through the SDK.
        with patch.object(_runtime_backend, "run") as launcher:
            app = import_module("pagermaid.__main__")
        launcher.assert_called_once()
        client, main = launcher.call_args.args
        assert client is primary

        async def login(client):
            assert client is primary
            client.is_connected = True
            await client.dispatcher.start()

        async def stop():
            await primary.dispatcher.stop()
            primary.is_connected = False

        ready = asyncio.Event()
        original_idle = app.idle

        async def idle(shutdown_event):
            ready.set()
            await original_idle(shutdown_event)

        stack.enter_context(patch.object(app, "start_client", login))
        stack.enter_context(patch.object(primary, "stop", stop))
        stack.enter_context(patch.object(app, "idle", idle))
        running = asyncio.create_task(main)
        startup = asyncio.create_task(ready.wait())
        try:
            done, _ = await asyncio.wait(
                {running, startup}, timeout=40, return_when=asyncio.FIRST_COMPLETED
            )
            if running in done:
                await running
                raise AssertionError("Application stopped before reaching idle")
            assert startup in done, "Application did not finish normal startup"
            assert primary.me.id == OWNER and await primary.storage.user_id() == OWNER

            from pagermaid_compat import dispatcher
            from pagermaid_compat.transport import get_client

            stream = Stream(primary, telegram, native, dispatcher.dispatch_packet)
            stack.enter_context(
                patch.object(dispatcher, "dispatch_packet", stream.observed)
            )
            view = get_client(primary)
            yield stream, view, services
        finally:
            startup.cancel()
            await asyncio.gather(startup, return_exceptions=True)
            app.web.stop()
            await asyncio.wait_for(running, 10)
        assert creations == [primary], f"Constructed {len(creations)} Pyrogram clients"
        # Looking up the borrowed view after intentional shutdown must remain
        # passive. Explicit connect() is a management request on this primary and
        # is exercised with an offline transport in test_transport.
        assert get_client(primary) is view
        assert not primary.is_connected and not view.is_connected()
        for operation in forbidden:
            operation.assert_not_called()
        assert (
            all(client is view for client in telethon_clients)
            and len(telethon_clients) <= 1
        )
        if sessions:
            # The native Telethon helpers may cache entities on the view. That cache
            # must never have its own auth key, persistent file or network sender.
            assert len(sessions) == 1 and sessions[0] is view.session
            assert type(view.session) is MemorySession and not view.session.auth_key
            assert not isinstance(view._sender, MTProtoSender)
        assert len(list(directory.rglob("*.session"))) == 1
        assert stream.calls == Counter(range(1, stream.next_id + 1)), stream.calls
        assert not telegram.unexpected, telegram.unexpected
        assert not blocked, blocked
        print(
            f"{stream.next_id} raw updates completed through the production worker and Router.match. "
            f"{len(telegram.sent)} outbound edit/send RPCs intercepted on the primary. "
            f"{len(creations)} Pyrogram client, {len(sessions)} keyless Telethon metadata cache(s), "
            "one persistent session file, zero network connects."
        )
