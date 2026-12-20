"""Offline health checks against the pinned SDK's single primary and dispatcher."""

import asyncio
import json
import logging
import unittest
from collections import deque
from contextlib import ExitStack
from time import monotonic, time
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from pyrogram import Client, errors, filters, raw, types
from pyrogram.handlers import MessageHandler
from pyrogram.session import Session
from pyrogram.session.session import SessionState
from telethon import events

from pagermaid_compat import connection_health as health


def state():
    return raw.types.updates.State(pts=1, qts=0, date=1, seq=1, unread_count=0)


class HomeSession:
    dc_id = 2
    server_address = "offline.invalid"
    port = 443

    def __init__(self):
        self.is_started = asyncio.Event()
        self.is_started.set()
        self.restart_lock = asyncio.Lock()
        self.state = SessionState.STARTED
        self.connection = object()
        self.queries = []
        self.reconnects = []
        self.reply = AsyncMock(return_value=state())
        self.recover = AsyncMock()
        self.readers = self.peak_readers = 0

    async def send(self, query, *, timeout):
        assert isinstance(query, raw.functions.updates.GetState)
        assert timeout > 0
        self.queries.append(query)
        self.readers += 1
        self.peak_readers = max(self.peak_readers, self.readers)
        try:
            return await self.reply()
        finally:
            self.readers -= 1

    async def restart(self):
        async with self.restart_lock:
            self.reconnects.append(monotonic())
            await self.recover()


class Primary:
    no_updates = False

    def __init__(self):
        self.me = SimpleNamespace(id=7, first_name="PRIVATE_ACCOUNT_NAME")
        self.session = HomeSession()
        self.is_initialized = self.is_connected = True
        self.dispatcher = SimpleNamespace(
            updates_queue=asyncio.Queue(),
            handler_worker_tasks=[asyncio.get_running_loop().create_future()],
            stop=AsyncMock(),
        )
        self.media_sessions = {3: Mock()}
        self.sessions = {4: Mock()}
        self.disconnect_handler = Mock()
        self.connect = AsyncMock(side_effect=AssertionError("duplicate connection"))
        self.initialize = AsyncMock(side_effect=AssertionError("duplicate workers"))


async def until(predicate):
    async def wait():
        while not predicate():
            await asyncio.sleep(0.002)

    await asyncio.wait_for(wait(), 4)


async def resist_cancel(release, cancelled):
    while not release.is_set():
        try:
            await release.wait()
        except asyncio.CancelledError:
            cancelled.set()


class ConnectionHealthTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.primary = Primary()
        self.session = self.primary.session
        self.shutdown = asyncio.Event()
        self.restart = Mock()
        self.tasks = []
        self.release = asyncio.Event()
        self.settings = {
            "probe_interval": 0.01,
            "probe_timeout": 0.025,
            "probe_failures": 3,
        }

    def start(self, primary=None, **settings):
        task = asyncio.create_task(
            health.monitor(
                primary or self.primary,
                self.shutdown,
                self.settings | settings,
                self.restart,
            )
        )
        self.tasks.append(task)
        return task

    async def asyncTearDown(self):
        self.shutdown.set()
        self.release.set()
        for task in self.tasks:
            await asyncio.wait_for(task, 2)
        # A read which outlived a bounded shutdown can now finish its cleanup.
        await asyncio.sleep(0)

    async def test_single_transients_and_idle_chat_never_trigger_reconnect(self):
        replies = deque(
            [OSError("PRIVATE_EXCEPTION_TEXT"), state(), TimeoutError(), state()]
        )

        async def reply():
            result = replies.popleft() if replies else state()
            if isinstance(result, Exception):
                raise result
            return result

        self.session.reply.side_effect = reply
        with self.assertLogs(health.log, logging.INFO) as logged:
            self.start()
            await until(
                lambda: (
                    len(self.session.queries) >= 5
                    and health.snapshot()["state"] == "healthy"
                )
            )
        status = health.snapshot()
        self.assertEqual(status["consecutive_failures"], 0)
        self.assertEqual(status["workers"], "running")
        self.assertIsNotNone(status["last_success_at"])
        self.assertNotIn("PRIVATE_", json.dumps(status) + " ".join(logged.output))
        status.clear()
        self.assertEqual(health.snapshot()["state"], "healthy")
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_server_errors_and_flood_wait_reset_failures_and_honor_delay(self):
        self.session.reply.side_effect = [
            OSError(),
            errors.InternalServerError(),
            OSError(),
            errors.FloodWait(30),
        ]
        self.start(probe_failures=2)
        await until(lambda: health.snapshot()["state"] == "rate_limited")
        self.assertGreater(health.snapshot()["next_probe_at"] - time(), 29)
        self.assertEqual(health.snapshot()["consecutive_failures"], 0)
        self.primary.dispatcher.handler_worker_tasks.clear()
        await asyncio.sleep(0.06)
        self.assertEqual(len(self.session.queries), 4)
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_late_flood_response_after_deadline_honors_server_delay(self):
        async def reply():
            await self.release.wait()
            raise errors.FloodPremiumWait(30)

        self.session.reply.side_effect = reply
        self.start(probe_interval=0.025, probe_timeout=0.01)
        await until(lambda: health.snapshot()["consecutive_failures"] == 1)
        self.release.set()
        await until(lambda: health.snapshot()["state"] == "rate_limited")
        self.assertEqual(len(self.session.queries), 1)
        self.assertGreater(health.snapshot()["next_probe_at"] - time(), 29)
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_external_outage_retries_with_backoff_then_recovers(self):
        self.session.reply.side_effect = ConnectionError("offline")
        self.session.recover.side_effect = ConnectionError("offline")
        self.start(probe_failures=2)
        await until(lambda: len(self.session.reconnects) >= 3)
        a, b, c = self.session.reconnects[:3]
        self.assertGreaterEqual(b - a, 0.019)
        self.assertGreaterEqual(c - b, 0.039)
        self.session.reply.side_effect = None
        await until(lambda: health.snapshot()["state"] == "healthy")
        self.assertEqual(health.snapshot()["consecutive_failures"], 0)
        self.assertEqual(self.session.peak_readers, 1)
        self.primary.connect.assert_not_called()
        self.restart.assert_not_called()

    async def test_explicit_disconnect_reuses_existing_authorized_primary(self):
        self.primary.is_connected = self.primary.is_initialized = False
        self.primary.session = None
        self.primary.dispatcher.handler_worker_tasks.clear()

        async def connect():
            self.primary.is_connected = True
            self.primary.session = self.session
            return True

        async def initialize():
            self.primary.is_initialized = True
            self.primary.dispatcher.handler_worker_tasks.append(
                asyncio.get_running_loop().create_future()
            )

        self.primary.connect.side_effect = connect
        self.primary.initialize.side_effect = initialize
        self.start()
        await until(lambda: health.snapshot()["state"] == "healthy")
        self.primary.connect.assert_awaited_once()
        self.primary.initialize.assert_awaited_once()
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_retry_drains_workers_from_partial_initialization(self):
        self.primary.is_initialized = False
        tasks = self.primary.dispatcher.handler_worker_tasks
        tasks.clear()

        async def initialize():
            self.assertFalse(tasks)
            tasks.append(asyncio.get_running_loop().create_future())
            if self.primary.initialize.await_count == 1:
                raise OSError("gap recovery interrupted")
            self.primary.is_initialized = True

        async def stop(*, clear_handlers):
            self.assertFalse(clear_handlers)
            tasks.clear()

        self.primary.initialize.side_effect = initialize
        self.primary.dispatcher.stop.side_effect = stop
        self.start(probe_failures=1)
        await until(
            lambda: self.session.queries and health.snapshot()["state"] == "healthy"
        )
        self.assertEqual(self.primary.initialize.await_count, 2)
        self.primary.dispatcher.stop.assert_awaited_once_with(clear_handlers=False)
        self.assertEqual(len(tasks), 1)
        self.primary.connect.assert_not_awaited()
        self.restart.assert_not_called()

    async def test_detached_connect_shares_the_facade_lifecycle_lock(self):
        self.primary.is_connected = self.primary.is_initialized = False
        self.primary.session = None
        self.primary.dispatcher.handler_worker_tasks.clear()
        lock = asyncio.Lock()
        self.primary._pagermaid_telethon_client = SimpleNamespace(
            _control_lock=lock,
            _control=lambda: lock,
            _shutdown_task=None,
            _initializing=None,
        )

        async def connect():
            self.assertTrue(lock.locked())
            self.primary.is_connected = True
            self.primary.session = self.session
            return True

        async def initialize():
            self.assertFalse(lock.locked())
            self.assertIs(
                self.primary._pagermaid_telethon_client._initializing,
                asyncio.current_task(),
            )
            self.primary.is_initialized = True
            self.primary.dispatcher.handler_worker_tasks.append(
                asyncio.get_running_loop().create_future()
            )

        self.primary.connect.side_effect = connect
        self.primary.initialize.side_effect = initialize
        async with lock:
            self.start(probe_failures=1)
            await until(lambda: health.snapshot()["state"] == "client_transition")
            self.primary.connect.assert_not_called()
        await until(
            lambda: self.session.queries and health.snapshot()["state"] == "healthy"
        )
        self.primary.connect.assert_awaited_once()
        self.restart.assert_not_called()

    async def test_normal_slow_detached_handshake_is_not_aborted_by_probe_timeout(self):
        self.primary.is_connected = self.primary.is_initialized = False
        self.primary.session = None
        self.primary.dispatcher.handler_worker_tasks.clear()
        cancelled = asyncio.Event()

        async def connect():
            try:
                await self.release.wait()
            except asyncio.CancelledError:
                cancelled.set()
                raise
            self.primary.is_connected = True
            self.primary.session = self.session
            return True

        async def initialize():
            self.primary.is_initialized = True
            self.primary.dispatcher.handler_worker_tasks.append(
                asyncio.get_running_loop().create_future()
            )

        self.primary.connect.side_effect = connect
        self.primary.initialize.side_effect = initialize
        self.start(probe_timeout=0.01, probe_failures=1)
        await until(lambda: self.primary.connect.await_count == 1)
        await asyncio.sleep(0.12)
        self.assertFalse(cancelled.is_set())
        self.release.set()
        await until(
            lambda: self.session.queries and health.snapshot()["state"] == "healthy"
        )
        self.primary.connect.assert_awaited_once()
        self.restart.assert_not_called()

    async def test_absent_authorization_never_invokes_login_or_initialize(self):
        self.primary.is_initialized = self.primary.is_connected = False
        self.primary.session = None
        self.primary.connect.side_effect = None
        self.primary.connect.return_value = False
        task = self.start(probe_failures=1)
        await asyncio.wait_for(task, 2)
        self.assertEqual(health.snapshot()["state"], "authorization_required")
        self.primary.initialize.assert_not_called()
        self.assertFalse(self.session.queries)
        self.restart.assert_not_called()

    async def test_sdk_reconnect_in_progress_has_no_second_owner(self):
        self.session.is_started.clear()
        self.session.state = SessionState.STARTING
        await self.session.restart_lock.acquire()
        self.start(probe_failures=2)
        await until(lambda: health.snapshot()["consecutive_failures"] >= 5)
        self.assertFalse(self.session.queries)
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()
        self.session.state = SessionState.STARTED
        self.session.is_started.set()
        self.session.restart_lock.release()
        await until(lambda: health.snapshot()["state"] == "healthy")

    async def test_sdk_connection_attempt_progress_resets_stall_timer(self):
        self.session.is_started.clear()
        self.session.state = SessionState.STARTING
        self.session.connection = SimpleNamespace(protocol=object())
        await self.session.restart_lock.acquire()
        with patch.object(health, "_SDK_CONNECT_GRACE", 0.08):
            task = self.start(probe_failures=2)
            for _ in range(4):
                await asyncio.sleep(0.035)
                self.session.connection.protocol = object()
            self.restart.assert_not_called()
            await asyncio.wait_for(task, 2)
        self.restart.assert_called_once_with("telegram_session_connect_stalled")
        self.assertFalse(self.session.reconnects)
        self.session.restart_lock.release()

    async def test_sdk_cannot_finish_stopping_its_existing_connection(self):
        self.session.is_started.clear()
        self.session.state = SessionState.STOPPING
        await self.session.restart_lock.acquire()
        with patch.object(health, "_SDK_DRAIN_GRACE", 0.025):
            await asyncio.wait_for(self.start(probe_failures=2), 2)
        self.restart.assert_called_once_with("telegram_session_stop_stalled")
        self.assertFalse(self.session.reconnects)
        # Acquiring or releasing the SDK lock remains its owner's responsibility.
        self.assertTrue(self.session.restart_lock.locked())
        self.session.restart_lock.release()

    async def test_disconnect_callback_can_stall_after_sdk_publishes_stopped(self):
        self.session.is_started.clear()
        self.session.state = SessionState.STOPPED
        await self.session.restart_lock.acquire()
        with patch.object(health, "_SDK_DRAIN_GRACE", 0.025):
            await asyncio.wait_for(self.start(probe_failures=2), 2)
        self.restart.assert_called_once_with("telegram_session_restart_stalled")
        self.assertFalse(self.session.reconnects)
        self.session.restart_lock.release()

    async def test_hung_read_released_by_home_session_restart_resumes(self):
        cancelled = asyncio.Event()

        async def reply():
            if not self.release.is_set():
                await resist_cancel(self.release, cancelled)
            return state()

        self.session.reply.side_effect = reply
        self.session.recover.side_effect = self.release.set
        self.start()
        await until(
            lambda: self.session.reconnects and health.snapshot()["state"] == "healthy"
        )
        self.assertLessEqual(self.session.peak_readers, 1)
        self.assertEqual(len(self.session.reconnects), 1)
        self.assertTrue(cancelled.is_set())
        self.restart.assert_not_called()

    async def test_probe_ignoring_cancellation_is_bounded_and_escalates_once(self):
        cancelled = asyncio.Event()

        async def hung():
            await resist_cancel(self.release, cancelled)
            return state()

        self.session.reply.side_effect = hung
        task = self.start()
        await asyncio.wait_for(task, 2)
        self.assertTrue(cancelled.is_set())
        self.assertEqual(len(self.session.queries), 1)
        self.assertEqual(len(self.session.reconnects), 1)
        self.restart.assert_called_once_with("telegram_probe_cancellation_stalled")
        self.assertEqual(health.snapshot()["state"], "stalled")
        self.assertTrue(health.owns_operations(self.primary))
        await self.start()
        self.assertEqual(len(self.session.queries), 1)
        self.restart.assert_called_once()
        self.release.set()
        await until(lambda: not health.owns_operations(self.primary))

    async def test_reconnect_ignoring_cancellation_is_bounded(self):
        cancelled = asyncio.Event()

        async def hung():
            await resist_cancel(self.release, cancelled)

        self.session.reply.side_effect = TimeoutError
        self.session.recover.side_effect = hung
        await asyncio.wait_for(self.start(probe_failures=2), 2)
        self.assertTrue(cancelled.is_set())
        self.assertEqual(len(self.session.reconnects), 1)
        self.restart.assert_called_once_with("telegram_reconnect_cancellation_stalled")

    async def test_user_shutdown_during_uncooperative_call_suppresses_recovery(self):
        cancelled = asyncio.Event()

        async def hung():
            await resist_cancel(self.release, cancelled)

        self.session.reply.side_effect = hung
        task = self.start(probe_timeout=10, probe_failures=1)
        await until(lambda: bool(self.session.queries))
        self.shutdown.set()
        await asyncio.wait_for(task, 2)
        self.assertTrue(cancelled.is_set())
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_legacy_restart_flag_interrupts_an_active_slow_read(self):
        async def slow():
            await self.release.wait()

        self.session.reply.side_effect = slow
        task = self.start(probe_timeout=30)
        await until(lambda: self.session.readers == 1)
        self.primary._should_restart = True
        await asyncio.wait_for(task, 3)
        self.assertEqual(self.session.readers, 0)
        self.assertFalse(self.session.reconnects)
        self.restart.assert_not_called()

    async def test_pending_restart_prevents_client_initialization(self):
        self.primary.is_connected = self.primary.is_initialized = False
        self.primary.session = None

        async def connect():
            self.primary._should_restart = True
            return True

        self.primary.connect.side_effect = connect
        await asyncio.wait_for(self.start(probe_failures=1), 2)
        self.primary.initialize.assert_not_called()
        self.restart.assert_not_called()

    async def test_disabled_probe_and_preauth_web_idle_issue_no_requests(self):
        self.primary.me = None
        task = self.start()
        await until(lambda: health.snapshot()["state"] == "waiting_for_auth")
        self.assertFalse(self.session.queries)
        self.shutdown.set()
        await task
        self.shutdown = asyncio.Event()
        self.primary.me = object()
        self.start(probe_interval=0)
        await until(lambda: health.snapshot()["state"] == "disabled")
        await asyncio.sleep(0.035)
        self.assertFalse(self.session.queries)
        self.restart.assert_not_called()

    async def test_queue_progress_at_constant_depth_then_confirmed_worker_stall(self):
        queue = self.primary.dispatcher.updates_queue
        queue.put_nowait(object())
        progressing = True

        async def reply():
            if progressing:
                queue.get_nowait()
                queue.put_nowait(object())
            return state()

        self.session.reply.side_effect = reply
        task = self.start(probe_failures=2)
        await until(lambda: len(self.session.queries) >= 5)
        self.restart.assert_not_called()
        progressing = False
        await asyncio.wait_for(task, 2)
        self.restart.assert_called_once_with("telegram_dispatch_workers_stalled")
        self.assertFalse(self.session.reconnects)
        self.assertEqual(queue.qsize(), 1)

    async def test_guarded_plugin_with_a_live_budget_is_busy(self):
        self.primary._pagermaid_plugin_health = Mock()
        self.primary._pagermaid_plugin_health.report.return_value = {
            "active": ["worker"]
        }
        self.primary.dispatcher.updates_queue.put_nowait(object())
        self.start(probe_failures=1)
        await until(lambda: len(self.session.queries) >= 4)
        self.assertEqual(health.snapshot()["workers"], "busy")
        self.restart.assert_not_called()

    async def test_dead_workers_with_healthy_rpc_are_reported(self):
        self.primary.dispatcher.handler_worker_tasks[0].cancel()
        await asyncio.wait_for(self.start(), 2)
        self.restart.assert_called_once_with("telegram_dispatch_workers_stalled")
        self.assertEqual(health.snapshot()["workers"], "stopped")
        self.assertFalse(self.session.reconnects)

    async def test_web_and_console_auth_arm_one_monitor_while_idle(self):
        from pagermaid_compat import watchdog
        from pagermaid_compat.health import RuntimeHealth
        from pagermaid_compat.health_settings import DEFAULTS

        config = SimpleNamespace(
            HEALTH=DEFAULTS | self.settings | {"watchdog_timeout": 0}
        )
        with ExitStack() as stack:
            stack.enter_context(
                patch.dict(
                    "sys.modules",
                    {
                        "pagermaid.config": SimpleNamespace(Config=config),
                        "pagermaid.utils": SimpleNamespace(logs=Mock()),
                    },
                )
            )
            stack.enter_context(patch.object(watchdog, "arm"))
            stack.enter_context(patch.object(watchdog, "disarm"))
            stack.enter_context(patch.object(watchdog, "restart", self.restart))
            for mode in ("web", "console"):
                with self.subTest(mode=mode):
                    bot = Primary()
                    owner = RuntimeHealth()
                    shutdown = asyncio.Event()
                    owner.attach(bot, shutdown)
                    idle = asyncio.create_task(shutdown.wait())
                    try:
                        if mode == "web":
                            bot.me = None
                            owner.authorized(bot)
                            self.assertIsNone(owner.connection_task)
                            await asyncio.sleep(0.025)
                            self.assertFalse(bot.session.queries)
                            bot.me = object()
                        owner.authorized(bot)
                        running = owner.connection_task
                        owner.authorized(bot)
                        self.assertIs(owner.connection_task, running)
                        bot.session.reply.side_effect = [
                            OSError(),
                            OSError(),
                            OSError(),
                            state(),
                        ]
                        await until(
                            lambda bot=bot: (
                                len(bot.session.reconnects) == 1
                                and health.snapshot()["state"] == "healthy"
                            )
                        )
                        self.assertFalse(idle.done())
                        self.restart.assert_not_called()
                    finally:
                        shutdown.set()
                        await idle
                        await owner.close()

    async def test_both_sdk_commands_arrive_after_recovery_with_same_handlers(self):
        from pagermaid_compat.dispatcher import install
        from pagermaid_compat.transport import get_client

        primary = Client(
            "health-fixture", api_id=1, api_hash="offline", in_memory=True, workers=1
        )
        self.addCleanup(primary.executor.shutdown)
        primary.is_connected = primary.is_initialized = True
        primary.skip_updates = True
        primary.me = types.User(id=7, is_self=True, first_name="Owner")
        transports = []

        class Wire:
            def __init__(self, **kwargs):
                self.closed = asyncio.Event()
                transports.append(self)

            async def connect(self):
                pass

            async def recv(self):
                await self.closed.wait()

            async def close(self):
                self.closed.set()

        primary.connection_factory = Wire
        primary.storage.api_id = AsyncMock(return_value=1)
        session = primary.session = Session(
            primary, 2, "offline.invalid", 443, bytes(256), False
        )

        async def rpc(query, **kwargs):
            if isinstance(query, raw.functions.InvokeWithLayer):
                return  # SDK startup handshake on the local transport.
            self.assertIsInstance(query, raw.functions.updates.GetState)
            if len(transports) == 1:
                raise ConnectionResetError("offline fixture")
            return state()

        session.send = rpc
        await session.start()
        self.addAsyncCleanup(session.stop)
        media = primary.media_sessions[3] = Mock()
        other = primary.sessions[4] = Mock()
        original_disconnect = primary.disconnect_handler = AsyncMock()
        registry = install(primary)
        view = get_client(primary)
        delivered = []
        done = asyncio.Event()

        async def pyro(client, message):
            delivered.append((client, message.text))

        @view.on(events.NewMessage(pattern=r"^/ping$"))
        async def tele(event):
            delivered.append((event.client, event.raw_text))
            done.set()

        primary.add_handler(MessageHandler(pyro, filters.regex(r"^/ping$")), group=0)
        await primary.dispatcher.start()
        self.addAsyncCleanup(primary.dispatcher.stop, clear_handlers=False)
        (original_worker,) = primary.dispatcher.handler_worker_tasks
        self.start(primary)
        await until(
            lambda: len(transports) >= 2 and health.snapshot()["state"] == "healthy"
        )
        self.assertTrue(transports[0].closed.is_set())
        self.assertFalse(transports[1].closed.is_set())
        original_disconnect.assert_awaited_once_with(primary, session)
        self.assertIs(primary.session, session)
        self.assertIs(primary.dispatcher._pagermaid_subscriptions, registry)
        self.assertIs(primary.dispatcher.handler_worker_tasks[0], original_worker)
        self.assertIs(primary.disconnect_handler, original_disconnect)
        self.assertIs(primary.media_sessions[3], media)
        self.assertIs(primary.sessions[4], other)
        self.assertFalse(media.mock_calls or other.mock_calls)
        update = raw.types.UpdateNewMessage(
            message=raw.types.Message(
                id=1,
                from_id=raw.types.PeerUser(user_id=42),
                peer_id=raw.types.PeerUser(user_id=42),
                message="/ping",
                date=1,
                restriction_reason=[],
            ),
            pts=1,
            pts_count=1,
        )
        primary.dispatcher.enqueue(
            update, users={42: raw.types.User(id=42, first_name="Peer")}, chats={}
        )
        await asyncio.wait_for(done.wait(), 2)
        self.assertEqual(delivered, [(primary, "/ping"), (view, "/ping")])
        self.restart.assert_not_called()


if __name__ == "__main__":
    unittest.main()
