"""Fault injection through real registered handlers and the single offline update queue."""

import asyncio
import json
import subprocess
import sys
import threading
import unittest
from pathlib import Path
from time import monotonic
from unittest.mock import AsyncMock, patch

from pyrogram import Client, filters, raw, types
from pyrogram.handlers import ErrorHandler, MessageHandler, RawUpdateHandler
from telethon import events
from telethon.tl import types as tl

from pagermaid_compat import dispatcher, plugin_health
from pagermaid_compat.transport import get_client


def owned(name):
    def register(fn):
        fn.__module__ = f"plugins.{name}"
        return fn

    return register


class StalledPluginTests(unittest.IsolatedAsyncioTestCase):
    timeout = 0.12

    async def asyncSetUp(self):
        self.options = patch.object(
            plugin_health, "_settings", return_value=(self.timeout, 3.0)
        )
        self.options.start()
        self.addCleanup(self.options.stop)
        self.workers = []
        self.releases = []
        self.users = {42: raw.types.User(id=42, first_name="Peer")}
        self.seen = asyncio.Queue()

    async def start(self, count=1):
        self.primary = Client(
            "offline", api_id=1, api_hash="offline", in_memory=True, workers=count
        )
        self.addCleanup(self.primary.executor.shutdown)
        self.primary.me = types.User(id=7, is_self=True, first_name="Owner")
        self.primary.invoke = AsyncMock(
            side_effect=AssertionError("unexpected Telegram RPC")
        )
        self.sdk = self.primary.dispatcher
        self.view = get_client(self.primary)
        dispatcher.install(self.primary)
        self.primary.skip_updates = (
            True  # exercise the SDK queue without a network gap recovery
        )
        await self.sdk.start()
        self.workers = tuple(self.sdk.handler_worker_tasks)
        self.assertEqual(len(self.workers), count)

    async def asyncTearDown(self):
        for gate in self.releases:
            gate.set()
        if self.workers:
            if self.sdk.handler_worker_tasks:
                await asyncio.wait_for(self.sdk.stop(), timeout=4)
            self.primary.invoke.assert_not_awaited()

    def queue(self, number, text="ordinary", *, outgoing=False):
        peer = raw.types.PeerUser(user_id=42)
        message = raw.types.Message(
            id=number,
            date=1,
            peer_id=peer,
            from_id=peer,
            message=text,
            out=outgoing,
            restriction_reason=[],
        )
        packet = raw.types.UpdateNewMessage(message=message, pts=number, pts_count=1)
        self.sdk.enqueue(packet, users=self.users, chats={})

    def healthy(self):
        @owned("healthy")
        async def answer(client, message):
            self.seen.put_nowait(message.id)

        self.primary.add_handler(MessageHandler(answer), 50)

    async def next_id(self):
        return await asyncio.wait_for(self.seen.get(), timeout=3)

    async def test_one_worker_recovers_after_filter_then_retries_its_owner(self):
        await self.start()
        release = asyncio.Event()
        self.releases.append(release)
        called = []

        @owned("filter_plugin")
        async def delayed(_, client, message):
            await release.wait()
            return True

        @owned("observer")
        async def observer(client, message):
            called.append(message.id)

        self.primary.add_handler(MessageHandler(observer, filters.create(delayed)), 0)
        self.healthy()
        started = monotonic()
        self.queue(1, "private content must never appear in diagnostics")
        self.queue(2, ",ping", outgoing=True)
        self.assertCountEqual([await self.next_id(), await self.next_id()], [1, 2])
        elapsed = monotonic() - started
        self.assertLess(elapsed, 1.5)
        report = plugin_health.snapshot(self.primary)
        self.assertEqual(report["quarantined"], ["filter_plugin"])
        self.assertEqual(report["timeouts"], 1)
        self.assertNotIn("private content", json.dumps(report))
        self.assertEqual(called, [])
        self.assertFalse(self.workers[0].done())
        release.set()
        await asyncio.sleep(self.timeout + 0.03)
        self.queue(3)
        self.assertEqual(await self.next_id(), 3)
        self.assertEqual(called, [3])
        self.assertEqual(plugin_health.snapshot()["quarantined"], [])

    async def test_resistant_raw_callback_is_bounded_across_flood_and_reloads(self):
        await self.start()
        release = asyncio.Event()
        self.releases.append(release)
        starts = []

        @owned("raw_observer")
        async def broken(client, update, users, chats):
            starts.append(update.message.id)
            while not release.is_set():
                try:
                    await release.wait()
                except asyncio.CancelledError:
                    continue

        handler = RawUpdateHandler(broken)
        self.primary.add_handler(handler, 0)
        self.healthy()
        self.queue(1)
        self.assertEqual(await self.next_id(), 1)
        for number in range(2, 12):
            self.queue(number)
        self.assertEqual([await self.next_id() for _ in range(10)], list(range(2, 12)))
        self.assertEqual(starts, [1])
        self.assertEqual(plugin_health.snapshot()["stalled"], ["raw_observer"])
        plugin_health.reset()
        self.queue(12)
        self.assertEqual(await self.next_id(), 12)
        for number in range(13, 17):
            plugin_health.reset()
            self.queue(number)
            self.assertEqual(await self.next_id(), number)
        self.assertEqual(starts, [1, 12])
        self.assertEqual(plugin_health.snapshot()["active_calls"], 2)
        release.set()
        await asyncio.sleep(0.02)
        self.primary.remove_handler(handler, 0)

        @owned("raw_observer")
        async def fixed(client, update, users, chats):
            starts.append(update.message.id)

        self.primary.add_handler(RawUpdateHandler(fixed), 0)
        plugin_health.reset()
        self.queue(17)
        self.assertEqual(await self.next_id(), 17)
        self.assertEqual(starts[-1], 17)
        self.assertFalse(plugin_health.snapshot()["stalled"])

    async def test_two_workers_and_saturated_sdk_executor_still_run_healthy_sync_work(
        self,
    ):
        await self.start(2)
        release = threading.Event()
        self.releases.append(release)
        # Fill even the original SDK executor. A timed-out synchronous plugin
        # must not leave unrelated sync filters queued behind one wedged thread.
        native_jobs = [self.primary.executor.submit(release.wait, 4) for _ in range(2)]
        calls = []
        loop = asyncio.get_running_loop()

        @owned("stuck_thread")
        def stuck(client, update, users, chats):
            calls.append(update.message.id)
            release.wait(4)

        @owned("sync_healthy")
        def delivered(client, update, users, chats):
            loop.call_soon_threadsafe(self.seen.put_nowait, update.message.id)

        self.primary.add_handler(RawUpdateHandler(stuck), 0)
        self.primary.add_handler(RawUpdateHandler(delivered), 1)
        self.queue(1)
        self.queue(2)
        self.assertCountEqual([await self.next_id(), await self.next_id()], [1, 2])
        for i in range(3, 8):
            self.queue(i)
        self.assertCountEqual([await self.next_id() for _ in range(5)], range(3, 8))
        self.assertEqual(len(calls), 1)

        async def only_stranded_thread():
            while plugin_health.snapshot()["threads"] != 1:
                await asyncio.sleep(0.005)

        await asyncio.wait_for(only_stranded_thread(), timeout=1)
        report = plugin_health.snapshot()
        self.assertEqual(report["quarantined"], ["stuck_thread"])
        self.assertEqual(report["stalled"], ["stuck_thread"])
        self.assertEqual(report["threads"], 1)
        self.assertFalse(any(job.done() for job in native_jobs))
        self.assertTrue(all(not task.done() for task in self.workers))

    async def test_awaited_telethon_callback_and_escaped_cancellation_leave_worker_alive(
        self,
    ):
        await self.start()

        @owned("slow_tele")
        async def stuck(event):
            await asyncio.Event().wait()

        @owned("cancelled")
        async def cancel(event):
            raise asyncio.CancelledError

        stuck._priority = cancel._priority = 0
        self.view.add_event_handler(stuck, events.NewMessage(pattern="^slow$"))
        self.view.add_event_handler(cancel, events.NewMessage(pattern="^cancel$"))
        self.healthy()
        self.queue(1, "slow")
        self.queue(2, "cancel")
        self.queue(3, ",ping", outgoing=True)
        self.assertCountEqual([await self.next_id() for _ in range(3)], [1, 2, 3])
        self.assertFalse(self.workers[0].done())
        self.assertEqual(plugin_health.snapshot()["timeouts"], 1)

    async def test_owner_command_passes_a_blocked_incoming_burst_at_default_timeout(
        self,
    ):
        await self.start(1)
        self.options.stop()
        plugin_health.reset(self.primary)
        health = plugin_health.for_client(self.primary)
        self.assertEqual((health.callback_timeout, health.command_timeout), (120, 3600))
        gate = asyncio.Event()
        self.releases.append(gate)
        entered = asyncio.Event()
        probe_entered = asyncio.Event()
        replies = asyncio.Queue()
        last = asyncio.Event()
        started, finished, tails = [], [], []
        burst = 96

        @owned("incoming_observer")
        async def observe(event):
            started.append(event.id)
            entered.set()
            if len(started) == 2:
                probe_entered.set()
            await gate.wait()
            finished.append(event.id)
            if event.id % 2:
                raise events.StopPropagation

        @owned("reply")
        async def ping(client, message):
            replies.put_nowait((message.id, monotonic()))

        @owned("tail")
        async def tail(client, message):
            tails.append(message.id)
            if message.id == burst:
                last.set()

        observe._priority = -10
        self.view.add_event_handler(observe, events.NewMessage(incoming=True))
        handler = MessageHandler(ping, filters.regex("^,ping$"))
        handler._pagermaid_route = ("ping", ",")
        self.primary.add_handler(handler, 0)
        self.primary.add_handler(MessageHandler(tail, filters.incoming), 1)
        baseline_tasks = len(asyncio.all_tasks())
        self.queue(1)
        await asyncio.wait_for(entered.wait(), 1)
        for number in range(2, burst + 1):
            self.queue(number)
        before = monotonic()
        self.queue(burst + 1, ",ping", outgoing=True)
        try:
            number, replied = await asyncio.wait_for(replies.get(), timeout=1.5)
            self.assertEqual(number, burst + 1)
            initial_ms = 1000 * (replied - before)
            self.assertLess(initial_ms, 1500)

            await asyncio.wait_for(probe_entered.wait(), timeout=1)
            before = monotonic()
            self.queue(burst + 2, ",ping", outgoing=True)
            number, replied = await asyncio.wait_for(replies.get(), timeout=1.5)
            self.assertEqual(number, burst + 2)
            parked_ms = 1000 * (replied - before)
            self.assertLess(parked_ms, 1500)
            self.assertFalse(gate.is_set())
            self.assertEqual(finished, [])
            self.assertEqual(tails, [])
            self.assertEqual(len(started), 2)
            self.assertEqual(self.sdk.updates_queue.qsize(), burst - 2)
            live_packets = sum(
                task.get_coro().__qualname__ == "Packet.dispatch"
                for task in asyncio.all_tasks()
            )
            self.assertGreaterEqual(live_packets, 2)
            self.assertLessEqual(live_packets, 3)
            self.assertLessEqual(len(asyncio.all_tasks()) - baseline_tasks, 10)
            report = plugin_health.snapshot(self.primary)
            self.assertEqual(report["slow_packets"], 1)
            self.assertEqual(report["ordinary_probes"], 1)
            self.assertLessEqual(report["active_calls"], 3)
            self.assertEqual(report["timeouts"], 0)
            self.assertEqual(report["overloaded"], 0)
            print(
                f"One worker, 120s passive deadline: owner replies in {initial_ms:.1f} ms "
                f"and {parked_ms:.1f} ms with the gate closed; {burst - 2} raw packets queued, "
                f"{live_packets} live packet tasks.",
                flush=True,
            )
        finally:
            gate.set()
        await asyncio.wait_for(last.wait(), 6)
        self.assertCountEqual(started, range(1, burst + 1))
        self.assertCountEqual(finished, range(1, burst + 1))
        self.assertCountEqual(tails, range(2, burst + 1, 2))
        self.assertFalse(self.workers[0].done())
        self.assertEqual(self.sdk.updates_queue.qsize(), 0)

    async def test_passive_native_filter_handoff_also_precedes_an_enqueued_stop(self):
        await self.start()
        self.options.stop()
        plugin_health.reset(self.primary)
        self.assertEqual(plugin_health.for_client(self.primary).callback_timeout, 120)
        gate = asyncio.Event()
        self.releases.append(gate)
        entered = asyncio.Event()
        reply = asyncio.Event()
        rejected_calls = []

        @owned("filter_owner")
        async def waiting_filter(_, client, message):
            entered.set()
            await gate.wait()
            return False

        async def unexpected(client, message):
            rejected_calls.append(message.id)

        @owned("owner_command")
        async def command(event):
            reply.set()

        self.primary.add_handler(
            MessageHandler(
                unexpected, filters.incoming & filters.create(waiting_filter)
            ),
            0,
        )
        self.view.add_event_handler(
            command, events.NewMessage(outgoing=True, pattern="^,ping$")
        )
        self.queue(1)
        await asyncio.wait_for(entered.wait(), 1)
        self.queue(2)
        self.queue(3, ",ping", outgoing=True)
        # This is the SDK stop sentinel. Previously queued owner traffic still
        # has its reserved reader until the sentinel reaches its FIFO position.
        stopping = asyncio.create_task(self.sdk.stop())
        try:
            await asyncio.wait_for(reply.wait(), 1.5)
            self.assertFalse(gate.is_set())
            self.assertEqual(plugin_health.snapshot()["timeouts"], 0)
        finally:
            gate.set()
        await asyncio.wait_for(stopping, 3)
        self.assertEqual(rejected_calls, [])

    async def test_long_owner_conversation_leaves_the_only_worker_free(self):
        await self.start()
        entered = asyncio.Event()
        release = asyncio.Event()
        self.releases.append(release)
        finished = []

        @owned("media")
        async def download(event):
            async with self.view.conversation(tl.InputPeerUser(42, 0)) as conversation:
                entered.set()
                result = await conversation.get_response(event.id, timeout=2)
                await release.wait()
                finished.append(result.id)

        download._pagermaid_route = ("download", ",")
        self.view.add_event_handler(
            download, events.NewMessage(outgoing=True, pattern="^,download$")
        )
        self.healthy()
        self.queue(1, ",download", outgoing=True)
        await asyncio.wait_for(entered.wait(), 2)
        await asyncio.sleep(1.5 * self.timeout)
        self.queue(2, "reply")
        self.assertEqual(await self.next_id(), 2)
        self.queue(3, ",ping", outgoing=True)
        self.assertEqual(await self.next_id(), 3)
        report = plugin_health.snapshot()
        self.assertEqual(report["long_packets"], 1)
        self.assertFalse(report["timeouts"])
        release.set()
        self.assertEqual(await self.next_id(), 1)
        self.assertEqual(finished, [2])

    async def test_overlapping_explicit_jobs_cannot_take_unrelated_packet_capacity(
        self,
    ):
        await self.start()
        release = asyncio.Event()
        self.releases.append(release)
        started = asyncio.Queue()

        @owned("long_job")
        async def job(client, message):
            started.put_nowait(message.id)
            await release.wait()

        handler = MessageHandler(job, filters.regex("^,job$"))
        handler._pagermaid_route = ("job", ",")
        self.primary.add_handler(handler, 0)
        self.healthy()
        for number in range(1, 6):
            self.queue(number, ",job", outgoing=True)
        self.queue(6, ",ping", outgoing=True)
        self.assertEqual(await asyncio.wait_for(started.get(), 2), 1)
        completed = [await self.next_id() for _ in range(4)]
        self.assertCountEqual(completed, (3, 4, 5, 6))
        health = plugin_health.snapshot()
        self.assertEqual((health["long_packets"], health["waiting_commands"]), (1, 1))
        self.assertEqual(health["overloaded"], 3)
        self.assertEqual(health["timeouts"], 0)
        release.set()
        self.assertEqual(await asyncio.wait_for(started.get(), 2), 2)
        self.assertCountEqual([await self.next_id(), await self.next_id()], [1, 2])

    async def test_default_executor_thread_survives_cancellation_and_stays_charged(
        self,
    ):
        await self.start()
        release = threading.Event()
        self.releases.append(release)
        started = []

        @owned("default_thread")
        async def work(event):
            started.append(event.id)
            await asyncio.to_thread(release.wait, 4)

        work._priority = 0
        self.view.add_event_handler(work, events.NewMessage)
        self.healthy()
        self.queue(1)
        self.assertEqual(await self.next_id(), 1)
        # Even once the cooldown elapses, the real thread is still running.
        await asyncio.sleep(self.timeout + 0.02)
        self.queue(2)
        self.assertEqual(await self.next_id(), 2)
        self.assertEqual(started, [1])
        report = plugin_health.snapshot()
        self.assertEqual(report["threads"], 1)
        self.assertEqual(report["stalled"], ["default_thread"])

    async def test_unawaited_sync_submission_keeps_its_original_deadline(self):
        await self.start()
        release = threading.Event()
        self.releases.append(release)
        submitted = []

        @owned("background_file")
        async def submit(client, update, users, chats):
            submitted.append(client.executor.submit(release.wait, 4))

        self.primary.add_handler(RawUpdateHandler(submit), 0)
        self.healthy()
        self.queue(1)
        self.assertEqual(await self.next_id(), 1)
        await asyncio.sleep(self.timeout + 0.04)
        self.queue(2)
        self.assertEqual(await self.next_id(), 2)
        self.assertEqual(len(submitted), 1)
        self.assertFalse(submitted[0].done())
        self.assertEqual(plugin_health.snapshot()["quarantined"], ["background_file"])

    async def test_pyromod_reply_can_use_a_quarantined_message_handler(self):
        if "pyromod.listen" not in sys.modules:
            script = (
                "from tests.adapters.offline import prepare; prepare(); "
                "import pyromod.listen, unittest; unittest.main(module=None)"
            )
            result = await asyncio.to_thread(
                subprocess.run,
                [
                    sys.executable,
                    "-B",
                    "-c",
                    script,
                    f"tests.unified.test_stalled_plugins.StalledPluginTests.{self._testMethodName}",
                ],
                cwd=Path(__file__).resolve().parents[2],
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return
        await self.start()
        entered = []

        @owned("quarantined_handler")
        async def observer(client, message):
            entered.append(message.id)
            await asyncio.Event().wait()

        async def raw_seen(client, update, users, chats):
            self.seen.put_nowait(update.message.id)

        self.primary.add_handler(MessageHandler(observer), 0)
        self.primary.add_handler(RawUpdateHandler(raw_seen), 1)
        self.queue(1)
        self.assertEqual(await self.next_id(), 1)
        reply = asyncio.create_task(
            self.primary.listen(42, filters.regex("^reply$"), timeout=2)
        )
        await asyncio.sleep(0)
        self.queue(2, "reply")
        self.assertEqual((await reply).id, 2)
        self.assertEqual(await self.next_id(), 2)
        self.assertEqual(entered, [1])

    async def test_sync_plugin_can_submit_a_dependent_sdk_job(self):
        await self.start()
        loop = asyncio.get_running_loop()

        @owned("media")
        def callback(client, update, users, chats):
            # A synchronous SDK method can wait for the primary event loop,
            # which in turn needs an executor for a file operation.
            async def sdk_operation():
                return await asyncio.to_thread(lambda: update.message.id)

            number = asyncio.run_coroutine_threadsafe(sdk_operation(), loop).result(
                timeout=1
            )
            loop.call_soon_threadsafe(self.seen.put_nowait, number)

        self.primary.add_handler(RawUpdateHandler(callback), 1)
        self.queue(1)
        self.assertEqual(await self.next_id(), 1)
        self.assertEqual(plugin_health.snapshot()["timeouts"], 0)

    async def test_shared_pattern_match_does_not_promote_a_passive_observer(self):
        await self.start()
        invoked = []

        @owned("command")
        async def command(event):
            invoked.append("command")

        @owned("passive")
        async def passive(event):
            invoked.append("passive")
            await asyncio.Event().wait()

        command._priority, passive._priority = 0, 1
        self.view.add_event_handler(command, events.NewMessage(pattern="^,ping$"))
        self.view.add_event_handler(passive, events.NewMessage)
        self.healthy()
        self.queue(1, ",ping", outgoing=True)
        self.assertEqual(await self.next_id(), 1)
        self.assertEqual(invoked, ["command", "passive"])
        self.assertEqual(plugin_health.snapshot()["quarantined"], ["passive"])

    async def test_nested_hook_timeout_is_charged_only_to_the_hook(self):
        await self.start()

        @owned("slow_hook")
        async def hook():
            await asyncio.Event().wait()

        @owned("caller")
        async def caller():
            await asyncio.sleep(self.timeout * 0.5)
            await plugin_health.run_hook(hook, hook, "command_pre")
            return 123

        result = await plugin_health.guarded_call(self.primary, caller, caller)
        self.assertEqual(result, 123)
        self.assertEqual(plugin_health.snapshot()["quarantined"], ["slow_hook"])

        @owned("stopper")
        async def stop():
            raise events.StopPropagation

        with self.assertRaises(events.StopPropagation):
            await plugin_health.run_hook(stop, stop, "command_pre")

    async def test_error_callback_timeout_and_conversation_custom_filter(self):
        await self.start()

        @owned("error_handler")
        async def error_handler(*args):
            await asyncio.Event().wait()

        @owned("bad")
        async def fail(client, event):
            raise ValueError("test exception")

        @owned("wait_filter")
        async def wait_filter(event):
            await asyncio.Event().wait()

        self.primary.add_handler(MessageHandler(fail, filters.regex("^fail$")), 1)
        self.primary.add_handler(ErrorHandler(error_handler), 1)
        self.healthy()
        async with self.view.conversation(tl.InputPeerUser(42, 0)) as conv:
            wait = asyncio.create_task(
                conv.wait_event(events.NewMessage(func=wait_filter), timeout=2)
            )
            try:
                await asyncio.sleep(0)
                self.queue(1, "fail")
                self.assertEqual(await self.next_id(), 1)
            finally:
                wait.cancel()
                await asyncio.gather(wait, return_exceptions=True)
        self.assertEqual(plugin_health.snapshot()["timeouts"], 2)
        self.queue(2, ",ping", outgoing=True)
        self.assertEqual(await self.next_id(), 2)


if __name__ == "__main__":
    unittest.main()
