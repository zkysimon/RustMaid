"""Cooperative plugin deadlines, isolated synchronous calls and JSON diagnostics.

Config.HEALTH sets callback_timeout (120 seconds) for filters, observers and
hooks, and command_timeout (3600 seconds) for recognized owner-command bodies.
Zero disables that plugin deadline. Native SDK checks still precede invocation.
A callback may mark itself _pagermaid_long_running for owner-initiated work such
as an outgoing media upload. Nested hooks use their own budgets; a caller with
overlapping nested operations has an additional wall-clock limit of twice its
budget. Waiting for a dependency or a congested pool never quarantines its caller.

A timeout isolates that owner for min(60, callback_timeout or 60) seconds and
until its actual work exits. Reload permits replacement code while retaining
old work. Two uncooperative generations of the same owner exhaust its retries.
The guard permits max(32, 8 * W) active and as many waiting calls with W SDK
workers. One owner can take at most half the active capacity.

After 50 ms an awaited passive filter or callback can hand its exact packet off
and reserve one of the existing readers for owner updates and conversation
replies. Ordinary inputs stay in their FIFO, with one extra ordinary packet
allowed to test whether other work can progress. There are at most W slow
packet leases and max(1, W // 2) per owner, plus that single probe.
An admitted long command can also hand its packet off after 50 ms.
There are max(2, W) long packet slots and as many waiting slots; at most half
of each can belong to one owner. Repeated submissions of an already saturated
command are counted as overload. A different command can still run in the
foreground under the passive budget. The stop sentinel allows at most one
second to drain and one second to cancel, each bounded by the passive budget.

Guarded SDK and asyncio default-executor jobs use B = max(2, min(32, W))
concurrent calls, at most half per owner. There are at most 2 * B daemon threads
including replacements for stranded threads and one dependent thread per call.
The sync queue holds at most 4 * B submissions, and at most B per owner. Idle
threads exit after 30 seconds. The SDK's original executor stays available.
"""

import asyncio
import logging
import math
import sys
import threading
import weakref
from collections import Counter, deque
from concurrent.futures import Future
from contextlib import contextmanager, nullcontext
from contextvars import ContextVar, copy_context
from functools import partial, wraps
from time import monotonic

from .health_settings import DEFAULTS

log = logging.getLogger(__name__)
SKIPPED = object()
_FOREGROUND = object()
_HANDOFF_DELAY = 0.05
_current = ContextVar("pagermaid_guarded_plugin_call", default=None)
_packet = ContextVar("pagermaid_worker_packet", default=None)
_epoch = ContextVar("pagermaid_packet_generation", default=None)
_latest = None
_standalone = None


def _settings():
    module = sys.modules.get("pagermaid.config")
    config = getattr(getattr(module, "Config", None), "HEALTH", None)
    if not isinstance(config, dict):
        config = {}

    def seconds(key, default):
        value = config.get(key, default)
        if (
            isinstance(value, (int, float))
            and math.isfinite(value)
            and not isinstance(value, bool)
            and value >= 0
        ):
            return float(value)
        return float(default)

    return seconds("callback_timeout", DEFAULTS["callback_timeout"]), seconds(
        "command_timeout", DEFAULTS["command_timeout"]
    )


def _label(name):
    # Never format a plugin object, exception, filter, message or closure value.
    return (
        ".".join(part for part in name.split(".") if part.isidentifier())[:120]
        or "handler"
    )


_ADAPTERS = {
    "pagermaid.listener",
    "pagermaid_compat.modify.listener",
    "pagermaid_compat.modify.utils.listener",
}


def _declared_owner(source, depth=0):
    marker = getattr(source, "__dict__", {}).get("_pagermaid_owner")
    if marker is not None:
        return marker
    # Already-registered v1.5 listener wrappers can predate ownership metadata.
    # Read only these known adapter bindings, never arbitrary plugin closures.
    if (
        depth < 2
        and getattr(source, "__module__", None) in _ADAPTERS
        and getattr(source, "__closure__", None)
    ):
        cells = dict(zip(source.__code__.co_freevars, source.__closure__))
        if "func" in cells:
            command = cells["func"].cell_contents
            target = getattr(command, "__dict__", {}).get("_pgp_func__")
            if target is not None:
                return target
        if "function" in cells:
            return cells["function"].cell_contents
        if "handler" in cells:
            inner = cells["handler"].cell_contents
            if inner is not source:
                return _declared_owner(inner, depth + 1)
    return source


class Owner:
    __slots__ = ("key", "label", "plugin", "source")

    def __init__(self, source, registration=None):
        self.source = source
        marker = getattr(registration, "__dict__", {}).get("_pagermaid_owner")
        target = marker if marker is not None else _declared_owner(source)
        if isinstance(target, partial):
            target = target.func
        if isinstance(target, str):
            module, name = target, target
        else:
            module = getattr(target, "__module__", "") or type(target).__module__
            name = getattr(target, "__qualname__", "") or type(target).__qualname__
        parts = module.split(".") if isinstance(module, str) else []
        external = len(parts) > 1 and parts[0] == "plugins"
        self.plugin = False
        if external or isinstance(target, str):
            stem = parts[1] if external else target
            self.key = stem
            # The import loader and native watchdog also accept hyphenated and
            # numeric plugin filenames. Keep distinct keys for unusual names.
            self.plugin = 0 < len(stem) <= 64 and all(
                c.isalnum() or c in "_-" for c in stem
            )
            self.label = stem if self.plugin else "plugin"
        else:
            self.key = id(source)
            self.label = _label(".".join([*parts, name]))


def owner_of(callback, registration=None):
    return callback if isinstance(callback, Owner) else Owner(callback, registration)


class _Congested(Exception):
    """The bounded plugin executor has no queue space for this submission."""


class _Isolated(Exception):
    """This queued job belongs to an owner that has since timed out."""


class _Threads:
    """Submit only guarded work here. Uncancellable threads retain their permits."""

    def __init__(self, workers):
        self.base = max(2, min(32, workers))
        self.condition = threading.Condition()
        self.pending = deque()
        self.running = {}
        self.count = 0

    def _eligible(self, run, active):
        if run in active:
            # A synchronous plugin can call an async SDK operation which itself
            # needs an executor thread for file I/O. Reserve one such dependency.
            return active[run] < 2
        return (
            len(active) < self.base
            and sum(other.owner.key == run.owner.key for other in active)
            < self.base // 2
        )

    def wake(self):
        with self.condition:
            active = Counter(run for run in self.running.values() if not run.abandoned)
            slots = 2 * self.base
            if (
                self.pending
                and self.count < min(slots, len(self.running) + len(self.pending))
                and any(self._eligible(job[0], active) for job in self.pending)
            ):
                self.count += 1
                threading.Thread(
                    target=self._worker, name="PagerMaid-plugin", daemon=True
                ).start()
            self.condition.notify_all()

    def quarantine(self, run):
        with self.condition:
            for job in tuple(self.pending):
                other, future = job[:2]
                if (
                    other.owner.key == run.owner.key
                    and other.generation is run.generation
                ):
                    self.pending.remove(job)
                    if future.set_running_or_notify_cancel():
                        other.rejected = True
                        future.set_exception(_Isolated())

    def submit(self, run, fn, args, kwargs):
        with self.condition:
            if (
                run.abandoned
                or run.finished
                or (
                    run.owner.key in run.health.quarantine
                    and run.generation is run.health.generation_for(run.owner.key)
                )
            ):
                raise _Isolated()
            self.pending = deque(job for job in self.pending if not job[1].cancelled())
            same = sum(job[0].owner.key == run.owner.key for job in self.pending)
            if len(self.pending) >= 4 * self.base or same >= self.base:
                raise _Congested()
            future = Future()
            run.threads.add(future)
            future.add_done_callback(run.thread_finished)
            self.pending.append((run, future, copy_context(), fn, args, kwargs))
            self.wake()
            return future

    def _take(self):
        active = Counter(run for run in self.running.values() if not run.abandoned)
        for job in tuple(self.pending):
            run, future = job[:2]
            if future.cancelled():
                self.pending.remove(job)
            elif self._eligible(run, active):
                self.pending.remove(job)
                if future.set_running_or_notify_cancel():
                    self.running[future] = run
                    return job
        return None

    def _worker(self):
        with self.condition:
            try:
                while True:
                    job = self._take()
                    if job is None:
                        if not self.condition.wait(
                            timeout=None if self.pending else 30
                        ):
                            return
                        continue
                    self.condition.release()
                    try:
                        self._execute(*job)
                    finally:
                        self.condition.acquire()
                        self.running.pop(job[1], None)
                        del job
                        self.wake()
            finally:
                self.count -= 1
                self.wake()

    @staticmethod
    def _execute(run, future, context, fn, args, kwargs):
        try:
            result = context.run(fn, *args, **kwargs)
        except BaseException as error:  # noqa: BLE001 - transfer the original thread exception.
            future.set_exception(error)
        else:
            future.set_result(result)


class _Run:
    def __init__(self, health, owner, generation, duration, foreground, passive):
        self.health = health
        self.owner = owner
        self.generation = generation
        self.foreground = foreground
        self.passive = passive
        self.packet = _packet.get() if passive else None
        self.passive_timer = None
        self.loop = asyncio.get_running_loop()
        self.expired = self.loop.create_future()
        self.remaining = duration if duration else None
        self.children = 0
        self.task = None
        self.threads = set()
        self.finished = self.abandoned = self.stalled = self.rejected = False
        self.arm()
        # Independently bounded nested hooks can overlap. They must never keep
        # their caller's packet alive indefinitely by continuously pausing it.
        self.wall_deadline = self.started + 2 * duration if duration else None
        self.ceiling = None

    def expire(self, reason):
        if (
            self.finished
            and not self.abandoned
            and any(not f.done() for f in tuple(self.threads))
        ):
            # A synchronous SDK job submitted without awaiting its result is
            # still owned by this operation, even after the callback returns.
            self.health.timed_out(self, reason)
        elif not self.expired.done():
            self.expired.set_result(reason)

    def stop_timer(self):
        if self.passive_timer is not None:
            self.passive_timer.cancel()
        if self.timer is not None:
            self.timer.cancel()
        if self.ceiling is not None:
            self.ceiling.cancel()
        self.expired.cancel()

    def offer_handoff(self):
        if (
            not self.finished
            and not self.abandoned
            and self.task is not None
            and not self.task.done()
        ):
            self.health.handoff_passive(self.packet, self.owner.key)

    def arm(self):
        if self.packet is not None and self.health.can_handoff(self.packet):
            self.passive_timer = self.loop.call_later(
                _HANDOFF_DELAY, self.offer_handoff
            )
        self.started = self.loop.time()
        self.timer = (
            None
            if self.remaining is None
            else self.loop.call_later(self.remaining, self.expire, "owner")
        )

    @contextmanager
    def child(self):
        # A hook owns its own deadline. Its caller is awaiting that hook.
        self.children += 1
        if self.children == 1 and self.passive_timer is not None:
            self.passive_timer.cancel()
        if self.ceiling is None and self.wall_deadline is not None:
            self.ceiling = self.loop.call_at(self.wall_deadline, self.expire, "wall")
        if self.children == 1 and self.timer is not None:
            self.timer.cancel()
            self.remaining = max(0, self.remaining - (self.loop.time() - self.started))
        try:
            yield
        finally:
            self.children -= 1
            if not self.children and not self.finished and not self.expired.done():
                self.arm()

    def thread_finished(self, future):
        with self.health.pool.condition:
            self.threads.discard(future)
        loop = self.loop if not self.loop.is_closed() else self.health.loop
        if loop is not None and not loop.is_closed():
            try:
                loop.call_soon_threadsafe(self.health.reap, self)
            except RuntimeError:
                pass  # The next binding reaps completions racing loop shutdown.

    def abandon(self):
        self.abandoned = True
        if self.task is not None:
            self.task.cancel()
        for future in tuple(self.threads):
            future.cancel()  # Running synchronous work remains charged until it exits.
        self.health.pool.wake()


class Packet:
    """The primary worker can hand off this exact packet after command admission."""

    def __init__(self, health, reader):
        self.health = health
        self.reader = reader
        self.released = asyncio.get_running_loop().create_future()
        self.active = False
        self.timer = None

    async def dispatch(self, function, *args):
        token = _packet.set(self)
        self.active = True
        try:
            return await function(*args)
        finally:
            self.active = False
            _packet.reset(token)
            if self.timer is not None:
                self.timer.cancel()
            self.health.completed_packets += 1
            self.health.release_packet(self)

    def handoff(self):
        if not self.released.done():
            self.released.set_result(None)
            self.health.wake_reader()


class PluginHealth:
    def __init__(self, primary):
        self.primary = primary
        self.loop = None
        workers = getattr(primary, "workers", 1)
        self.workers = max(1, workers) if isinstance(workers, int) else 1
        self.callback_timeout, self.command_timeout = _settings()
        self.long_limit = max(2, self.workers)
        self.run_limit = max(32, 8 * self.workers)
        self.pool = _Threads(self.workers)
        self.runs = set()
        self.call_waiters = 0
        self.quarantine = {}
        self.generation = object()
        self.owner_generations = {}
        self.active_packets = {}
        self.waiting_packets = {}
        self.slow_packets = {}
        self.probe_packet = self.reserve_reader = None
        self.readers = set()
        self.signals = {}
        self.timeouts = self.overloaded = self.completed_calls = (
            self.completed_packets
        ) = 0

    def bind_loop(self, loop):
        if loop is not self.loop:
            if self.loop is not None and self.loop.is_closed():
                self.signals.clear()
                for run in tuple(self.runs):
                    self.reap(run)
            self.loop = loop

    def worker_started(self, workers, reader):
        self.readers.add(reader)
        self.bind_loop(asyncio.get_running_loop())
        if workers != self.workers:
            self.workers = max(1, workers)
            self.long_limit = max(2, self.workers)
            self.run_limit = max(32, 8 * self.workers)
            with self.pool.condition:
                self.pool.base = max(2, min(32, self.workers))
                self.pool.wake()

    def generation_for(self, key):
        return self.owner_generations.get(key, self.generation)

    @contextmanager
    def packet_generation(self):
        token = _epoch.set((self, self.generation, self.owner_generations))
        try:
            yield
        finally:
            _epoch.reset(token)

    def _notify(self, kind):
        signal = self.signals.pop(kind, None)
        if signal is not None:
            signal.set()

    def _signal(self, kind):
        signal = self.signals.get(kind)
        if signal is None:
            signal = self.signals[kind] = asyncio.Event()
        return signal

    def wake_reader(self):
        self._notify("input")

    async def wait_for_input(self):
        await self._signal("input").wait()

    def worker_stopped(self, reader):
        self.readers.discard(reader)
        if self.reserve_reader is reader:
            self.reserve_reader = next(iter(self.readers), None)
            self.wake_reader()

    def can_handoff(self, packet):
        return (
            packet.active
            and packet.health is self
            and packet.reader in self.readers
            and packet not in self.active_packets
            and packet not in self.waiting_packets
            and packet not in self.slow_packets
            and packet is not self.probe_packet
        )

    def handoff_passive(self, packet, key):
        if not self.can_handoff(packet) or len(self.slow_packets) >= self.workers:
            return
        if sum(owner == key for owner in self.slow_packets.values()) >= max(
            1, self.workers // 2
        ):
            return
        self.slow_packets[packet] = key
        if self.reserve_reader is None:
            self.reserve_reader = packet.reader
        packet.handoff()
        self.wake_reader()

    def release_packet(self, packet):
        slow = self.slow_packets.pop(packet, None)
        probe = packet is self.probe_packet
        if probe:
            self.probe_packet = None
        if slow is not None or probe:
            if not self.slow_packets and self.probe_packet is None:
                self.reserve_reader = None
            self.wake_reader()
        active = self.active_packets.pop(packet, None)
        waiting = self.waiting_packets.pop(packet, None)
        if active is not None or waiting is not None:
            self._notify("packet")

    def _space(self, holders, key):
        return (
            len(holders) < self.long_limit
            and sum(op[0] == key for op in holders.values()) < self.long_limit // 2
        )

    def _can_start(self, packet, key):
        if not self._space(self.active_packets, key):
            return False
        for older, (waiting_key, _) in self.waiting_packets.items():
            if older is packet:
                break
            if self._space(self.active_packets, waiting_key):
                return False
        return True

    async def admit_command(self, packet, owner):
        if (
            packet is None
            or not packet.active
            or packet.health is not self
            or packet in self.active_packets
        ):
            return True
        key = owner.key
        operation = (key, id(owner.source))
        if not self._can_start(packet, key) and not self._space(
            self.waiting_packets, key
        ):
            if (
                operation not in self.active_packets.values()
                and operation not in self.waiting_packets.values()
            ):
                return _FOREGROUND
            self.overloaded += 1
            return False
        # Fast commands normally finish within this turn sequence; the worker
        # resumes the input queue for long operations and conversation replies.
        if packet.timer is None:
            packet.timer = asyncio.get_running_loop().call_later(
                _HANDOFF_DELAY, packet.handoff
            )
        deadline = monotonic() + (self.command_timeout or DEFAULTS["command_timeout"])
        try:
            while not self._can_start(packet, key):
                if not packet.active:
                    return True
                self.waiting_packets[packet] = operation
                try:
                    await asyncio.wait_for(
                        self._signal("packet").wait(), max(0, deadline - monotonic())
                    )
                except asyncio.TimeoutError:
                    self.overloaded += 1
                    return False
            self.active_packets[packet] = operation
            return True
        finally:
            if self.waiting_packets.pop(packet, None) is not None:
                self._notify("packet")

    def _blocked(self, owner):
        block = self.quarantine.get(owner.key)
        if block is None:
            return False
        if monotonic() < block[1] or any(
            run.stalled
            and run.owner.key == owner.key
            and run.generation is self.generation_for(owner.key)
            for run in self.runs
        ):
            return True
        del self.quarantine[owner.key]
        return False

    def reap(self, run):
        if not run.finished or (run.task is not None and not run.task.done()):
            return
        # Do not retain a finished callback's result or traceback behind a
        # stranded thread. The actual futures keep their own independent ledger.
        run.task = None
        if run.threads or run not in self.runs:
            return
        self.runs.remove(run)
        run.stop_timer()
        if run.stalled:
            self._blocked(run.owner)
        self._notify("call")

    def suppressed(self, owner, generation=None):
        if self._blocked(owner):
            return True
        stranded = {
            run.generation
            for run in self.runs
            if run.abandoned and run.owner.key == owner.key
        }
        return (generation or self.generation_for(owner.key)) in stranded or len(
            stranded
        ) >= 2

    def _room(self, key):
        return (
            len(self.runs) < self.run_limit
            and sum(run.owner.key == key for run in self.runs) < self.run_limit // 2
        )

    async def _wait_for_room(self, key):
        # Admission is bounded independently of time spent executing user code.
        # A caller which never started cannot be responsible for a stall.
        if self.call_waiters >= self.run_limit:
            return False
        due = monotonic() + (self.callback_timeout or DEFAULTS["callback_timeout"])
        self.call_waiters += 1
        try:
            while not self._room(key):
                try:
                    await asyncio.wait_for(
                        self._signal("call").wait(), max(0, due - monotonic())
                    )
                except asyncio.TimeoutError:
                    return False
            return True
        finally:
            self.call_waiters -= 1

    async def call(
        self, owner, factory, command, *, isolate_cancel=False, packet_epoch=True
    ):
        self.bind_loop(asyncio.get_running_loop())
        owner = owner_of(owner)
        parent = _current.get()
        if parent is not None and parent.abandoned:
            return SKIPPED
        if parent is not None and parent.finished:
            parent = None
        captured = _epoch.get()
        generation = (
            captured[2].get(owner.key, captured[1])
            if packet_epoch and captured is not None and captured[0] is self
            else self.generation_for(owner.key)
        )
        if self.suppressed(owner, generation):
            return SKIPPED
        # Do not let repeated reloads reproduce a cancellation-resistant job.
        # A fresh generation still has room to replace one stranded invocation.
        with parent.child() if parent is not None else nullcontext():
            admission = (
                await self.admit_command(_packet.get(), owner) if command else True
            )
            if not admission:
                return SKIPPED
            if not self._room(owner.key) and not await self._wait_for_room(owner.key):
                self.overloaded += 1
                return SKIPPED
            if self.suppressed(owner, generation):
                return SKIPPED
            budget = self.command_timeout if command else self.callback_timeout
            foreground = admission is _FOREGROUND
            if foreground:
                budget = self.callback_timeout or DEFAULTS["callback_timeout"]
            return await self._invoke(
                owner,
                generation,
                factory,
                budget,
                isolate_cancel,
                foreground,
                not command,
            )

    async def _invoke(
        self, owner, generation, factory, duration, isolate_cancel, foreground, passive
    ):
        run = _Run(self, owner, generation, duration, foreground, passive)
        _route_default_executor(run.loop)
        self.runs.add(run)

        async def execute():
            token = _current.set(run)
            try:
                if owner.plugin:
                    from .attribution import run_owned

                    result = await run_owned(owner.label, factory)
                else:
                    result = await factory()
                return True, result
            except BaseException as error:  # noqa: BLE001 - preserve the exact caller-visible exception.
                # A child Task must return control signals to its caller, including
                # SystemExit, rather than raising them out of the asyncio runner.
                return False, error
            finally:
                _current.reset(token)

        run.task = run.loop.create_task(execute())
        run.task.add_done_callback(lambda _: self.reap(run))
        try:
            try:
                done, _ = await asyncio.wait(
                    (run.task, run.expired), return_when=asyncio.FIRST_COMPLETED
                )
            except asyncio.CancelledError:
                run.abandon()
                raise
            if run.task in done:
                if run.task.cancelled() and isolate_cancel:
                    return SKIPPED
                ok, result = run.task.result()
                if ok:
                    return result
                if isinstance(result, _Isolated) or (
                    isolate_cancel and isinstance(result, asyncio.CancelledError)
                ):
                    return SKIPPED
                if isinstance(result, _Congested):
                    self.overloaded += 1
                    return SKIPPED
                raise result

            self.timed_out(run, run.expired.result())
            return SKIPPED
        finally:
            run.finished = True
            self.completed_calls += 1
            if run.abandoned or not any(not f.done() for f in tuple(run.threads)):
                run.stop_timer()
            self.reap(run)

    def timed_out(self, run, reason):
        owner = run.owner
        work = [future for future in tuple(run.threads) if not future.done()]
        if not run.rejected:
            if (
                run.foreground
                or (work and not any(future.running() for future in work))
                or reason == "wall"
            ):
                self.overloaded += 1
            else:
                run.stalled = True
                self.timeouts += 1
                if run.generation is self.generation_for(owner.key):
                    delay = min(60.0, self.callback_timeout or 60.0)
                    self.quarantine[owner.key] = (owner, monotonic() + delay)
                    self.pool.quarantine(run)
                    # Release peers already waiting on the same faulty passive
                    # hook/filter, including other packet workers. Explicit
                    # commands retain their separately admitted execution time.
                    for other in tuple(self.runs):
                        if (
                            other is not run
                            and other.passive
                            and not other.finished
                            and other.owner.key == owner.key
                            and other.generation is run.generation
                        ):
                            other.rejected = True
                            other.expire("isolated")
                    run.loop.call_later(delay + 0.01, self._blocked, owner)
                log.warning("Plugin timed out: %s", owner.label)
        run.abandon()
        run.stop_timer()

    def reset(self, owner=None):
        if owner is None:
            self.generation = object()
            self.owner_generations = {}
            self.quarantine.clear()
        else:
            key = owner_of(owner).key
            self.quarantine.pop(key, None)
            self.owner_generations = self.owner_generations | {key: object()}
        self.callback_timeout, self.command_timeout = _settings()
        self._notify("call")
        self._notify("packet")

    def report(self):
        blocks = self.quarantine.copy()
        queue = getattr(
            getattr(self.primary, "dispatcher", None), "updates_queue", None
        )
        with self.pool.condition:
            threads = sum(not future.done() for future in self.pool.running)
            queued_threads = sum(not job[1].done() for job in self.pool.pending)
            runs = []
            for run in tuple(self.runs):
                task = run.task
                if (task is not None and not task.done()) or any(
                    not f.done() for f in tuple(run.threads)
                ):
                    runs.append(run)
        quarantined = sorted(
            owner.label
            for key, (owner, until) in blocks.items()
            if monotonic() < until
            or any(
                r.stalled
                and r.owner.key == key
                and r.generation is self.generation_for(key)
                for r in runs
            )
        )
        return {
            "queue": queue.qsize() if queue is not None else 0,
            "active": sorted({r.owner.label for r in runs if not r.abandoned}),
            "stalled": sorted({r.owner.label for r in runs if r.abandoned}),
            "quarantined": quarantined,
            "active_calls": len(runs),
            "waiting_calls": self.call_waiters,
            "long_packets": len(self.active_packets),
            "slow_packets": len(self.slow_packets),
            "ordinary_probes": int(self.probe_packet is not None),
            "waiting_commands": len(self.waiting_packets),
            "threads": threads,
            "queued_threads": queued_threads,
            "timeouts": self.timeouts,
            "overloaded": self.overloaded,
            "completed_calls": self.completed_calls,
            "completed_packets": self.completed_packets,
        }


def in_callback(primary):
    """Whether the caller is executing this primary's guarded callback or packet."""
    packet = _packet.get()
    if packet is not None and packet.active and packet.health.primary is primary:
        return True
    run = _current.get()
    return run is not None and run.health.primary is primary and not run.finished


def for_client(primary=None):
    global _latest, _standalone
    if primary is None:
        run = _current.get()
        if run is not None:
            return run.health
        live = _latest() if _latest is not None else None
        if live is not None:
            return live
        if _standalone is None:
            _standalone = PluginHealth(None)
        return _standalone
    state = vars(primary).get("_pagermaid_plugin_health")
    if state is None:
        state = primary._pagermaid_plugin_health = PluginHealth(primary)
        _latest = weakref.ref(state)
    return state


def _route_default_executor(loop):
    original = loop.run_in_executor
    if getattr(original, "_pagermaid_guarded", False):
        return

    @wraps(original)
    def run_in_executor(executor, func, *args):
        run = _current.get()
        if executor is None and run is not None and (not run.finished or run.abandoned):
            future = run.health.pool.submit(run, func, args, {})
            return asyncio.wrap_future(future, loop=loop)
        return original(executor, func, *args)

    run_in_executor._pagermaid_guarded = True
    loop.run_in_executor = run_in_executor


def submit_plugin_work(primary, submit, fn, args, kwargs):
    run = _current.get()
    if (
        run is not None
        and run.health.primary is primary
        and (not run.finished or run.abandoned)
    ):
        return run.health.pool.submit(run, fn, args, kwargs)
    return submit(fn, *args, **kwargs)


async def guarded_call(primary, owner, factory, *, command=False):
    """Run an awaitable factory, returning SKIPPED for an isolated invocation."""
    packet = _packet.get()
    return await for_client(primary).call(
        owner, factory, command, isolate_cancel=packet is not None and packet.active
    )


async def run_hook(hook, invoke, phase):
    """Guard hook argument preparation and invocation as one passive operation."""
    value = await for_client().call(hook, invoke, False, packet_epoch=False)
    return None if value is SKIPPED else value


def snapshot(primary=None):
    """A detached, JSON-serializable diagnostic snapshot containing no event data."""
    return for_client(primary).report()


def reset(primary=None, owner=None):
    """Start a new admission generation; surviving old work stays accounted for."""
    for_client(primary).reset(owner)


health_snapshot = snapshot
reset_health = reset
