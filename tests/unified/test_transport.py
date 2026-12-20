"""Offline integration tests with both layer-233 SDKs and Pyrogram's real client."""

import asyncio
import hashlib
import inspect
import tempfile
import unittest
from contextlib import ExitStack
from datetime import datetime, timezone
from io import BytesIO
from pathlib import Path
from threading import Event, current_thread
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

import pyrogram
from pyrogram import raw
from pyrogram.crypto import aes
from pyrogram.raw import core
from pyrogram.raw.all import layer
from telethon import TelegramClient, errors, events, functions, types
from telethon.extensions import BinaryReader
from telethon.sessions import MemorySession
from telethon.tl.alltlobjects import LAYER

from pagermaid_compat.transport import (
    convert_hook_message,
    get_client,
    prepare_events,
    to_pyrogram,
    to_telethon,
)

NOW = datetime(2025, 1, 2, tzinfo=timezone.utc)
OWNER = types.User(100, is_self=True, access_hash=500, first_name="Owner")
SENDER = types.User(200, access_hash=600, username="sample_user", first_name="Sender")
GROUP = types.ChatEmpty(300)


def decoded(obj):
    """Exactly the objects that Kurigram's generated reader gives its dispatcher."""
    return core.TLObject.read(BytesIO(bytes(obj)))


def message(number, text, **fields):
    return types.Message(
        number, types.PeerChat(GROUP.id), NOW, text,
        from_id=types.PeerUser(SENDER.id), **fields,
    )


class OfflineSession:
    server_address = "offline.invalid"
    port = 443

    def __init__(self, dc_id):
        self.dc_id = dc_id
        self.calls = []
        self.respond = None
        self.stops = 0

    async def stop(self):
        self.stops += 1

    async def invoke(self, query, **options):
        wire = query.write()
        with BinaryReader(wire) as reader:
            request = reader.tgread_object()
            if reader.tell_position() != len(wire):
                raise AssertionError("Trailing bytes in an outgoing request")
        self.calls.append((query, request, options))
        if isinstance(request, functions.updates.GetStateRequest):
            return decoded(types.updates.State(1, 0, NOW, 1, 0))
        if self.respond is None:
            raise AssertionError(f"Unexpected RPC {type(request).__name__}")
        result = self.respond(request)
        if inspect.isawaitable(result):
            result = await result
        if isinstance(result, raw.types.RpcError):
            pyrogram.errors.RPCError.raise_it(result, type(query))
        if isinstance(result, bool):
            return core.TLObject.read(BytesIO(core.Bool(result)))
        return decoded(result)  # raw wire fixtures, vector or generated object


class TransportTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.assertEqual((layer, LAYER), (233, 233))
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch(
            "telethon.network.MTProtoSender.connect",
            side_effect=AssertionError("Telethon attempted to connect"),
        ))
        stack.enter_context(patch(
            "pyrogram.session.Session.start",
            side_effect=AssertionError("Attempted a network connection in an offline test"),
        ))
        self.primary = pyrogram.Client(
            "test", api_id=123, api_hash="test", in_memory=True, workdir=self.temp.name
        )
        await self.primary.storage.open()
        self.addAsyncCleanup(self.primary.storage.close)
        self.session = OfflineSession(2)
        await self.primary.storage.dc_id(2)
        self.primary.session = self.session
        self.client = get_client(self.primary)  # construct during startup, before login
        self.primary.is_connected = True
        self.primary.me = pyrogram.types.User(
            id=OWNER.id, is_self=True, first_name=OWNER.first_name,
            raw=decoded(OWNER), client=self.primary,
        )
        self.addAsyncCleanup(self._release_test_workers)

    async def _release_test_workers(self):
        # This IsolatedAsyncioTestCase owns its loop. A failed handler may be
        # blocked on a thread-safe future submitted to it. Cancel remaining
        # work and keep the loop alive while those threads return and join.
        await asyncio.sleep(0)
        tasks = asyncio.all_tasks() - {asyncio.current_task()}
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.wait(tasks, timeout=2)
        await asyncio.to_thread(self.primary.executor.shutdown, cancel_futures=True)

    async def test_singleton_lifecycle_and_primary_identity(self):
        self.assertIsInstance(self.client, TelegramClient)
        self.assertIsInstance(self.client.session, MemorySession)
        self.assertIsNone(self.client.session.auth_key)
        self.assertIs(self.client, get_client(self.primary))
        self.assertIs(self.client, get_client(self.client))
        self.assertIs(self.client, await self.client.start())
        self.assertTrue(await self.client.is_user_authorized())
        self.assertIsInstance(self.client.me, types.User)
        self.assertEqual(self.client._self_id, OWNER.id)
        self.assertEqual((await self.client.get_me()).first_name, "Owner")
        self.assertEqual(await self.client.get_me(True), types.InputPeerUser(100, 500))
        self.assertEqual(self.client.session.dc_id, 2)
        self.assertIs(await self.client._borrow_exported_sender(2), self.client._sender)
        self.assertIsNone(await self.client.disconnect())
        self.assertFalse(self.primary.is_connected)
        self.assertEqual(self.session.stops, 1)
        self.assertEqual([type(q) for q, *_ in self.session.calls], [raw.functions.updates.GetState])
        self.assertFalse(list(Path(self.temp.name).glob("*.session*")))
        self.assertIsNone(await self.client.disconnect())

    async def test_nested_borrowed_views_never_stop_other_plugins(self):
        async with self.client as outer:
            self.assertIs(outer, self.client)
            workers = list(self.primary.dispatcher.handler_worker_tasks)
            async with get_client(self.primary) as inner:
                self.assertIs(inner, outer)
            self.assertTrue(self.primary.is_connected)
            with self.assertRaisesRegex(LookupError, "fixture"):
                async with outer:
                    raise LookupError("fixture")
            self.assertEqual((await outer.get_me()).id, OWNER.id)
        self.assertTrue(self.primary.is_initialized)
        self.assertEqual(self.primary.dispatcher.handler_worker_tasks, workers)
        self.assertEqual(self.session.stops, 0)
        self.assertIs(get_client(self.primary), outer)
        self.assertIsNone(await self.client.disconnect())
        self.assertEqual(self.session.stops, 1)

    async def test_intentional_stop_drains_monitor_and_restart_rearms_it(self):
        from pagermaid_compat import connection_health, watchdog
        from pagermaid_compat.health import RuntimeHealth
        from pagermaid_compat.health_settings import DEFAULTS

        runtime = RuntimeHealth()
        stop_app = asyncio.Event()
        runtime.attach(self.primary, stop_app)
        probe = asyncio.Event()
        drained = asyncio.Event()
        async def pending_probe(query, timeout):
            probe.set()
            try:
                await asyncio.Event().wait()
            finally:
                drained.set()
        self.session.send = pending_probe
        self.session.is_started = asyncio.Event()
        self.session.is_started.set()
        config = SimpleNamespace(HEALTH=DEFAULTS | {
            "probe_interval": 0.01, "probe_timeout": 2, "watchdog_timeout": 0,
        })
        with ExitStack() as stack:
            stack.enter_context(patch("pagermaid_compat._lifecycle.health", runtime))
            stack.enter_context(patch.dict("sys.modules", {
                "pagermaid.config": SimpleNamespace(Config=config),
                "pagermaid.utils": SimpleNamespace(logs=Mock()),
            }))
            stack.enter_context(patch.object(watchdog, "arm"))
            stack.enter_context(patch.object(watchdog, "disarm"))
            restart = stack.enter_context(patch.object(watchdog, "restart"))
            try:
                await self.client.start()
                original = runtime.connection_task
                await asyncio.wait_for(probe.wait(), 2)
                async with self.client:  # noqa: SIM117 - exercise nested plugin scopes
                    async with self.client:
                        self.assertIs(runtime.connection_task, original)
                self.assertTrue(runtime.armed)
                await self.client.disconnect()
                self.assertTrue(drained.is_set())
                self.assertTrue(original.done())
                self.assertFalse(runtime.armed)
                self.assertIsNone(runtime.connection_task)
                self.assertFalse(connection_health.owns_operations(self.primary))
                self.assertFalse(stop_app.is_set())

                async def connected():
                    await self.primary.storage.open()
                    self.primary.session = self.session
                    self.primary.is_connected = True
                    return True
                self.session.respond = lambda _: types.users.UserFull(
                    full_user=types.UserFull(OWNER.id, settings=types.PeerSettings(),
                                            notify_settings=types.PeerNotifySettings(), common_chats_count=0),
                    chats=[], users=[OWNER],
                )
                with patch.object(self.primary, "connect", connected):
                    await self.client.start()
                self.assertTrue(runtime.armed)
                self.assertIsNot(runtime.connection_task, original)
                self.session.respond = lambda _: raw.types.RpcError(error_code=400, error_message="PHONE_CODE_INVALID")
                self.assertFalse(await self.client.log_out())
                self.assertTrue(runtime.armed)
                self.assertTrue(self.primary.is_connected)
                self.session.respond = lambda _: types.auth.LoggedOut()
                self.assertTrue(await self.client.log_out())
                self.assertFalse(runtime.armed)
                self.assertIsNone(runtime.connection_task)
                self.assertFalse(stop_app.is_set())
                restart.assert_not_called()
            finally:
                await runtime.close()

    async def test_managed_lifecycle_has_native_binding(self):
        for name in ("start", "disconnect", "sign_in", "sign_up", "qr_login",
                     "send_code_request", "log_out", "set_proxy"):
            with self.subTest(name=name):
                reference = getattr(TelegramClient, name)
                actual = getattr(type(self.client), name)
                self.assertEqual(inspect.signature(reference), inspect.signature(actual))
                self.assertEqual(inspect.iscoroutinefunction(reference), inspect.iscoroutinefunction(actual))
        with self.assertRaises(TypeError):
            self.client.start("one", None, "unexpected")
        with self.assertRaisesRegex(ValueError, "Third-party"):
            await self.client.sign_up("unused", "Example", phone="000000")
        self.assertFalse(self.session.calls)

    async def test_start_discovers_existing_authorization_and_preserves_account(self):
        self.primary.me = None
        self.session.respond = lambda _: types.users.UserFull(
            full_user=types.UserFull(id=OWNER.id, settings=types.PeerSettings(),
                                     notify_settings=types.PeerNotifySettings(), common_chats_count=0),
            chats=[], users=[OWNER],
        )
        def no_prompt():
            self.fail("An authorized primary requested a credential")
        self.assertIs(await self.client.start(phone=no_prompt, password=no_prompt, code_callback=no_prompt), self.client)
        self.assertEqual(self.primary.me.id, OWNER.id)
        self.assertEqual(await self.primary.storage.user_id(), OWNER.id)
        self.assertTrue(self.primary.is_initialized)
        with self.assertWarns(UserWarning):
            self.assertIs(await self.client.start(bot_token="999:fixture"), self.client)
        self.assertEqual((await self.client.sign_in(bot_token="999:fixture")).id, OWNER.id)
        with self.assertRaises(ValueError):
            await self.client.qr_login()
        with self.assertRaises(ValueError):
            await self.client.send_code_request("0000999")
        self.assertEqual([type(q) for q, *_ in self.session.calls], [
            raw.functions.users.GetFullUser, raw.functions.updates.GetState,
        ])
        await self.client.disconnect()

    async def test_login_requires_code_and_server_accepted_2fa(self):
        self.primary.me = None
        checked = []
        def respond(q):
            if isinstance(q, functions.users.GetFullUserRequest):
                return raw.types.RpcError(error_code=401, error_message="AUTH_KEY_UNREGISTERED")
            if isinstance(q, functions.auth.SendCodeRequest):
                self.assertEqual((q.api_id, q.api_hash), (self.primary.api_id, self.primary.api_hash))
                return types.auth.SentCode(types.auth.SentCodeTypeApp(5), "fixture-first")
            if isinstance(q, functions.auth.ResendCodeRequest):
                self.assertEqual(q.phone_code_hash, "fixture-first")
                return types.auth.SentCode(types.auth.SentCodeTypeApp(5), "fixture-second")
            if isinstance(q, functions.auth.SignInRequest):
                self.assertEqual(q.phone_code_hash, "fixture-second")
                if q.phone_code == "00000":
                    return raw.types.RpcError(error_code=400, error_message="PHONE_CODE_INVALID")
                return raw.types.RpcError(error_code=401, error_message="SESSION_PASSWORD_NEEDED")
            if isinstance(q, functions.account.GetPasswordRequest):
                return types.account.Password(
                    types.PasswordKdfAlgoUnknown(), types.SecurePasswordKdfAlgoUnknown(), b"fixture"
                )
            self.assertIsInstance(q, functions.auth.CheckPasswordRequest)
            checked.append(q.password.srp_id)
            if len(checked) == 1:
                return raw.types.RpcError(error_code=400, error_message="PASSWORD_HASH_INVALID")
            return types.auth.Authorization(OWNER)

        self.session.respond = respond
        sent = await self.client.sign_in("15550000000")
        self.assertIsInstance(sent, types.auth.SentCode)
        self.assertEqual((await self.client.send_code_request("15550000000")).phone_code_hash, "fixture-second")
        with self.assertRaises(errors.PhoneCodeInvalidError):
            await self.client.sign_in(code="00000")
        with self.assertRaises(errors.SessionPasswordNeededError):
            await self.client.sign_in(code="11111")
        self.assertIsNone(self.primary.me)
        self.assertIsNone(await self.primary.storage.user_id())
        # Only the SDK proof constructor is substituted. Both submission and
        # rejection go through the generated request and the server fixture.
        proof = types.InputCheckPasswordSRP(42, b"fixture", b"fixture")
        with patch("telethon.password.compute_check", return_value=proof) as make_proof:
            with self.assertRaises(errors.PasswordHashInvalidError):
                await self.client.sign_in(password="first fixture")
            self.assertIsNone(self.primary.me)
            self.assertEqual((await self.client.sign_in(password="second fixture")).id, OWNER.id)
            self.assertEqual(make_proof.call_count, 2)
        self.assertEqual(checked, [42, 42])
        self.assertEqual(self.primary.me.id, OWNER.id)
        self.assertEqual(await self.primary.storage.user_id(), OWNER.id)
        self.assertFalse(await self.primary.storage.is_bot())

    async def test_start_bot_token_on_the_primary(self):
        self.primary.me = None
        bot = types.User(123, is_self=True, bot=True, bot_info_version=1, first_name="Fixture bot")
        def respond(request):
            if isinstance(request, functions.users.GetFullUserRequest):
                return raw.types.RpcError(error_code=401, error_message="AUTH_KEY_UNREGISTERED")
            self.assertIsInstance(request, functions.auth.ImportBotAuthorizationRequest)
            self.assertEqual(request.bot_auth_token, "123:fixture")
            return types.auth.Authorization(bot)
        self.session.respond = respond
        self.assertIs(await self.client.start(bot_token="123:fixture"), self.client)
        self.assertTrue(await self.client.is_bot())
        self.assertTrue(await self.primary.storage.is_bot())
        self.assertEqual(self.primary.me.id, 123)
        await self.client.disconnect()

    async def test_qr_notification_requires_server_confirmation_and_migrates_one_primary(self):
        self.primary.me = None
        issued = []
        def respond(request):
            if isinstance(request, functions.users.GetFullUserRequest):
                return raw.types.RpcError(error_code=401, error_message="AUTH_KEY_UNREGISTERED")
            self.assertIsInstance(request, functions.auth.ExportLoginTokenRequest)
            self.assertEqual(request.except_ids, [999])
            issued.append(request)
            return (types.auth.LoginToken(NOW, b"fixture-token") if len(issued) == 1
                    else types.auth.LoginTokenMigrateTo(4, b"fixture-import"))
        self.session.respond = respond
        destination = OfflineSession(4)
        destination.auth_key = bytes(256)
        def imported(request):
            self.assertIsInstance(request, functions.auth.ImportLoginTokenRequest)
            self.assertEqual(request.token, b"fixture-import")
            return types.auth.LoginTokenSuccess(types.auth.Authorization(OWNER))
        destination.respond = imported
        async def replacement(**kwargs):
            self.assertEqual(self.session.stops, 1)
            self.assertEqual(kwargs["dc_id"], 4)
            self.assertFalse(kwargs["export_authorization"])
            self.assertTrue(kwargs["temporary"])
            return destination

        qr = await self.client.qr_login([999])
        self.assertEqual((qr.expires, qr.token), (NOW, b"fixture-token"))
        self.assertTrue(qr.url.startswith("tg://login?token="))
        dc = types.DcOption(4, "192.0.2.4", 443)
        forwarded = AsyncMock()
        with patch.object(self.primary, "get_session", replacement), patch.object(
            self.primary, "get_dc_option", AsyncMock(return_value=dc)
        ), patch.object(self.primary, "handle_updates", forwarded):
            with self.assertRaises(asyncio.TimeoutError):
                await qr.wait(timeout=0)
            self.assertIs(self.primary.handle_updates, forwarded)
            wait = asyncio.create_task(qr.wait(timeout=2))
            await asyncio.sleep(0)
            notification = raw.types.UpdateShort(update=raw.types.UpdateLoginToken(), date=1)
            await self.primary.handle_updates(notification)
            self.assertEqual((await wait).id, OWNER.id)
            forwarded.assert_awaited_once_with(notification)
            self.assertIs(self.primary.handle_updates, forwarded)
        self.assertIs(self.primary.session, destination)
        self.assertEqual(await self.primary.storage.dc_id(), 4)
        self.assertEqual(await self.primary.storage.user_id(), OWNER.id)
        self.assertFalse(self.primary.is_initialized)

    async def test_qr_2fa_challenge_cannot_commit_an_identity(self):
        self.primary.me = None
        responses = iter((
            types.auth.LoginToken(NOW, b"fixture"),
            raw.types.RpcError(error_code=401, error_message="SESSION_PASSWORD_NEEDED"),
        ))
        def respond(request):
            if isinstance(request, functions.users.GetFullUserRequest):
                return raw.types.RpcError(error_code=401, error_message="AUTH_KEY_UNREGISTERED")
            self.assertIsInstance(request, functions.auth.ExportLoginTokenRequest)
            return next(responses)
        self.session.respond = respond
        qr = await self.client.qr_login()
        wait = asyncio.create_task(qr.wait(timeout=2))
        await asyncio.sleep(0)
        await self.primary.handle_updates(raw.types.UpdateShort(update=raw.types.UpdateLoginToken(), date=1))
        with self.assertRaises(errors.SessionPasswordNeededError):
            await wait
        self.assertIsNone(self.primary.me)
        self.assertIsNone(await self.primary.storage.user_id())
        self.assertNotIn("handle_updates", vars(self.primary))

    async def test_confirmed_logout_deletes_only_the_primary_session_file(self):
        root = Path(self.temp.name)
        primary = pyrogram.Client("selected", api_id=123, api_hash="test", workdir=root)
        self.addCleanup(primary.executor.shutdown)
        await primary.storage.open()
        self.addAsyncCleanup(primary.storage.close)
        selected = Path(primary.storage.database)
        sibling = root / "sibling.session"
        sibling.write_bytes(b"unrelated fixture")
        primary.session = OfflineSession(2)
        primary.session.respond = lambda _: types.auth.LoggedOut()
        primary.is_connected = True
        self.assertTrue(selected.exists())
        self.assertTrue(await get_client(primary).log_out())
        self.assertFalse(selected.exists())
        self.assertEqual(sibling.read_bytes(), b"unrelated fixture")
        self.assertFalse(primary.is_connected)

    async def test_logout_needs_ack_then_drains_its_own_worker_and_deletes_owner_storage(self):
        self.session.respond = lambda _: raw.types.RpcError(error_code=400, error_message="PHONE_CODE_INVALID")
        with patch.object(self.primary.storage, "delete", AsyncMock()) as deleted:
            self.assertFalse(await self.client.log_out())
            deleted.assert_not_awaited()
            self.assertIsNotNone(self.primary.me)
            def ack(request):
                self.assertIsInstance(request, functions.auth.LogOutRequest)
                return types.auth.LoggedOut()
            self.session.respond = ack
            self.primary.workers = 1
            result = asyncio.get_running_loop().create_future()
            async def logout(client, update, users, chats):
                try:
                    result.set_result(await self.client.log_out())
                except Exception as exc:  # noqa: BLE001 - propagate the callback failure to this test
                    result.set_exception(exc)
            self.primary.add_handler(pyrogram.handlers.RawUpdateHandler(logout))
            await self.client.start()
            self.primary.dispatcher.enqueue(raw.types.UpdateLoginToken(), users={}, chats={})
            self.assertTrue(await asyncio.wait_for(result, 3))
            await asyncio.wait_for(self.client.disconnected, 3)
            deleted.assert_awaited_once_with()
        self.assertFalse(self.primary.is_connected)
        self.assertIsNone(self.primary.me)
        self.assertEqual(self.session.stops, 1)

    async def test_rejected_logout_cannot_swallow_concurrent_explicit_disconnect(self):
        attempting, release = asyncio.Event(), asyncio.Event()
        async def reject(request):
            self.assertIsInstance(request, functions.auth.LogOutRequest)
            attempting.set()
            await release.wait()
            return raw.types.RpcError(error_code=400, error_message="PHONE_CODE_INVALID")
        self.session.respond = reject
        logout = asyncio.create_task(self.client.log_out())
        await asyncio.wait_for(attempting.wait(), 2)
        disconnect = self.client.disconnect()
        await asyncio.sleep(0)
        release.set()
        self.assertFalse(await logout)
        self.assertIsNone(await asyncio.wait_for(disconnect, 2))
        self.assertFalse(self.primary.is_connected)

    async def test_start_callback_can_explicitly_stop_its_owner(self):
        async def stop(primary):
            await self.client.disconnect()
        self.primary.start_handler = stop
        with self.assertRaises(ConnectionError):
            await asyncio.wait_for(self.client.start(), 3)
        await asyncio.wait_for(self.client.disconnected, 3)
        self.assertFalse(self.primary.is_initialized)
        self.assertFalse(self.primary.is_connected)

    async def _sync_handler_shutdown(self, *, combined, logout=False):
        from pagermaid_compat import dispatcher, plugin_health

        self.primary.workers = 1
        if combined:
            dispatcher.install(self.primary)
        loop = asyncio.get_running_loop()
        finished = loop.create_future()
        def complete(value, error):
            if not finished.done():
                if error is None:
                    finished.set_result(value)
                else:
                    finished.set_exception(error)

        def stop(client, update, users, chats):
            try:
                if combined:
                    self.assertTrue(plugin_health.in_callback(client))
                    self.assertIs(dispatcher.current_event(), update)
                    self.assertNotIn(current_thread(), client.executor._threads)
                    self.assertEqual(current_thread().name, "PagerMaid-plugin")
                value = asyncio.run(self.client.log_out()) if logout else self.client.disconnect()
                # If teardown joined the calling worker, it could return only
                # after its callback was cancelled or the supervisor timed out.
                self.assertTrue(client.is_connected)
            except Exception as exc:  # noqa: BLE001 - forward the real handler error to unittest
                loop.call_soon_threadsafe(complete, None, exc)
            else:
                loop.call_soon_threadsafe(complete, value, None)

        # Exercise the production guard, including plugin ownership and the
        # real raw-update path. The ordinary SDK case uses its own executor.
        stop.__module__ = "plugins.lifecycle_fixture"
        self.primary.add_handler(pyrogram.handlers.RawUpdateHandler(stop))
        self.session.respond = lambda _: types.auth.LoggedOut()
        await self.client.start()
        submitted = []
        releasing = Event()
        submit = asyncio.run_coroutine_threadsafe

        def record_submission(coroutine, owner_loop):
            future = submit(coroutine, owner_loop)
            submitted.append(future)
            if releasing.is_set():
                future.cancel()
            return future

        # Preserve actual scheduling and results. If an assertion or deadline
        # fires, explicitly free a sync callback waiting in Future.result().
        with patch.object(asyncio, "run_coroutine_threadsafe", record_submission):
            try:
                self.primary.dispatcher.enqueue(raw.types.UpdateLoginToken(), users={}, chats={})
                self.assertIs(await asyncio.wait_for(finished, 3), True if logout else None)
                await asyncio.wait_for(self.client.disconnected, 3)
                self.assertFalse(self.primary.is_connected)
                self.assertEqual(self.session.stops, 1)
                if combined:
                    report = plugin_health.for_client(self.primary).report()
                    self.assertEqual((report["timeouts"], report["active_calls"]), (0, 0))
            finally:
                releasing.set()
                for future in submitted:
                    if not future.done():
                        future.cancel()

    async def test_sync_executor_handler_can_disconnect_its_own_worker(self):
        await self._sync_handler_shutdown(combined=False)

    async def test_guarded_sync_handler_can_disconnect_its_own_worker(self):
        await self._sync_handler_shutdown(combined=True)

    async def test_guarded_sync_handler_can_log_out_its_own_worker(self):
        await self._sync_handler_shutdown(combined=True, logout=True)

    async def test_proxy_applies_to_primary_future_connections(self):
        from python_socks import ProxyType
        self.client.set_proxy((2, "proxy.invalid", 1080, True, "fixture", "example"))
        self.assertEqual(self.primary.proxy.hostname, "proxy.invalid")
        self.assertEqual(self.primary.proxy.username, "fixture")
        self.client.set_proxy({"proxy_type": ProxyType.HTTP, "addr": "192.0.2.8", "port": 8080})
        self.assertEqual((self.primary.proxy.scheme.value, self.primary.proxy.port), ("http", 8080))
        self.client.set_proxy(("socks4", "proxy.invalid", 1080))
        self.assertEqual(self.primary.proxy.scheme.value, "socks4")
        self.client.set_proxy(("mtp.invalid", 443, bytes(16).hex()))
        self.assertEqual(self.primary.proxy.scheme.value, "mtproxy")
        previous = self.primary.proxy
        with self.assertRaises(ValueError):
            self.client.set_proxy(("unsupported", "proxy.invalid", 1080))
        self.assertIs(self.primary.proxy, previous)
        self.client.set_proxy(None)
        self.assertIsNone(self.primary.proxy)
        self.assertIs(self.primary.session, self.session)
        self.assertFalse(self.session.calls)

    async def test_identity_after_real_pyrogram_get_me(self):
        self.session.respond = lambda _: types.users.UserFull(
            full_user=types.UserFull(
                id=OWNER.id, settings=types.PeerSettings(),
                notify_settings=types.PeerNotifySettings(), common_chats_count=0,
            ), chats=[], users=[OWNER],
        )
        self.primary.me = await self.primary.get_me()
        self.assertIsInstance(self.primary.me.raw, raw.types.UserFull)
        self.assertEqual(self.client.me.id, OWNER.id)
        self.assertEqual(await self.client.get_me(True), types.InputPeerUser(100, 500))
        self.assertEqual(bytes(await self.client.get_me()), bytes(OWNER))
        self.assertEqual(len(self.session.calls), 2)
        self.primary.me = None
        self.assertIsNone(self.client.me)
        self.assertIsNone(self.client._self_id)

    async def test_native_requests_vectors_and_entity_storage(self):
        await self.primary.fetch_peers([decoded(SENDER)])
        self.session.respond = lambda _: core.Vector([decoded(SENDER)])
        result = await self.client(functions.users.GetUsersRequest(["@sample_user", "me"]))
        query, request, _ = self.session.calls[-1]
        self.assertIs(type(query), raw.functions.users.GetUsers)
        self.assertEqual(request.id, [types.InputUser(200, 600), types.InputUserSelf()])
        self.assertEqual(query.write(), bytes(request))
        self.assertIsInstance(result[0], types.User)
        self.assertEqual(bytes(result[0]), bytes(SENDER))
        with patch.object(self.primary, "resolve_peer", side_effect=AssertionError("cache miss")):
            self.assertEqual(await self.client.get_input_entity("sample_user"), types.InputPeerUser(200, 600))
        values = [-5, 0, int.from_bytes(core.Bool(False), "little", signed=True), 9]
        self.session.respond = lambda _: core.Vector(values, core.Int)
        self.assertEqual(await self.client(functions.contacts.GetContactIDsRequest(0)), values)
        with self.assertRaises(TypeError):
            await self.client([functions.help.GetNearestDcRequest(), types.InputPeerSelf()])
        self.assertEqual(len(self.session.calls), 2)

    async def test_wire_flags_and_trailing_fields(self):
        for entities in (None, [], [types.MessageEntityBold(0, 2)]):
            with self.subTest(entities=entities):
                request = functions.messages.SendMessageRequest(
                    types.InputPeerSelf(), "hi", silent=True,
                    random_id=-42, entities=entities, schedule_date=NOW,
                    reply_to=types.InputReplyToMessage(5),
                )
                py = to_pyrogram(request)
                self.assertIs(type(py), raw.functions.messages.SendMessage)
                self.assertEqual(py.write(), bytes(request))
                obj = message(1, "hi", edit_date=NOW, views=0, forwards=0, entities=entities)
                py = decoded(obj)
                event = to_telethon(py)
                self.assertEqual(bytes(event), bytes(obj))
                self.assertEqual(event.edit_date, NOW)
                self.assertEqual(event.entities is None, entities is None)
                self.assertEqual(bool(py.entities), bool(entities))
        request = functions.users.GetUsersRequest([types.InputUserSelf()])
        self.assertIs(type(to_pyrogram(request).id[0]), raw.types.InputUserSelf)

    async def test_batched_results_order_and_native_rpc_errors(self):
        requests = [functions.contacts.GetContactIDsRequest(i) for i in (1, 2, 3)]
        active = maximum = 0

        async def respond(request):
            nonlocal active, maximum
            active += 1
            maximum = max(active, maximum)
            await asyncio.sleep(0)
            active -= 1
            if request.hash == 2:
                return raw.types.RpcError(error_code=420, error_message="FLOOD_WAIT_37")
            return core.Vector([request.hash], core.Int)

        self.session.respond = respond
        for ordered in (True, False):
            maximum = 0
            with self.assertRaises(errors.MultiError) as cm:
                await self.client(requests, ordered=ordered, flood_sleep_threshold=0)
            self.assertEqual(maximum, 1 if ordered else 3)
            self.assertEqual(cm.exception.results, [[1], None, [3]])
            self.assertEqual(cm.exception.requests, requests)
            error = cm.exception.exceptions[1]
            self.assertIsInstance(error, errors.FloodWaitError)
            self.assertEqual(error.seconds, 37)
            self.assertIs(error.request, requests[1])
            self.assertEqual(self.session.calls[-1][2]["sleep_threshold"], 0)

        with self.assertRaises(errors.FloodWaitError):
            await self.client(requests[1])
        self.assertEqual(await self.client((requests[2], requests[0])), [[3], [1]])
        self.assertEqual(await self.client([]), [])

    async def test_native_send_message_and_nested_rpc(self):
        def respond(request):
            if isinstance(request, functions.InvokeWithoutUpdatesRequest):
                request = request.query
            self.assertEqual(request.peer, types.InputPeerUser(200, 600))
            return types.Updates(
                updates=[
                    types.UpdateMessageID(12, request.random_id),
                    types.UpdateNewMessage(types.Message(
                        12, types.PeerUser(200), NOW, request.message, out=True,
                        from_id=types.PeerUser(OWNER.id), entities=request.entities,
                    ), 2, 1),
                ],
                users=[SENDER, OWNER], chats=[], date=NOW, seq=1,
            )

        await self.primary.fetch_peers([decoded(SENDER)])
        self.session.respond = respond
        sent = await self.client.send_message("@sample_user", "**hello**", silent=True)
        self.assertIsInstance(sent, types.Message)
        self.assertEqual((sent.id, sent.raw_text, sent.out), (12, "hello", True))
        self.assertIsInstance(sent.entities[0], types.MessageEntityBold)
        self.assertIs(sent.client, self.client)
        self.assertTrue(self.session.calls[-1][0].silent)
        request = functions.InvokeWithoutUpdatesRequest(
            functions.messages.SendMessageRequest("@sample_user", "wrapped")
        )
        result = await self.client(request)
        self.assertEqual(result.updates[1].message.message, "wrapped")
        self.assertIsInstance(self.session.calls[-1][0], raw.functions.InvokeWithoutUpdates)

    async def test_native_events_direction_edit_and_reply_lookup(self):
        entities = {SENDER.id: decoded(SENDER)}
        chats = {GROUP.id: decoded(GROUP)}
        update = decoded(types.UpdateNewMessage(message(8, "hello"), pts=2, pts_count=1))
        built = await prepare_events(self.client, update, entities, chats)
        event = built[events.NewMessage]
        self.assertIs(event, built[events.NewMessage])
        self.assertIs(event.original_update, built[events.Raw])
        self.assertIsInstance(event.original_update, types.UpdateNewMessage)
        self.assertIs(event.client, self.client)
        self.assertEqual(event.sender.username, "sample_user")
        self.assertEqual(event.chat.id, GROUP.id)
        self.assertEqual(event.chat_id, -GROUP.id)
        incoming, outgoing = events.NewMessage(incoming=True), events.NewMessage(outgoing=True)
        await incoming.resolve(self.client)
        await outgoing.resolve(self.client)
        self.assertTrue(incoming.filter(event))
        self.assertFalse(outgoing.filter(event))
        short = types.UpdateShortMessage(
            id=9, user_id=SENDER.id, message="sent", pts=3, pts_count=1, date=NOW, out=True
        )
        event = (await prepare_events(self.client, decoded(short), entities, {}))[events.NewMessage]
        self.assertTrue(outgoing.filter(event))
        self.assertFalse(incoming.filter(event))
        self.assertEqual(event.sender_id, OWNER.id)

        edited = message(8, "changed", edit_date=NOW, reply_to=types.MessageReplyHeader(reply_to_msg_id=2))
        built = await prepare_events(
            self.primary, decoded(types.UpdateEditMessage(edited, 4, 1)), entities, chats
        )
        self.assertIsNone(built[events.NewMessage])
        event = built[events.MessageEdited]
        self.assertEqual((event.raw_text, event.reply_to_msg_id), ("changed", 2))
        self.session.respond = lambda _: types.messages.Messages(
            messages=[message(2, "original")], chats=[GROUP], users=[SENDER], topics=[]
        )
        reply = await event.get_reply_message()
        self.assertEqual(reply.raw_text, "original")
        self.assertIs(reply.client, self.client)
        self.assertIs(await event.get_reply_message(), reply)
        self.assertIsInstance(self.session.calls[-1][0].id[0], raw.types.InputMessageReplyTo)

    async def test_message_hooks_cross_sdk_without_notifying_conversations_twice(self):
        obj = types.Message(11, types.PeerUser(SENDER.id), NOW, "edited", edit_date=NOW)
        built = await prepare_events(
            self.client, decoded(types.UpdateEditMessage(obj, 2, 1)), [decoded(SENDER)], []
        )
        event = built[events.MessageEdited]
        event.arguments, event.parameter = "a b", ["a", "b"]
        async with self.client.conversation(types.InputPeerUser(SENDER.id, 600)) as conv:
            pyro = await convert_hook_message(self.client, event)
            restored = await convert_hook_message(self.primary, pyro)
            self.assertFalse(conv._incoming)
        self.assertIsInstance(pyro, pyrogram.types.Message)
        self.assertIs(pyro._client, self.primary)
        self.assertEqual((pyro.text, pyro.chat.id), ("edited", SENDER.id))
        self.assertIsInstance(restored, events.MessageEdited.Event)
        self.assertEqual(restored.raw_text, "edited")
        self.assertEqual(restored.sender.username, "sample_user")
        self.assertEqual((restored.arguments, restored.parameter), ("a b", ["a", "b"]))
        self.assertFalse(self.session.calls)

    async def test_real_conversation_sees_reply_edit_read_and_raw_event(self):
        async with self.client.conversation(types.InputPeerChat(GROUP.id), timeout=2) as conv:
            response = conv.get_response(1)
            reply = conv.get_reply(1)
            custom = asyncio.create_task(conv.wait_event(events.Raw(types.UpdateNewMessage)))
            await asyncio.sleep(0)
            obj = message(2, "answer", reply_to=types.MessageReplyHeader(reply_to_msg_id=1))
            built = await prepare_events(
                self.client, decoded(types.UpdateNewMessage(obj, 1, 1)), [decoded(SENDER)], [decoded(GROUP)]
            )
            # Ordinary handlers can now see exactly the message seen by the conversation.
            self.assertIs(await reply, built[events.NewMessage].message)
            self.assertIs(await response, built[events.NewMessage].message)
            self.assertIs(await custom, built[events.Raw])
            pending_edit = conv.get_edit(1)
            obj.message, obj.edit_date = "edited", NOW
            built = await prepare_events(self.client, decoded(types.UpdateEditMessage(obj, 2, 1)), {}, {})
            self.assertIs(await pending_edit, built[events.MessageEdited].message)
            pending_read = conv.wait_read(1)
            read = types.UpdateReadHistoryOutbox(types.PeerChat(GROUP.id), max_id=1, pts=3, pts_count=1)
            await prepare_events(self.client, decoded(read), {}, {})
            self.assertTrue(await pending_read)

    async def test_upload_download_and_dc_pool(self):
        payload = bytes(range(253)) * 17
        self.session.respond = lambda _: True
        upload = await self.client.upload_file(payload, file_name="data.bin", part_size_kb=1)
        self.assertIsInstance(upload, types.InputFile)
        parts = [q for q, *_ in self.session.calls]
        self.assertTrue(all(isinstance(x, raw.functions.upload.SaveFilePart) for x in parts))
        self.assertEqual([x.file_part for x in parts], list(range(upload.parts)))
        self.assertEqual(b"".join(x.bytes for x in parts), payload)

        location = types.InputDocumentFileLocation(1, 2, b"ref", "")
        remote = self.primary.sessions[4] = OfflineSession(4)
        remote.respond = lambda q: types.upload.File(
            types.storage.FileUnknown(), 0, payload[q.offset:q.offset + q.limit]
        )
        progress = []
        result = await self.client.download_file(
            location, bytes, dc_id=4, part_size_kb=4, file_size=len(payload),
            progress_callback=lambda done, total: progress.append((done, total)),
        )
        self.assertEqual(result, payload)
        self.assertEqual(progress[-1], (len(payload), len(payload)))
        self.assertEqual([q.offset for q, *_ in remote.calls], [0, 4096])
        self.assertIs(self.primary.sessions[4], remote)
        self.assertEqual(len(self.session.calls), upload.parts)

        self.session.respond = lambda _: raw.types.RpcError(error_code=303, error_message="FILE_MIGRATE_4")
        self.assertEqual(await self.client.download_file(location, bytes, part_size_kb=4), payload)
        self.assertIs(self.primary.sessions[4], remote)

    async def test_native_send_file(self):
        data = b"uploaded from a native Telethon method"
        stream = BytesIO(data)
        stream.name = "example.bin"

        def respond(request):
            if isinstance(request, functions.upload.SaveFilePartRequest):
                return True
            self.assertIsInstance(request, functions.messages.SendMediaRequest)
            self.assertIsInstance(request.media, types.InputMediaUploadedDocument)
            self.assertEqual(request.media.file.name, "example.bin")
            return types.Updates(
                [types.UpdateMessageID(87, request.random_id),
                 types.UpdateNewMessage(message(87, request.message, out=True), 3, 1)],
                [SENDER], [GROUP], NOW, 1,
            )

        self.session.respond = respond
        sent = await self.client.send_file(
            types.InputPeerChat(GROUP.id), stream, caption="file", force_document=True
        )
        self.assertEqual((sent.id, sent.raw_text), (87, "file"))
        self.assertIs(sent.client, self.client)
        self.assertEqual(self.session.calls[0][0].bytes, data)
        self.assertIsInstance(self.session.calls[-1][0], raw.functions.messages.SendMedia)

    async def test_public_cdn_downloads_use_real_verified_sdk_path(self):
        # The network endpoints alone are synthetic. Use the installed SDK to
        # make a fixture, and its unmodified get_file to verify/decode it.
        block_size = 1024 * 1024
        data = bytes(range(251)) * 4270  # crosses the SDK's block boundary
        key, iv = bytes(range(32)), bytes(16)
        ciphertext = aes.ctr256_encrypt(data, key, bytearray(iv))
        redirect = types.upload.FileCdnRedirect(8, b"test-token", key, iv, [])
        origin = self.primary.sessions[4] = OfflineSession(4)
        cdn = OfflineSession(8)
        good_hash = True
        reupload = True

        def origin_reply(request):
            if isinstance(request, functions.upload.GetFileRequest):
                return redirect
            self.assertEqual(request.file_token, redirect.file_token)
            if isinstance(request, functions.upload.ReuploadCdnFileRequest):
                self.assertEqual(request.request_token, b"upload")
                return core.Vector([])
            self.assertIsInstance(request, functions.upload.GetCdnFileHashesRequest)
            self.assertIn(request.offset, (0, block_size))
            block = data[request.offset:request.offset + block_size]
            digest = hashlib.sha256(block if good_hash else b"wrong").digest()
            return core.Vector([raw.types.FileHash(offset=request.offset, limit=len(block), hash=digest)])

        def cdn_reply(request):
            nonlocal reupload
            self.assertIsInstance(request, functions.upload.GetCdnFileRequest)
            self.assertEqual(request.file_token, redirect.file_token)
            if reupload:
                reupload = False
                return types.upload.CdnFileReuploadNeeded(b"upload")
            return types.upload.CdnFile(ciphertext[request.offset:request.offset + request.limit])

        origin.respond, cdn.respond = origin_reply, cdn_reply
        ordinary_session = self.primary.get_session
        opened = []

        async def get_session(dc_id, **options):
            if options.get("is_cdn"):
                self.assertEqual(dc_id, 8)  # the redirect DC, distinct from the origin
                self.assertEqual(options, {
                    "is_cdn": True, "temporary": True, "export_authorization": False,
                })
                opened.append(dc_id)
                return cdn
            return await ordinary_session(dc_id, **options)

        document = types.Document(
            id=55, access_hash=6, file_reference=b"ref", date=NOW,
            mime_type="application/octet-stream", size=len(data), dc_id=4,
            attributes=[types.DocumentAttributeFilename("example.bin")],
        )
        location = types.InputDocumentFileLocation(55, 6, b"ref", "")
        with patch.object(self.primary, "get_session", get_session):
            self.session.respond = origin_reply
            result = await self.client(functions.upload.GetFileRequest(location, 0, 4096, cdn_supported=True))
            self.assertEqual(bytes(result), bytes(redirect))
            self.assertFalse(opened)

            self.assertEqual(await self.client.download_file(location, bytes, dc_id=4, part_size_kb=64), data)
            self.assertEqual(len(opened), 1)  # a single Pyrogram session for the entire file
            start = block_size - 1234
            chunks = [
                bytes(chunk) async for chunk in self.client.iter_download(
                    document, offset=start, stride=8192, chunk_size=3031, request_size=4096, limit=2
                )
            ]
            self.assertEqual(chunks, [data[start:start + 3031], data[start + 8192:start + 11223]])
            async with self.client.iter_download(document, request_size=4096) as partial:
                self.assertEqual(await anext(partial), data[:4096])
                self.assertEqual(cdn.stops, len(opened) - 1)
            self.assertEqual(cdn.stops, len(opened))
            packet = types.UpdateNewMessage(
                message(25, "file", media=types.MessageMediaDocument(document=document)), 3, 1
            )
            built = await prepare_events(self.client, decoded(packet), [decoded(SENDER)], [decoded(GROUP)])
            self.assertEqual(await built[events.NewMessage].download_media(file=bytes), data)
            good_hash = False
            with self.assertRaises(errors.CdnFileTamperedError):
                await self.client.download_file(location, bytes, dc_id=4, part_size_kb=4)

        self.assertEqual(cdn.stops, len(opened))
        self.assertTrue(all(q.cdn_supported for q, *_ in origin.calls if isinstance(q, raw.functions.upload.GetFile)))
        self.assertTrue(any(isinstance(q, raw.functions.upload.ReuploadCdnFile) for q, *_ in origin.calls))
        self.assertTrue(any(isinstance(q, raw.functions.upload.GetCdnFileHashes) for q, *_ in origin.calls))


class SynchronousLifecycleTests(unittest.TestCase):
    def test_stopped_loop_returns_native_sync_values(self):
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        self.addCleanup(asyncio.set_event_loop, None)
        self.addCleanup(loop.close)
        with tempfile.TemporaryDirectory() as temp:
            primary = pyrogram.Client("sync", api_id=123, api_hash="test", in_memory=True, workdir=temp)
            self.addCleanup(primary.executor.shutdown)
            session = OfflineSession(2)
            session.respond = lambda _: types.users.UserFull(
                full_user=types.UserFull(OWNER.id, settings=types.PeerSettings(),
                                        notify_settings=types.PeerNotifySettings(), common_chats_count=0),
                chats=[], users=[OWNER],
            )
            async def local_connect():
                await primary.storage.open()
                primary.session = session
                primary.is_connected = True
                return True
            client = get_client(primary)
            with patch.object(primary, "connect", local_connect):
                self.assertIs(client.start(), client)
                self.assertTrue(primary.is_initialized)
                with client as first:  # noqa: SIM117 - exercise native synchronous nesting
                    with client as second:
                        self.assertIs(first, second)
                self.assertTrue(primary.is_connected)
                self.assertIsNone(client.disconnect())
            self.assertFalse(primary.is_connected)
            self.assertEqual(session.stops, 1)


if __name__ == "__main__":
    unittest.main()
