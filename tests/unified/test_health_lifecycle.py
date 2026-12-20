"""The application owns exactly one post-authorization liveness controller."""

import asyncio
import sys
import unittest
from contextlib import ExitStack
from types import SimpleNamespace
from unittest.mock import Mock, patch

from pagermaid_compat import connection_health, watchdog
from pagermaid_compat.health import RuntimeHealth
from pagermaid_compat.health_settings import DEFAULTS


class RuntimeHealthTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.guard = RuntimeHealth()
        self.stop = asyncio.Event()
        self.primary = SimpleNamespace(me=None)
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.arm = stack.enter_context(patch.object(watchdog, "arm"))
        self.disarm = stack.enter_context(patch.object(watchdog, "disarm"))
        self.reboot = stack.enter_context(patch.object(watchdog, "restart"))
        stack.enter_context(
            patch.dict(
                sys.modules,
                {
                    "pagermaid.config": SimpleNamespace(
                        Config=SimpleNamespace(HEALTH=dict(DEFAULTS))
                    ),
                    "pagermaid.utils": SimpleNamespace(logs=Mock()),
                },
            )
        )
        self.guard.attach(self.primary, self.stop)
        self.addAsyncCleanup(self.guard.close)

    async def test_delayed_web_login_and_repeated_loads_start_only_one_monitor(self):
        self.guard.authorized(self.primary)
        self.arm.assert_not_called()
        self.assertIsNone(self.guard.connection_task)
        entered = asyncio.Event()

        async def monitor(primary, stop, options, restart):
            self.assertIs(primary, self.primary)
            self.assertIs(stop, self.stop)
            entered.set()
            await stop.wait()
            restart("ignore-after-deliberate-shutdown")

        with patch.object(connection_health, "monitor", monitor):
            self.primary.me = object()
            self.guard.authorized(self.primary)
            first = self.guard.connection_task
            self.guard.authorized(self.primary)
            self.assertIs(first, self.guard.connection_task)
            await asyncio.wait_for(entered.wait(), 1)
            self.arm.assert_called_once()
            self.stop.set()
            await asyncio.wait_for(first, 1)
            self.reboot.assert_not_called()

    async def test_managed_stop_refuses_a_stubborn_monitor_and_restores_one_after_drain(self):
        started, cancelling, release, resumed = (asyncio.Event() for _ in range(4))
        monitors = []

        async def supervise(primary, stop, settings):
            monitors.append(asyncio.current_task())
            if len(monitors) == 1:
                started.set()
                try:
                    await stop.wait()
                except asyncio.CancelledError:
                    cancelling.set()
                    await release.wait()
                    raise
            else:
                resumed.set()
                await stop.wait()

        sdk_calls = []
        async def manage():
            async with self.guard.managed_stop(self.primary):
                sdk_calls.append("entered")

        self.primary.me = object()
        with (
            patch.object(self.guard, "_watch_connection", supervise),
            patch.object(self.guard, "_monitor_drain_timeout", 0.02),
        ):
            self.guard.authorized(self.primary)
            first = self.guard.connection_task
            await asyncio.wait_for(started.wait(), 1)
            attempt = asyncio.create_task(manage())
            try:
                await asyncio.wait_for(cancelling.wait(), 1)
                done, _ = await asyncio.wait({attempt}, timeout=0.5)
                self.assertIn(attempt, done, "cancellation-resistant monitor held the handoff")
                with self.assertRaises(ConnectionError):
                    attempt.result()
                self.guard.authorized(self.primary)
                with self.assertRaises(ConnectionError):
                    await manage()
                self.assertEqual(sdk_calls, [])
                self.assertIs(self.guard.connection_task, first)
                self.assertFalse(first.done())
                self.assertTrue(self.guard.armed)
                self.disarm.assert_not_called()

                release.set()
                await asyncio.wait_for(resumed.wait(), 1)
                self.guard.authorized(self.primary)
                self.assertTrue(first.cancelled())
                self.assertEqual(monitors, [first, self.guard.connection_task])
                self.arm.assert_called_once()

                # Its parent task can finish before an SDK operation relinquishes the DC.
                with patch.object(connection_health, "owns_operations", return_value=True):
                    with self.assertRaises(ConnectionError):
                        await manage()
                await asyncio.sleep(0)
                self.assertEqual(sdk_calls, [])
                self.assertTrue(monitors[1].cancelled())
                self.assertIs(monitors[2], self.guard.connection_task)
                self.disarm.assert_not_called()

                async with self.guard.managed_stop(self.primary):
                    self.assertTrue(monitors[-1].done())
                    self.assertIsNone(self.guard.connection_task)
                    self.primary.me = None
                    await asyncio.sleep(0)
                    self.assertTrue(self.guard.armed)
                    self.disarm.assert_not_called()
                await asyncio.sleep(0)
                self.disarm.assert_called_once()
                self.arm.assert_called_once()
                self.assertFalse(self.guard.armed)
                self.assertIsNone(self.guard.connection_task)
                self.assertEqual(len(monitors), 3)
            finally:
                # Even a failing implementation can finish its late cancellation.
                release.set()
                self.stop.set()
                await asyncio.gather(attempt, first, *monitors, return_exceptions=True)

    async def test_late_monitor_cleanup_cannot_restart_a_stopping_application(self):
        started, draining, release = (asyncio.Event() for _ in range(3))

        async def supervise(primary, stop, settings):
            started.set()
            try:
                await stop.wait()
            finally:
                draining.set()
                await release.wait()
                raise RuntimeError("synthetic late monitor error")

        async def manage():
            async with self.guard.managed_stop(self.primary):
                self.fail("management entered while the monitor was draining")

        self.primary.me = object()
        with patch.object(self.guard, "_watch_connection", supervise):
            self.guard.authorized(self.primary)
            original = self.guard.connection_task
            await asyncio.wait_for(started.wait(), 1)
            handoff = asyncio.create_task(manage())
            try:
                await asyncio.wait_for(draining.wait(), 1)
                handoff.cancel()
                done, _ = await asyncio.wait({handoff}, timeout=0.5)
                self.assertIn(handoff, done)
                self.assertTrue(handoff.cancelled())
                self.assertIs(self.guard.connection_task, original)
                self.disarm.assert_not_called()
                self.guard.begin_stopping()
                release.set()
                await asyncio.wait({original}, timeout=1)
                await asyncio.sleep(0)
                self.assertTrue(original.done())
                self.assertIsNone(self.guard.connection_task)
                self.assertFalse(self.guard.armed)
                self.arm.assert_called_once()
                self.disarm.assert_called_once()
            finally:
                release.set()
                self.stop.set()
                await asyncio.gather(handoff, original, return_exceptions=True)

    async def test_revoked_auth_waits_for_a_new_authorization(self):
        rejected, resumed = asyncio.Event(), asyncio.Event()
        calls = []

        async def monitor(primary, stop, options, restart):
            calls.append(primary.me)
            if len(calls) == 1:
                rejected.set()
            else:
                resumed.set()
                await stop.wait()

        with (
            patch.object(connection_health, "monitor", monitor),
            patch.object(
                connection_health,
                "snapshot",
                return_value={"state": "authorization_required"},
            ),
        ):
            self.primary.me = object()
            self.guard.authorized(self.primary)
            await asyncio.wait_for(rejected.wait(), 1)
            await asyncio.sleep(0.02)
            self.assertEqual(len(calls), 1)
            self.primary.me = object()
            self.guard.authorized(self.primary)
            await asyncio.wait_for(resumed.wait(), 1)
            self.assertEqual(len(calls), 2)
            self.assertIsNot(calls[0], calls[1])
            self.arm.assert_called_once()
            self.reboot.assert_not_called()
