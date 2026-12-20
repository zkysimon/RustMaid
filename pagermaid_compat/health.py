"""One liveness controller for console login, Web login and subsequent reloads."""

import asyncio
from contextlib import asynccontextmanager
from pathlib import Path

from . import attribution
from .health_settings import DEFAULTS


class RuntimeHealth:
    def __init__(self):
        self.primary = self.shutdown_event = self.connection_task = None
        self.armed = False
        self._managed_stop = False
        self.isolated_imports = set()
        self._reauthorized = None
        self.standalone = self.closing = self.exit_timer = False
        self.shutdown_timeout = DEFAULTS["shutdown_timeout"]

    def attach(self, primary, shutdown_event, *, standalone=False):
        if self.primary is not None and self.primary is not primary:
            raise RuntimeError(
                "PagerMaid is already supervising another running client"
            )
        from pagermaid.config import Config

        self.primary, self.shutdown_event = primary, shutdown_event
        self.closing = False
        self.isolated_imports.clear()
        self.standalone = standalone
        self.shutdown_timeout = getattr(Config, "HEALTH", {}).get(
            "shutdown_timeout", DEFAULTS["shutdown_timeout"]
        )
        self._reauthorized = asyncio.Event()

    def authorized(self, primary):
        # Web/console login and an explicit managed start share the monitor
        # attached by the application. Library-only clients do not arm it.
        if (
            self.primary is not primary
            or primary.me is None
            or self._managed_stop
            or self.closing
            or self.shutdown_event.is_set()
        ):
            return
        if self.armed:
            self._reauthorized.set()
            return
        from pagermaid.config import Config
        from . import watchdog

        settings = getattr(Config, "HEALTH", DEFAULTS)
        watchdog.arm(settings["watchdog_timeout"], Path.cwd())
        if settings["watchdog_timeout"]:
            attribution.configure(watchdog.set_active_plugin)
        self.armed = True
        self._start_connection_monitor(primary, settings)

    def _start_connection_monitor(self, primary, settings=None):
        """Start just the SDK monitor for this already-armed service."""
        if (
            self.primary is not primary
            or not self.armed
            or self._managed_stop
            or self.closing
            or self.shutdown_event.is_set()
            or (self.connection_task is not None and not self.connection_task.done())
        ):
            return
        if settings is None:
            from pagermaid.config import Config

            settings = getattr(Config, "HEALTH", DEFAULTS)
        self._monitor_draining = False
        self.connection_task = asyncio.create_task(
            self._watch_connection(primary, self.shutdown_event, dict(settings)),
            name="pagermaid-connection-health",
        )

    async def _watch_connection(self, primary, stop, settings):
        from pagermaid.utils import logs
        from . import connection_health, watchdog

        def restart_if_running(reason):
            if self.armed and not stop.is_set():
                watchdog.restart(reason)

        reauthorized = self._reauthorized
        while not stop.is_set():
            reauthorized.clear()
            try:
                await connection_health.monitor(
                    primary, stop, settings, restart_if_running
                )
                if getattr(primary, "_should_restart", False):
                    stop.set()
                    return
                state = connection_health.snapshot()["state"]
                if state == "stalled":
                    # The native handover owns recovery from this point.
                    await stop.wait()
                    return
                if state == "authorization_required" and not stop.is_set():
                    # A revoked session cannot be fixed with more network probes.
                    # Web re-authorization calls authorized() for the same service.
                    waiters = [
                        asyncio.create_task(event.wait())
                        for event in (reauthorized, stop)
                    ]
                    try:
                        await asyncio.wait(waiters, return_when=asyncio.FIRST_COMPLETED)
                    finally:
                        for waiter in waiters:
                            waiter.cancel()
                        await asyncio.gather(*waiters, return_exceptions=True)
                    continue
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                logs.error(
                    "Connection monitor failed (%s); retrying", type(exc).__name__
                )
            if not stop.is_set():
                try:
                    await asyncio.wait_for(stop.wait(), 5)
                except asyncio.TimeoutError:
                    pass

    def blocked(self, owner, path):
        if not self.armed:
            return False
        from . import watchdog

        source = Path(path)
        blocked = watchdog.blocked_plugin(owner, source)
        if source.parent.name == "plugins" and source.name == owner + ".py":
            if blocked:
                self.isolated_imports.add(owner)
            else:
                self.isolated_imports.discard(owner)
        return blocked

    def disarm(self):
        if self.armed:
            from . import watchdog

            attribution.configure()
            watchdog.disarm()
            self.armed = False

    _monitor_drain_timeout = 2.0
    _monitor_draining = False

    @asynccontextmanager
    async def managed_stop(self, primary):
        """Hand off the primary only when its previous monitor has drained."""
        from . import connection_health

        if self.primary is not primary:
            if connection_health.owns_operations(primary):
                raise ConnectionError("The previous connection recovery is still draining")
            yield
            return

        if self.closing or self.shutdown_event.is_set():
            raise ConnectionError("Application shutdown owns the primary connection")
        task = self.connection_task
        if self._managed_stop or (
            task is not None and self._monitor_draining and not task.done()
        ):
            raise ConnectionError("A connection management handoff is already in progress")
        if task is asyncio.current_task():
            raise ConnectionError("The connection monitor cannot hand off to itself")

        def drained(finished):
            if not finished.cancelled():
                finished.exception()
            if self.connection_task is finished:
                self.connection_task = None
                self._monitor_draining = False
                # This can run after refusal, application shutdown, or another start.
                self._start_connection_monitor(primary)

        self._managed_stop = True
        granted = False
        try:
            if task is not None:
                if not task.done():
                    self._monitor_draining = True
                    task.add_done_callback(drained)
                    task.cancel()
                    done, _ = await asyncio.wait({task}, timeout=self._monitor_drain_timeout)
                    if task not in done:
                        raise ConnectionError("The previous connection monitor is still draining")
                if self.connection_task is task:
                    drained(task)
            if self.primary is not primary or self.closing or self.shutdown_event.is_set():
                raise ConnectionError("Connection supervision changed during the handoff")
            if connection_health.owns_operations(primary):
                raise ConnectionError("The previous connection recovery is still draining")
            granted = True
            yield
        finally:
            self._managed_stop = False
            if granted and self.primary is primary and primary.me is None:
                # The owner clears its identity on intentional logout/stop.
                self.disarm()
            else:
                self._start_connection_monitor(primary)

    def begin_stopping(self):
        if self.closing or self.primary is None:
            return
        self.closing = True
        if self.standalone and self.shutdown_timeout:
            from . import watchdog

            watchdog.begin_shutdown(self.shutdown_timeout + 5)
            self.exit_timer = True
        self.disarm()

    def runner_finished(self):
        if self.exit_timer:
            from . import watchdog

            watchdog.finish_shutdown()
            self.exit_timer = False

    async def close(self):
        self.begin_stopping()
        if self.shutdown_event is not None:
            self.shutdown_event.set()
        task = self.connection_task
        if task is not None:
            task.cancel()
            # A failed SDK cleanup cannot hold up the application's shutdown.
            done, _ = await asyncio.wait({task}, timeout=2)
            if task in done and not task.cancelled():
                task.exception()
        self.primary = self.shutdown_event = self.connection_task = None
        self._reauthorized = None


runtime = RuntimeHealth()


def snapshot():
    from . import connection_health, plugin_health, watchdog

    primary = runtime.primary
    dispatcher = getattr(primary, "dispatcher", None)
    workers = getattr(dispatcher, "handler_worker_tasks", ())
    queue = getattr(dispatcher, "updates_queue", None)
    return {
        "authorized": runtime.armed,
        "queued_updates": queue.qsize() if queue is not None else 0,
        "workers_alive": sum(not task.done() for task in workers),
        "workers_total": len(workers),
        "connection": connection_health.snapshot(),
        "plugins": plugin_health.snapshot(primary),
        "watchdog": {
            **watchdog.snapshot(),
            "quarantined": sorted(runtime.isolated_imports),
        },
    }


def summary(lang):
    status = snapshot()
    connection = status["connection"]
    plugins = status["plugins"]
    watchdog = status["watchdog"]
    isolated = set(plugins["quarantined"]) | set(watchdog["quarantined"])
    return "\n".join(
        (
            f"{lang('health_connection')}: {connection['state']}",
            f"{lang('health_workers')}: {status['workers_alive']} / {status['workers_total']}",
            f"{lang('health_queue')}: {status['queued_updates']}",
            f"{lang('health_active')}: {plugins['active_calls']}",
            f"{lang('health_isolated')}: {len(isolated)}",
            f"{lang('health_watchdog')}: {lang('health_on') if watchdog['armed'] else lang('health_off')}",
        )
    )
