"""Soak a single production worker and the Pyrogram and Telethon plugin views offline.

With the product dependencies and native extension installed, run
    python tests/unified/soak.py
    python tests/unified/soak.py --updates 30000 --windows 12 --quiet 30

Updates count mixed background messages. Each burst also carries two uniquely
addressed sentinel commands. Quiet intervals have no synthetic input. All
latencies use real monotonic time from submission to the primary client's RPC.
"""

import argparse
import asyncio
import gc
import math
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import weakref
from collections import Counter
from collections.abc import Mapping
from dataclasses import dataclass, replace
from pathlib import Path
from time import perf_counter
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
if not __package__:
    sys.path.insert(0, str(HERE))
    from offline import GROUP, OWNER, PEER, STRANGER, product
else:
    from .offline import GROUP, OWNER, PEER, STRANGER, product

BURST = 32
MIB = 1024 * 1024

# These handlers live only inside the disposable plugin directory.
# The test can release either gate even if the worker under test is broken.
PYRO_FAULT = """
hold_entered = asyncio.Event()
hold_release = asyncio.Event()

@listener(command="soakhold", ignore_edited=True)
async def soak_hold(message: Message):
    hold_entered.set()
    await hold_release.wait()
"""

MODIFY_FAULT = """
import asyncio

from telethon import events
from pagermaid import bot
from pagermaid.listener import listener

cancel_calls = 0
command_cancels = 0
stuck_entered = asyncio.Event()
stuck_release = asyncio.Event()
stuck_cancelled_at = None

@bot.on(events.NewMessage(incoming=True, pattern="^soak stuck$"))
async def soak_stuck(event):
    global stuck_cancelled_at
    stuck_entered.set()
    try:
        await stuck_release.wait()
    except asyncio.CancelledError:
        stuck_cancelled_at = asyncio.get_running_loop().time()
        raise

@bot.on(events.NewMessage(incoming=True, pattern="^soak cancel$"))
async def soak_cancel(event):
    global cancel_calls
    cancel_calls += 1
    raise asyncio.CancelledError("synthetic plugin cancellation")

@listener(command="soakchildcancel", ignore_edited=True)
async def soak_child_cancel(context):
    global command_cancels
    command_cancels += 1
    child = asyncio.create_task(asyncio.sleep(60))
    child.cancel()
    await child

@bot.on(events.NewMessage(outgoing=True, pattern=r"^-soakready (.+)$"))
async def soak_ready(event):
    await event.edit("Ready " + event.pattern_match[1])
"""


def stage(args, *, capture_output=False):
    import yaml

    with patch.object(sys, "path", [str(ROOT / "tests/compat"), *sys.path]):
        from compare import child_environment

    with tempfile.TemporaryDirectory(prefix="pagermaid-soak-") as name:
        directory = Path(name).resolve()
        (directory / "data").mkdir()
        settings = yaml.safe_load((ROOT / "config.gen.yml").read_text(encoding="utf-8"))
        # Only this child handles synthetic callbacks. Connection-probe behavior is
        # tested separately, and this fixture has no authenticated network session.
        timeout = (
            90 + args.windows * (args.quiet + 5 * args.deadline) + args.updates / 8
        )
        settings.setdefault("health", {}).update(
            callback_timeout=1,
            command_timeout=30,
            watchdog_timeout=0,
            probe_interval=math.ceil(timeout + 60),
        )
        (directory / "data/config.yml").write_text(
            yaml.safe_dump(settings), encoding="utf-8"
        )
        shutil.copytree(ROOT / "languages/built-in", directory / "languages/built-in")
        plugins = directory / "plugins"
        plugins.mkdir()
        (plugins / "__init__.py").touch()
        for leaf, extra in (("remember.py", PYRO_FAULT), ("recall.py", "")):
            source = (HERE / "fixtures" / leaf).read_text(encoding="utf-8")
            (plugins / leaf).write_text(source + "\n" + extra, encoding="utf-8")
        # Quarantining a timed-out plugin must still leave both sentinel plugins usable.
        (plugins / "soakfault.py").write_text(MODIFY_FAULT, encoding="utf-8")
        return subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                "-u",
                "-X",
                "utf8",
                str(Path(__file__).resolve()),
                "--instance",
                "--updates",
                str(args.updates),
                "--windows",
                str(args.windows),
                "--quiet",
                str(args.quiet),
                "--deadline",
                str(args.deadline),
            ],
            cwd=directory,
            env=child_environment(directory),
            stdin=subprocess.DEVNULL,
            capture_output=capture_output,
            encoding="utf-8",
            errors="replace",
            check=False,
            timeout=timeout,
        )


class WorkerReceipts(Mapping):
    """offline.Stream counts calls per ID. One FIFO worker needs only a high-water mark."""

    def __init__(self):
        self.last = 0

    def __iter__(self):
        return iter(range(1, self.last + 1))

    def __len__(self):
        return self.last

    def __getitem__(self, number):
        return int(1 <= number <= self.last)

    def __setitem__(self, number, count):
        assert (number, count) == (self.last + 1, 1), (
            f"Duplicate, missing or reordered dispatch: saw {number} after {self.last}"
        )
        self.last = number


@dataclass(frozen=True)
class Message:
    text: str
    reply: str | None = None
    sender: int = OWNER
    chat: int = PEER
    edited: bool = False
    sentinel: bool = False


def sentinels(label, *, modify=True):
    return [
        Message(f",stamp {label}-p", f"Pyro stamp {label}-p", sentinel=True),
        Message(
            f"-stamp {label}-m",
            f"{'Modify' if modify else 'Pyro'} stamp {label}-m",
            sentinel=True,
        ),
    ]


# Sudo users must pass both list membership and the route's own permission.
WORKLOAD = (
    Message("ordinary incoming", sender=PEER),
    Message(",stamp work{}", "Pyro stamp work{}", edited=True),
    Message("/modify:stamp work{}", "Modify stamp work{}", sender=PEER),
    Message("-stamp work{}", chat=-GROUP),
    Message("/pyro:stamp work{}", sender=PEER),
    Message("ordinary edit", sender=PEER, edited=True),
    Message("-stamp work{}", "Modify stamp work{}"),
    Message("/modify:stamp work{}", sender=STRANGER, chat=STRANGER),
    Message(",stamp work{}", chat=-GROUP, edited=True),
    Message("ordinary outgoing"),
    Message("/stamp work{}", sender=PEER),
    Message("ordinary group message", sender=PEER, chat=-GROUP),
)


def workload(index):
    template = WORKLOAD[index % len(WORKLOAD)]
    return replace(
        template,
        text=template.text.format(index),
        reply=template.reply.format(index) if template.reply else None,
    )


class Replies:
    """Append-only RPC sink for offline.Telegram. Retain expectations for one burst."""

    def __init__(self, deadline):
        self.deadline = deadline
        self.total = self.sentinels = 0
        self.expected = {}
        self.error = None
        self.last_sentinel = 0.0
        self.window_ms = Counter()
        self.max_ms = 0.0

    def __len__(self):
        return self.total

    def append(self, query):
        from pyrogram import raw

        self.total += 1
        when = asyncio.get_running_loop().time()
        match = self.expected.pop(query.message, None)
        # Do not raise inside plugin code: its exception handlers can send a
        # diagnostic edit and obscure the first unexpected RPC.
        if match is None:
            self.error = self.error or f"Unexpected or duplicate RPC {query.message!r}"
            return
        number, spec, submitted = match
        if spec.sender == OWNER:
            valid = (
                isinstance(query, raw.functions.messages.EditMessage)
                and query.id == number
            )
        else:
            valid = (
                isinstance(query, raw.functions.messages.SendMessage)
                and getattr(query.reply_to, "reply_to_msg_id", None) == number
            )
        if not valid or getattr(query.peer, "user_id", None) != spec.chat:
            self.error = (
                self.error
                or f"Wrong peer, operation or message ID for {spec.text!r}: {query}"
            )
        if spec.sentinel:
            self.sentinels += 1
            self.last_sentinel = when
            ms = 1000 * (when - submitted)
            self.max_ms = max(self.max_ms, ms)
            self.window_ms[math.ceil(ms)] += 1
            if ms > self.deadline * 1000:
                self.error = self.error or f"Sentinel {spec.text!r} took {ms:.1f} ms"

    def verify(self):
        assert not self.error, self.error
        assert not self.expected, f"Missing exact RPCs: {list(self.expected)}"

    def latency(self):
        rank = math.ceil(0.95 * sum(self.window_ms.values()))
        count = 0
        for ms, hits in sorted(self.window_ms.items()):
            count += hits
            if count >= rank:
                break
        else:
            raise AssertionError("Window had no sentinel RPCs")
        maximum = self.max_ms
        self.window_ms.clear()
        self.max_ms = 0.0
        return ms, maximum


class Traffic:
    def __init__(self, stream, deadline):
        from pagermaid.web import web

        self.shutdown = web.shutdown_event
        self.stream = stream
        self.deadline = deadline
        self.queue = stream.primary.dispatcher.updates_queue
        self.peak_queue = self.max_drain_ms = 0
        self.replies = stream.telegram.sent = Replies(deadline)
        stream.calls = WorkerReceipts()
        self.last_submit = 0.0

    async def submit(self, messages):
        from pyrogram import raw

        loop = asyncio.get_running_loop()
        stream = self.stream
        first = stream.next_id + 1
        updates = []
        for number, spec in enumerate(messages, first):
            peer = (
                raw.types.PeerChat(chat_id=-spec.chat)
                if spec.chat < 0
                else raw.types.PeerUser(user_id=spec.chat)
            )
            updates.append(
                stream.telegram.message(
                    number, spec.text, spec.sender, peer, edited=spec.edited
                )
            )
        stream.next_id += len(updates)
        # The same peer changes its name throughout the run. Obsolete metadata
        # must not accumulate simply because the process stayed alive.
        stream.telegram.users[1].first_name = f"Guest {first}"
        packet = stream.telegram.envelope(updates, stream.next_id)
        self.last_submit = loop.time()
        for update, spec in zip(packet.updates, messages, strict=True):
            number = update.message.id
            stream.pending[number] = loop.create_future(), update
            if spec.reply is not None:
                assert spec.reply not in self.replies.expected
                self.replies.expected[spec.reply] = number, spec, self.last_submit
        await stream.primary.handle_updates(packet)
        self.peak_queue = max(self.peak_queue, self.queue.qsize())

    async def drain(self):
        pending = self.stream.pending
        futures = [future for future, _ in pending.values()]
        _, left = await asyncio.wait(futures, timeout=self.deadline)
        assert not left, (
            f"Dispatch deadline {self.deadline}s exceeded; {len(left)} dispatches unfinished, "
            f"queue={self.queue.qsize()}, missing RPCs={list(self.replies.expected)}"
        )
        for future, update in pending.values():
            try:
                future.result()
            except asyncio.CancelledError as exc:
                # The runner may cancel this individual packet. The two following
                # sentinels must still complete on the original live worker.
                if update.message.message not in ("soak cancel", "-soakchildcancel"):
                    raise AssertionError(
                        f"Unexpected cancelled dispatch for {update.message.id}"
                    ) from exc
        self.replies.verify()
        assert not self.shutdown.is_set(), (
            f"Application shut down while handling {[update.message.message for _, update in pending.values()]}"
        )
        assert self.queue.empty(), f"Worker left {self.queue.qsize()} queued updates"
        pending.clear()
        elapsed = asyncio.get_running_loop().time() - self.last_submit
        self.max_drain_ms = max(self.max_drain_ms, elapsed * 1000)

    async def send(self, messages):
        await self.submit(messages)
        await self.drain()


def registrations(stream, view, services):
    from pyrogram.handlers import ErrorHandler

    from pagermaid.static import all_permissions, help_messages, hook_functions

    dispatcher = stream.primary.dispatcher
    pyro = [h for group in dispatcher.groups.values() for h in group]
    tele = view.list_event_handlers()
    assert len({id(h) for h in pyro}) == len(pyro), "Duplicate Pyrogram handler"
    assert len({(id(cb), id(builder)) for cb, builder in tele}) == len(tele), (
        "Duplicate Telethon registration"
    )
    _, slots, _ = dispatcher._pagermaid_subscriptions.snapshot()
    # Check the live compiled registry against both actual SDK registries.
    expected = Counter(
        ("pyro", id(h), id(None)) for h in pyro if not isinstance(h, ErrorHandler)
    )
    expected.update(("modify", id(builder), id(cb)) for cb, builder in tele)
    assert (
        Counter((sdk, id(handler), id(cb)) for sdk, _, handler, cb in slots) == expected
    )
    return (
        len(pyro),
        len(tele),
        len(slots),
        len(help_messages),
        len(all_permissions),
        sum(map(len, hook_functions.values())),
        len(services.scheduler.get_jobs()),
    )


def active_claims():
    from pagermaid._dispatch import _owners
    from pagermaid.static import read_context

    return set(_owners), set(read_context)


async def faults(traffic, label):
    loop = asyncio.get_running_loop()
    pyro, culprit = sys.modules["plugins.remember"], sys.modules["plugins.soakfault"]
    before = culprit.cancel_calls
    await traffic.send(
        [Message("soak cancel", sender=PEER), *sentinels(label + "-cancel")]
    )
    assert culprit.cancel_calls == before + 1, (
        "Cancellation fault never entered the callback"
    )
    before = culprit.command_cancels
    await traffic.send([Message("-soakchildcancel")])
    assert culprit.command_cancels == before + 1, (
        "Command cancellation fault was skipped"
    )
    await traffic.send(sentinels(label + "-child"))

    await traffic.submit([Message(",soakhold")])
    try:
        await asyncio.wait_for(pyro.hold_entered.wait(), traffic.deadline)
        key = (PEER, traffic.stream.next_id)
        assert active_claims() == ({key}, {key}), (
            "Slow command never held its message claim"
        )
        await traffic.submit(sentinels(label + "-held"))
        await asyncio.sleep(0.06)
        released = loop.time()
    finally:
        pyro.hold_release.set()
    await traffic.drain()
    slow_ms = max(0.0, traffic.replies.last_sentinel - released) * 1000
    assert active_claims() == (set(), set()), "Released handler retained a claim"

    await traffic.submit([Message("soak stuck", sender=PEER)])
    try:
        await asyncio.wait_for(culprit.stuck_entered.wait(), traffic.deadline)
        await traffic.submit(sentinels(label + "-stuck"))
        # No synthetic release on the success path. Production must time out
        # the plugin, run its cleanup, and service the queued sentinel commands.
        await traffic.drain()
        assert culprit.stuck_cancelled_at is not None, (
            "The stuck callback did not receive cancellation"
        )
        stuck_ms = (
            max(0.0, traffic.replies.last_sentinel - culprit.stuck_cancelled_at) * 1000
        )
    finally:
        culprit.stuck_release.set()

    assert max(slow_ms, stuck_ms) <= traffic.deadline * 1000, (
        "Post-fault reply deadline exceeded"
    )
    # Issue new commands after cleanup too, in case previously queued work was
    # allowed to finish while further admission or the worker itself stopped.
    await traffic.send(sentinels(label + "-recovered"))
    fresh_ms = (traffic.replies.last_sentinel - traffic.last_submit) * 1000
    return max(slow_ms, stuck_ms, fresh_ms)


def disk_bytes():
    return sum(path.stat().st_size for path in Path.cwd().rglob("*") if path.is_file())


async def checkpoint(stream, view):
    import psutil

    from pagermaid_compat import plugin_health

    # Let completed callbacks and queued wakeups release their final references.
    await asyncio.sleep(0)
    gc.collect()
    health = plugin_health.snapshot(stream.primary)
    counters = (
        "active_calls",
        "long_packets",
        "waiting_commands",
        "threads",
        "queued_threads",
    )
    assert not any(health[key] for key in counters), (
        f"Guarded work did not drain: {health}"
    )
    workers = stream.primary.dispatcher.handler_worker_tasks
    assert len(workers) == 1 and not workers[0].done(), (
        "Lost the sole production worker"
    )
    assert active_claims() == (set(), set()), (
        f"Retained message claims: {active_claims()}"
    )
    cache = stream.primary.message_cache
    assert len(cache) <= cache.capacity, f"Message cache exceeded {cache.capacity}"
    entities = len(view.session._entities), len(view._mb_entity_cache)
    assert max(entities) <= 4, (
        f"Metadata retained old revisions of our four peers: {entities}"
    )
    tasks = Counter(task.get_coro().__qualname__ for task in asyncio.all_tasks())
    return tasks, psutil.Process().memory_info().rss, disk_bytes(), len(cache), entities


async def instance(args):
    if (
        not sys.flags.isolated
        or Path.cwd() == ROOT
        or Path.cwd() != Path(os.environ["TMPDIR"]).resolve()
    ):
        raise RuntimeError(
            "Use the top-level soak command to stage an isolated account"
        )
    if sys.platform == "win32":
        # SDK platform discovery can fall back to the local ver command.
        platform.uname()
    async with product(ROOT) as (stream, view, services):
        from pagermaid.group_manager import Permission, add_permission_for_user
        from pagermaid.utils import lang

        assert sys.modules["plugins.remember"].bot is stream.primary
        assert sys.modules["plugins.recall"].bot is view and view is not stream.primary
        services.sqlite["sudo_enable"] = True
        services.sqlite["sudo_list"] = [PEER]
        services.sqlite["ignore_groups.sub"] = [-GROUP]
        add_permission_for_user(str(PEER), Permission("plugins.stamp"))
        baseline = registrations(stream, view, services)
        traffic = Traffic(stream, args.deadline)
        await traffic.send(
            [Message("-soakready startup", "Ready startup"), *sentinels("startup")]
        )
        traffic.replies.latency()  # The startup probe is outside measurement windows.
        tasks0, rss0, disk0, cache0, _ = await checkpoint(stream, view)
        start = perf_counter()
        index = 0
        warm = None
        print(
            f"One production worker; {args.updates} mixed updates, {args.windows} windows, "
            f"{args.quiet:g}s idle/window, {args.deadline:g}s sentinel deadline",
            flush=True,
        )
        for window in range(1, args.windows + 1):
            started = perf_counter()
            label = f"w{window}"
            retired = {
                name: weakref.ref(sys.modules[f"plugins.{name}"].notice)
                for name in ("remember", "recall")
            }
            before = traffic.replies.total
            before_sentinels = traffic.replies.sentinels
            traffic.peak_queue = traffic.max_drain_ms = 0
            stop = args.updates * window // args.windows
            while index < stop:
                size = min(BURST, stop - index)
                messages = [workload(n) for n in range(index, index + size)]
                pyro_ping, modify_ping = sentinels(f"{label}-b{index}")
                messages.insert(size // 2, pyro_ping)
                messages.append(modify_ping)
                await traffic.send(messages)
                index += size

            await asyncio.sleep(args.quiet)
            await traffic.send(sentinels(label + "-wake"))
            recovery_ms = await faults(traffic, label)
            await traffic.send(
                [Message(",reload", lang("reload_ok")), *sentinels(label + "-reload")]
            )
            await traffic.send([Message(f"-soakready {label}", f"Ready {label}")])
            assert registrations(stream, view, services) == baseline, (
                "Hot reload changed the registry"
            )
            for action in ("disable", "enable"):
                reply = f"{lang('apt_plugin')} recall {lang('apt_' + action)}"
                await traffic.send([Message(f"-apt {action} recall", reply)])
                enabled = action == "enable"
                state = registrations(stream, view, services)
                if enabled:
                    assert state == baseline, (
                        f"Re-enable did not restore the registry: {state} vs {baseline}"
                    )
                else:
                    assert state[1] < baseline[1] and state[2] < baseline[2]
                    await traffic.send([Message("-recall disabled")])
                await traffic.send(sentinels(f"{label}-{action}", modify=enabled))

            tasks, rss, disk, cache, entities = await checkpoint(stream, view)
            assert not [name for name, ref in retired.items() if ref() is not None], (
                "Retired callbacks survived reload and collection"
            )
            assert tasks == tasks0, f"Live task counts changed: {tasks} vs {tasks0}"
            assert registrations(stream, view, services) == baseline
            assert not stream.pending and not traffic.replies.expected
            # Allow space for genuine SDK cache entries. After the first complete
            # window also check against a process that has already reloaded and
            # serviced both fault paths. RSS includes native allocations.
            for base_rss, base_cache in [(rss0, cache0), warm or (rss, cache)]:
                budget = 20 * MIB + max(0, cache - base_cache) * 32 * 1024
                assert rss - base_rss <= budget, (
                    f"RSS grew by {(rss - base_rss) / MIB:.1f} MiB (budget {budget / MIB:.1f})"
                )
            warm = warm or (rss, cache)
            assert disk - disk0 <= 16 * MIB, (
                f"Disposable account grew by {(disk - disk0) / MIB:.1f} MiB"
            )
            assert traffic.peak_queue >= 2, "No actual update backlog was exercised"
            p95, maximum = traffic.replies.latency()
            print(
                f"Window {window}/{args.windows} {perf_counter() - started:.2f}s | "
                f"RPCs {traffic.replies.total - before} ({traffic.replies.sentinels - before_sentinels} sentinels) | sentinel P95 <= {p95} ms, max {maximum:.1f} ms, "
                f"after fault {recovery_ms:.1f} ms | queue {traffic.peak_queue}->0, "
                f"max drain {traffic.max_drain_ms:.1f} ms | live tasks {sum(tasks.values())}, claims 0, "
                f"handlers Pyro/Modify/slots {baseline[:3]} | cache messages {cache}/{stream.primary.message_cache.capacity}, "
                f"entity rows/update peers {entities} | RSS {rss / MIB:.1f} MiB, disk {disk / MIB:.2f} MiB",
                flush=True,
            )
        elapsed = perf_counter() - start
    # The shared fixture has now checked its socket/subprocess audit log,
    # constructor counts, authorization storage and final per-ID dispatch tally.
    print(
        f"Soak passed in {elapsed:.2f}s: {index} mixed inputs, "
        f"{stream.next_id} total updates, {traffic.replies.total} exact outbound RPCs "
        f"including {traffic.replies.sentinels} sentinel replies; {args.windows} reload/disable/enable cycles.",
        flush=True,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--updates",
        type=int,
        default=10000,
        help="mixed background updates, excluding probes",
    )
    parser.add_argument("--windows", type=int, default=8)
    parser.add_argument(
        "--quiet", type=float, default=6, help="seconds without input per window"
    )
    parser.add_argument(
        "--deadline",
        type=float,
        default=6,
        help="wall-clock reply/dispatch deadline in seconds",
    )
    parser.add_argument("--instance", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if (
        args.windows < 1
        or args.updates < len(WORKLOAD) * args.windows
        or not math.isfinite(args.quiet)
        or args.quiet < 0
        or not math.isfinite(args.deadline)
        or args.deadline <= 1
    ):
        parser.error(
            "Require at least 12 mixed updates/window, nonnegative quiet, and a deadline >1s"
        )
    if args.instance:
        asyncio.run(instance(args))
    else:
        sys.exit(stage(args).returncode)
