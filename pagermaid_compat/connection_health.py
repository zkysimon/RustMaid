"""Monitor the single authorized Pyrogram primary on its owning event loop."""

import asyncio
import logging
from contextlib import nullcontext
from time import time

from pyrogram import errors
from pyrogram.raw.functions.updates import GetState
from pyrogram.raw.types.updates import State

from .health_settings import DEFAULTS

log = logging.getLogger(__name__)
_owner = None

# An SDK restart drains local workers and can make three network attempts. Its
# WEB proxy adds several retried HTTP handshakes and a 30 s welcome per attempt.
# Short probe settings must not turn normal SDK socket budgets into local stalls.
_SDK_DRAIN_GRACE = 60
_SDK_CONNECT_GRACE = 600

# Only fixed diagnostic labels, counters and Unix timestamps reach the web API.
_INITIAL = {
    "state": "inactive",
    "workers": "unobserved",
    "consecutive_failures": 0,
    "reconnect_attempts": 0,
    "last_probe_at": None,
    "last_success_at": None,
    "next_probe_at": None,
    "restart_reason": None,
}


def owns_operations(primary):
    """Whether a monitor still owns a live SDK operation on this primary."""
    return bool(
        _owner is not None
        and _owner.primary is primary
        and (_owner.running or any(not task.done() for task in _owner.pending))
    )


def snapshot():
    """Return an independent, JSON-safe status for the authenticated health API."""
    return (_INITIAL if _owner is None else _owner.status).copy()


class _Stopping(Exception):
    pass


class _Deadline(TimeoutError):
    def __init__(self, task):
        super().__init__()
        self.task = task


class _AuthorizationRequired(Exception):
    pass


class _ClientTransition(Exception):
    pass


class _Monitor:
    def __init__(self, primary, shutdown_event, settings, restart):
        self.primary = primary
        self.shutdown = shutdown_event
        self.restart = restart
        config = DEFAULTS | settings
        self.interval = config["probe_interval"]
        self.timeout = config["probe_timeout"]
        self.threshold = config["probe_failures"]
        self.loop = asyncio.get_running_loop()
        self.status = dict(_INITIAL, state="starting")
        self.pending = set()
        self.running = True
        self.backoff = self.interval
        self.next_probe = 0
        self.probe = None
        self.queue_head = None
        self.worker_failures = 0
        self.sdk_phase = self.sdk_transport = None
        self.sdk_phase_since = 0

    @property
    def stopping(self):
        return self.shutdown.is_set() or getattr(self.primary, "_should_restart", False)

    async def _wait(self, timeout, task=None):
        deadline = self.loop.time() + timeout
        watched = (self.stop_waiter,) if task is None else (self.stop_waiter, task)
        while not self.stopping:
            remaining = deadline - self.loop.time()
            if remaining <= 0:
                return False
            # Some legacy callers only set _should_restart. Check it even during
            # a long handshake, using the same shutdown waiter for the whole run.
            done, _ = await asyncio.wait(
                watched, timeout=min(1, remaining), return_when=asyncio.FIRST_COMPLETED
            )
            if self.stop_waiter in done or self.stopping:
                break
            if task in done:
                return True
        raise _Stopping

    def _finished(self, task):
        self.pending.discard(task)
        if not task.cancelled():
            task.exception()

    async def _call(self, awaitable, timeout, *, finish_on_timeout=False):
        """Race a deadline and shutdown without waiting for SDK cancellation."""
        task = asyncio.ensure_future(awaitable)
        if task not in self.pending:
            self.pending.add(task)
            task.add_done_callback(self._finished)
        expired = False
        try:
            if not await self._wait(timeout, task) or task.cancelled():
                expired = True
                raise _Deadline(task)
            return task.result()
        finally:
            if not task.done() and not (expired and finish_on_timeout):
                task.cancel()

    def _schedule(self, delay):
        self.next_probe = self.loop.time() + delay
        self.status["next_probe_at"] = time() + delay

    def _defer_recovery(self):
        self.backoff = min(self.backoff * 2, max(300, self.interval))
        self._schedule(self.backoff)
        self.status["state"] = "retrying"

    def _stall(self, reason):
        if self.stopping:
            raise _Stopping
        self.status.update(state="stalled", restart_reason=reason)
        log.error("Telegram health requested a coordinated restart (%s)", reason)
        self.restart(reason)

    def _rpc_response(self, error):
        # Even a rejected request proves the primary received a Telegram reply.
        self.status["consecutive_failures"] = 0
        self.backoff = self.interval
        if isinstance(error, errors.Unauthorized):
            raise _AuthorizationRequired
        if isinstance(error, errors.Flood) or getattr(error.raw, "error_code", 0) in {
            -429,
            429,
        }:
            seconds = getattr(error, "seconds", None) or 0
            self._schedule(max(self.interval, seconds))
            self.status["state"] = "rate_limited"
        else:
            self.status["state"] = "rpc_error"

    def _worker_sample(self):
        primary = self.primary
        dispatcher = primary.dispatcher
        if primary.no_updates or not primary.is_initialized:
            self.status["workers"] = "inactive"
            self.worker_failures = 0
            self.queue_head = None
            return
        # The pinned dispatcher creates an asyncio.Queue. Its FIFO has no public
        # peek. Observe only the oldest packet, on the queue's own loop. A busy
        # queue can stay the same size while workers make steady progress.
        fifo = dispatcher.updates_queue._queue
        head = fifo[0] if fifo else None
        if not any(not task.done() for task in dispatcher.handler_worker_tasks):
            state = "stopped"
        elif head is not None and head is self.queue_head:
            # The callback supervisor owns deadlines for legitimate in-flight
            # work. A slow callback with a live budget is evidence of activity.
            guards = getattr(primary, "_pagermaid_plugin_health", None)
            state = (
                "busy"
                if guards is not None and guards.report()["active"]
                else "waiting"
            )
        else:
            state = "running"
        self.status["workers"] = state
        self.queue_head = head
        self.worker_failures = (
            0 if state in {"running", "busy"} else self.worker_failures + 1
        )

    def _managed_transition(self):
        view = getattr(self.primary, "_pagermaid_telethon_client", None)
        return any(
            task is not None and not task.done()
            for task in (
                getattr(view, "_shutdown_task", None),
                getattr(view, "_initializing", None),
            )
        )

    async def _recover(self):
        primary = self.primary
        if self.stopping:
            raise _Stopping
        if self._managed_transition():
            raise _ClientTransition
        if primary.me is None:
            raise _AuthorizationRequired
        connected_workers = primary.is_connected and primary.is_initialized
        view = getattr(primary, "_pagermaid_telethon_client", None)
        lock = getattr(view, "_control_lock", None)
        if not connected_workers and lock is not None and lock.locked():
            raise _ClientTransition
        if connected_workers and primary.session.restart_lock.locked():
            return
        self.status["reconnect_attempts"] += 1
        log.warning(
            "Retrying the primary Telegram connection (attempt %d)",
            self.status["reconnect_attempts"],
        )
        if connected_workers:
            # The same Session serializes SDK recovery. An explicit SDK stop
            # wins over an in-flight restart. Other DCs and workers stay owned.
            await primary.session.restart()
            return

        # Serialize a detached connect/worker start with explicit lifecycle
        # requests on the already installed Telethon view. Never construct it.
        control = getattr(view, "_control", None)
        async with control() if control is not None else nullcontext():
            if self._managed_transition() or primary.me is None:
                raise _ClientTransition
            if self.stopping:
                raise _Stopping
            if not primary.is_connected:
                # connect() uses the selected storage and never prompts for login.
                if not await primary.connect():
                    raise _AuthorizationRequired
            elif (
                not primary.session.is_started.is_set()
                and not primary.session.restart_lock.locked()
            ):
                await primary.session.restart()
            if self.stopping:
                raise _Stopping
            if primary.is_initialized:
                return
            if not primary.session.is_started.is_set():
                # start() can hand its next TCP attempt to the SDK.
                raise ConnectionError
            # The facade joins this same startup Task. Release its control lock
            # before SDK start/stop callbacks, which may call the facade again.
            shared_start = view is not None and hasattr(view, "_initializing")
            if shared_start:
                view._initializing = asyncio.current_task()

        try:
            # initialize() starts workers before recover_gaps() can fail.
            if primary.dispatcher.handler_worker_tasks:
                await primary.dispatcher.stop(clear_handlers=False)
            if self.stopping:
                raise _Stopping
            try:
                await primary.initialize()
            except BaseException:
                if (
                    not primary.is_initialized
                    and primary.dispatcher.handler_worker_tasks
                ):
                    await primary.dispatcher.stop(clear_handlers=False)
                raise
        finally:
            if shared_start and view._initializing is asyncio.current_task():
                view._initializing = None

    def _sdk_recovering(self):
        session = self.primary.session
        if session is None or not session.restart_lock.locked():
            self.sdk_phase = self.sdk_transport = None
            return False
        # A fresh TCP attempt or phase is progress, even without a Telegram
        # reply. Never queue another restart behind the SDK's existing one.
        phase = session.state.name
        transport = getattr(session.connection, "protocol", None) or session.connection
        if self.sdk_phase != phase or self.sdk_transport is not transport:
            self.sdk_phase, self.sdk_transport = phase, transport
            self.sdk_phase_since = self.loop.time()
        else:
            allowance = _SDK_CONNECT_GRACE if phase == "STARTING" else _SDK_DRAIN_GRACE
            if self.loop.time() - self.sdk_phase_since >= allowance:
                # The SDK also holds the lock while firing its callbacks after
                # publishing STARTED or STOPPED. Such a callback can wedge it.
                reason = {
                    "STARTING": "telegram_session_connect_stalled",
                    "STOPPING": "telegram_session_stop_stalled",
                }.get(phase, "telegram_session_restart_stalled")
                self._stall(reason)
        return True

    async def _await_recovery(self):
        budget = max(self.interval, 4 * self.timeout)
        try:
            await self._call(self._recover(), budget, finish_on_timeout=True)
        except _Deadline as deadline:
            if deadline.task.done():
                raise
            session = self.primary.session
            if session is None or session.state.name == "STARTING":
                allowance = _SDK_CONNECT_GRACE
            elif session.state.name == "STOPPING":
                allowance = _SDK_DRAIN_GRACE
            else:
                allowance = 0
            if allowance <= budget:
                deadline.task.cancel()
                raise
            # Still the original lifecycle operation. An offline network can
            # exhaust the SDK's own socket attempts without being rebooted.
            await self._call(deadline.task, allowance - budget)

    async def _reconnect(self):
        if bool(self.primary.is_connected) != (self.primary.session is not None):
            self._stall("telegram_primary_state_inconsistent")
            return
        if self.probe is not None and not self.probe.done():
            self.probe.cancel()
        if self._sdk_recovering():
            if self.status["state"] != "stalled":
                self.status["state"] = "reconnecting"
                self._schedule(self.interval)
                await self._check_cancelled_probe()
            return
        self.status["state"] = "reconnecting"
        detached = self.primary.session is None
        try:
            await self._await_recovery()
        except _ClientTransition:
            self.status["state"] = "client_transition"
            return
        except _Deadline as deadline:
            await asyncio.wait((deadline.task,), timeout=min(1.0, self.timeout))
            if not deadline.task.done():
                self._stall("telegram_reconnect_cancellation_stalled")
                return
            if detached and self.primary.session is None:
                # A cancelled connect() may already own an unpublished receive
                # worker. Opening a second connection here is unsafe.
                self._stall("telegram_connect_incomplete")
                return
            session = self.primary.session
            if session is not None and session.state.name == "STOPPING":
                # A second restart skips a partially cancelled SDK _stop().
                self._stall("telegram_session_stop_stalled")
                return
            self._defer_recovery()
        except (OSError, asyncio.TimeoutError):
            self._defer_recovery()
        except errors.RPCError as error:
            self._rpc_response(error)
        else:
            # A restarted SDK session may itself still be retrying the network.
            # Only the next authenticated reply clears the outage.
            self._defer_recovery()

        await self._check_cancelled_probe()

    async def _check_cancelled_probe(self):
        if self.probe is not None and not self.probe.done():
            # Session.restart normally releases even a request waiting on a
            # dead socket. The already cancelled probe still owns its one slot.
            await asyncio.wait((self.probe,), timeout=min(1.0, self.timeout))
            if not self.probe.done():
                self._stall("telegram_probe_cancellation_stalled")

    async def _probe(self):
        primary = self.primary
        if self.probe is not None:
            task = self.probe
            if not task.done():
                raise TimeoutError
            self.probe = None
            if not task.cancelled():
                try:
                    return task.result()
                except (OSError, asyncio.TimeoutError):
                    # The prior deadline already counted this failed request.
                    pass

        session = primary.session
        if not (
            primary.is_connected
            and primary.is_initialized
            and session is not None
            and session.is_started.is_set()
        ):
            raise ConnectionError
        # Session.send performs one read-only, authenticated request on the
        # home DC. The pinned invoke() retries 500/503 and converts even its
        # last server error to TimeoutError. send preserves flood/RPC errors.
        self.status["last_probe_at"] = time()
        return await self._call(
            session.send(GetState(), timeout=self.timeout * 0.8),
            self.timeout,
            # The SDK retires its pending result on normal response/timeout.
            # Keep one overdue read until it finishes or recovery stops it.
            finish_on_timeout=True,
        )

    async def _sample(self):
        self._schedule(self.interval)
        try:
            response = await self._probe()
        except errors.RPCError as error:
            self._rpc_response(error)
            return
        except (OSError, asyncio.TimeoutError) as error:
            if isinstance(error, _Deadline):
                self.probe = error.task
            self.status["state"] = "retrying"
            self.status["consecutive_failures"] += 1
            if self.status["consecutive_failures"] >= self.threshold:
                await self._reconnect()
            return
        if self.status["consecutive_failures"]:
            log.info("The primary Telegram connection responded again")
        self.status["consecutive_failures"] = 0
        self.backoff = self.interval
        self.sdk_phase = self.sdk_transport = None
        if isinstance(response, State):
            self.status.update(state="healthy", last_success_at=time())
        else:
            self.status["state"] = "unexpected_response"

    async def run(self):
        self.stop_waiter = asyncio.create_task(self.shutdown.wait())
        try:
            if not self.interval:
                self.status["state"] = "disabled"
                await self._wait(float("inf"))
                return
            self._schedule(self.interval)
            while True:
                await self._wait(self.interval)
                if self.primary.me is None or self._managed_transition():
                    self.status["state"] = (
                        "waiting_for_auth"
                        if self.primary.me is None
                        else "client_transition"
                    )
                    self.status.update(consecutive_failures=0, workers="unobserved")
                    self.worker_failures = 0
                    self.queue_head = None
                    continue
                if self.loop.time() < self.next_probe:
                    continue
                await self._sample()
                if self.status["state"] == "stalled":
                    return
                if self.status["state"] == "healthy":
                    self._worker_sample()
                    if self.worker_failures >= self.threshold:
                        # A transport restart cannot free a plugin worker. The
                        # application coordinates shutdown and registry reload.
                        self._stall("telegram_dispatch_workers_stalled")
                        return
                else:
                    self.worker_failures = 0
                    self.queue_head = None
                    self.status["workers"] = "unobserved"
        except _AuthorizationRequired:
            self.status["state"] = "authorization_required"
            log.warning("Telegram no longer recognizes the authorized primary")
        except _Stopping:
            pass
        finally:
            self.stop_waiter.cancel()
            tasks = {self.stop_waiter, *self.pending}
            for task in tasks:
                if not task.done():
                    task.cancel()
            try:
                await asyncio.wait(tasks, timeout=min(1.0, self.timeout))
            finally:
                self.running = False
                self.queue_head = self.sdk_transport = self.probe = None
                self.status["next_probe_at"] = None
                if self.status["state"] not in {"stalled", "authorization_required"}:
                    self.status["state"] = "stopped"


async def monitor(primary, shutdown_event, settings, restart):
    """Own post-login liveness for both console and web until shutdown.

    Start once from authenticated load_all. Repeated starts for the same active
    primary are idempotent. restart(reason) synchronously requests the unified
    runtime's coordinated restart. The runtime owns final SDK shutdown.
    """
    global _owner
    if _owner is not None:
        if (
            _owner.primary is primary
            and _owner.shutdown is shutdown_event
            and (_owner.running or _owner.status["state"] == "stalled")
        ):
            return
        if _owner.running or _owner.pending:
            raise RuntimeError("A primary connection monitor still owns SDK operations")
    _owner = _Monitor(primary, shutdown_event, settings, restart)
    await _owner.run()
