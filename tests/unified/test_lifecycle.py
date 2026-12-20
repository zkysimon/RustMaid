"""Exercise the real application entry point with offline login and service callbacks."""

import asyncio
import importlib
import sys
import unittest
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from .service_fixtures import service_instance


class InvalidSession(Exception):
    pass


class LifecycleTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(service_instance())
        self.bot = SimpleNamespace(connect=AsyncMock(), is_connected=False, me=None)
        self.owner = SimpleNamespace(first_name="Owner", id=42, is_bot=False)
        self.backend = SimpleNamespace(
            run=Mock(side_effect=lambda client, coroutine: coroutine.close()),
            prepare_loop=Mock(),
            close=AsyncMock(),
            current_user=AsyncMock(return_value=self.owner),
            is_bot_account=lambda user: user.is_bot,
            InvalidAuthKey=InvalidSession,
            is_connected=lambda client: client.is_connected,
            wait_disconnected=AsyncMock(),
        )
        self.web = SimpleNamespace(
            start=AsyncMock(),
            shutdown_event=asyncio.Event(),
            web_server=None,
            web_server_task=None,
        )
        self.scheduler = SimpleNamespace(running=False, start=Mock(), shutdown=Mock())
        self.scheduler.start.side_effect = lambda: setattr(
            self.scheduler, "running", True
        )
        self.scheduler.shutdown.side_effect = lambda wait=True: setattr(
            self.scheduler, "running", False
        )
        self.config = SimpleNamespace(WEB_ENABLE=False, WEB_LOGIN=False)
        self.sessions = SimpleNamespace(safe_remove_session=Mock())
        self.web_login = SimpleNamespace(init=AsyncMock())
        self.load_plugins = AsyncMock()
        self.start_client = AsyncMock()
        self.install = Mock()
        sys.modules["pagermaid"]._runtime_backend = self.backend
        imports = {
            "pagermaid.common.reload": SimpleNamespace(load_all=self.load_plugins),
            "pagermaid.config": SimpleNamespace(Config=self.config),
            "pagermaid.dependence": SimpleNamespace(scheduler=self.scheduler),
            "pagermaid.services": SimpleNamespace(bot=self.bot),
            "pagermaid.static": SimpleNamespace(working_dir=str(Path.cwd())),
            "pagermaid.utils": SimpleNamespace(
                SessionFileManager=self.sessions, lang=str, logs=Mock()
            ),
            "pagermaid.web": SimpleNamespace(web=self.web),
            "pagermaid.web.api.web_login": SimpleNamespace(web_login=self.web_login),
            "pagermaid_compat.dispatcher": SimpleNamespace(install=self.install),
            "pyromod.methods.sign_in_qrcode": SimpleNamespace(
                start_client=self.start_client
            ),
        }
        stack.enter_context(patch.dict(sys.modules, imports))
        stack.enter_context(patch.object(sys, "path", sys.path.copy()))
        self.app = importlib.import_module("pagermaid.__main__")
        self.signals = stack.enter_context(patch.object(self.app, "signal_fn"))

    async def test_shutdown_drains_in_flight_operation(self):
        started, cleaned = asyncio.Event(), asyncio.Event()

        async def pending():
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                cleaned.set()

        task = asyncio.create_task(
            self.app._wait_or_shutdown(pending(), self.web.shutdown_event)
        )
        try:
            await asyncio.wait_for(started.wait(), 2)
            self.web.shutdown_event.set()
            self.assertEqual(await asyncio.wait_for(task, 2), (False, None))
            self.assertTrue(cleaned.is_set())
            self.assertFalse(
                await asyncio.wait_for(
                    self.app._sleep_for_retry(120, self.web.shutdown_event), 2
                )
            )
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    async def test_idle_leaves_reconnects_to_the_single_authorized_monitor(self):
        for web_login in (False, True):
            self.config.WEB_ENABLE = self.config.WEB_LOGIN = web_login
            stop = asyncio.Event()
            waiter = asyncio.create_task(self.app.idle(stop))
            await asyncio.sleep(0)
            self.assertFalse(waiter.done())
            self.bot.connect.assert_not_awaited()
            stop.set()
            await asyncio.wait_for(waiter, 2)
        delay, delays = 5, []
        for _ in range(7):
            delays.append(delay)
            delay = self.app._next_delay(delay)
        self.assertEqual(delays, [5, 10, 20, 40, 80, 120, 120])

    async def test_sdk_cleanup_can_exceed_deadline_without_holding_the_loop(self):
        started, cancelled, release = asyncio.Event(), asyncio.Event(), asyncio.Event()

        async def stubborn():
            started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                cancelled.set()
                await release.wait()

        pending = asyncio.create_task(stubborn())
        await started.wait()
        try:
            deadline = asyncio.get_running_loop().time() + 0.02
            await asyncio.wait_for(
                self.app._close_before(pending, deadline, "test SDK"), 1
            )
            await asyncio.wait_for(cancelled.wait(), 1)
            self.assertFalse(pending.done())
        finally:
            release.set()
            await pending

    async def test_console_login_retries_before_loading_plugins_once(self):
        self.start_client.side_effect = [TimeoutError(), None]
        with patch.object(
            self.app, "_sleep_for_retry", AsyncMock(return_value=True)
        ) as retry:
            await self.app.console_bot(self.web.shutdown_event)
        retry.assert_awaited_once_with(5, self.web.shutdown_event)
        self.assertEqual(self.start_client.await_count, 2)
        self.backend.current_user.assert_awaited_once_with(self.bot)
        self.assertIs(self.bot.me, self.owner)
        self.load_plugins.assert_awaited_once_with()
        self.sessions.safe_remove_session.assert_not_called()

    async def test_invalid_login_and_bot_account_release_the_session(self):
        self.start_client.side_effect = InvalidSession
        with self.assertRaises(SystemExit):
            await self.app.console_bot(self.web.shutdown_event)
        self.start_client.side_effect = None
        self.backend.current_user.return_value = SimpleNamespace(is_bot=True)
        with self.assertRaises(SystemExit):
            await self.app.console_bot(self.web.shutdown_event)
        self.assertEqual(self.sessions.safe_remove_session.call_count, 2)
        self.load_plugins.assert_not_awaited()

    async def test_web_login_uses_one_dispatcher_and_closes_its_services(self):
        self.config.WEB_ENABLE = self.config.WEB_LOGIN = True
        self.web.web_server = SimpleNamespace(shutdown=AsyncMock())
        self.web.web_server_task = asyncio.create_task(asyncio.Event().wait())

        def deliver_signal(signum, handler):
            if signum == self.app.SIGTERM:
                handler(signum, None)

        self.signals.side_effect = deliver_signal
        self.backend.close.side_effect = ConnectionError("already disconnected")
        await asyncio.wait_for(self.app.main(), 2)
        self.backend.run.assert_called_once()
        self.assertIs(self.backend.run.call_args.args[0], self.bot)
        self.backend.prepare_loop.assert_called_once_with(self.bot)
        self.install.assert_called_once_with(self.bot)
        self.web.start.assert_awaited_once_with()
        self.web_login.init.assert_awaited_once_with()
        self.start_client.assert_not_awaited()
        self.scheduler.start.assert_called_once_with()
        self.scheduler.shutdown.assert_called_once_with(wait=False)
        self.backend.close.assert_awaited_once_with(self.bot)
        self.assertTrue(self.web.shutdown_event.is_set())
        self.assertTrue(self.web.web_server_task.cancelled())
        self.web.web_server.shutdown.assert_awaited_once_with()

    async def test_web_start_failure_still_closes_scheduler_and_client(self):
        self.web.start.side_effect = OSError("port unavailable")
        with self.assertRaisesRegex(OSError, "port unavailable"):
            await self.app.main()
        self.scheduler.shutdown.assert_called_once_with(wait=False)
        self.backend.close.assert_awaited_once_with(self.bot)
        self.start_client.assert_not_awaited()
        self.load_plugins.assert_not_awaited()
