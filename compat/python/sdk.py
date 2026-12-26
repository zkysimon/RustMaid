"""Bind the two pinned SDKs to one asyncio loop and the parent's RPC endpoint."""
import asyncio
import contextvars
import concurrent.futures
import threading
import weakref
from functools import wraps
from inspect import iscoroutinefunction
from pyrogram import Client
from telethon import TelegramClient, errors, helpers, utils

# wire.configure binds the native result handlers for these SDK coroutines.
async def hydrate_message(parser, args, options, marked, bare):
    peer = await args[0].get_chat(marked, force_full=False)
    return await _parse_hydrated(parser, args, options, marked, bare, peer)


def account_method(native, slot):
    if iscoroutinefunction(native):
        async def call(self):
            return await getattr(self, slot).begin()
    else:
        def call(self, *args, **kwargs):
            return getattr(self, slot).hybrid(args, kwargs)
    return wraps(native)(call)


async def account_call(call, args, kwargs):
    return await call(*args, **kwargs)


async def account_operation(method, clear_handlers):
    async with method.lock:
        receipt = await method.request()
        await helpers._maybe_await(method.apply(receipt))
        return method.result(receipt, clear_handlers)


async def reset_storage(storage, owner):
    await storage.close()
    await storage.open()
    await storage.dc_id(0)
    await storage.user_id(owner)


class Managed:
    async def __aenter__(self):
        return self if self._pagermaid_account.active else await self.start()

    def __enter__(self):
        return self._pagermaid_account.borrow(self)


class Pyro(Managed, Client):
    async def get_session(self, dc_id=None, is_media=False, is_cdn=False, business_connection_id=None,
                          export_authorization=True, server_address=None, port=None, temporary=False):
        origin = self.session
        query = _business_query(self, business_connection_id)
        info = await origin.invoke(query) if query is not None else None
        home = await self.storage.dc_id()
        return _session_endpoint(self, origin, home, dc_id, is_media, is_cdn, business_connection_id,
                                 info, export_authorization, server_address, port, temporary)


class Modify(Managed, TelegramClient):
    async def _start(self, **login):
        # TelegramClient.start has validated its arguments. Only the parent may authorize.
        return _started(await self._pagermaid_start.begin(), login["phone"], login["bot_token"])

    async def get_me(self, input_peer=False):
        if not self.is_connected():
            return None
        if input_peer and self._mb_entity_cache.get(self._self_id) is not None:
            return await super().get_me(True)
        return _get_me_result(self, await super().get_me(), input_peer)

    async def _borrow_exported_sender(self, dc_id):
        return self._sender.borrow_sender(self.session.dc_id, dc_id)

    _create_exported_sender = _borrow_exported_sender

    async def _return_exported_sender(self, sender):
        await sender.stop()

    async def _get_cdn_client(self, redirect):
        raise NotImplementedError("The account backend does not expose CDN sessions")

    async def _call(self, sender, request, ordered=False, flood_sleep_threshold=None):
        if utils.is_list_like(request):
            requests = list(request)
            if ordered:
                results = []
                for item in requests:
                    try:
                        results.append(await self._call(sender, item))
                    except errors.RPCError as error:
                        results.append(error)
            else:
                results = await asyncio.gather(*(self._call(sender, r) for r in requests), return_exceptions=True)
            return _batch_result(requests, results)
        await _resolve_request(self, request)
        result = await sender.send(request)
        self.session.process_entities(result)
        return result


class GenerationExecutor(concurrent.futures.ThreadPoolExecutor):
    def __init__(self, scope, workers=None):
        super().__init__(max_workers=workers, thread_name_prefix="pagermaid-generation")
        self.scope = scope
        self.pending = {}
        self.pending_lock = threading.Lock()

    def submit(self, fn, *args, **kwargs):
        scope = self.scope.get()
        task = super().submit(fn, *args, **kwargs)
        with self.pending_lock:
            self.pending[task] = scope

        def forget(future):
            with self.pending_lock:
                self.pending.pop(future, None)
        task.add_done_callback(forget)
        return task

    async def drain(self, selected):
        with self.pending_lock:
            pending = [future for future, scope in self.pending.items()
                       if selected(scope)]
        for future in pending:
            future.cancel()
        if pending:
            # Shield the actual concurrent future. A cancelled to_thread
            # wrapper has no authority to claim the underlying thread ended.
            await asyncio.gather(*(asyncio.shield(asyncio.wrap_future(future))
                                   for future in pending), return_exceptions=True)


class GenerationTasks:
    """One event loop's task ownership and staged-import activation gate.

    Protocol dispatch tasks and descendants inherit a request ID. A detached
    task from a completed request is background work, not a live callback.
    """

    def __init__(self):
        self.loop = asyncio.get_running_loop()
        self.root_task = asyncio.current_task()
        self.scope = contextvars.ContextVar("pagermaid_generation_task_scope", default=None)
        self.executor = GenerationExecutor(self.scope)
        self.loop.set_default_executor(self.executor)
        self.scopes = weakref.WeakKeyDictionary()
        self.importing = False
        self.import_gate = asyncio.Event()
        self.previous_factory = self.loop.get_task_factory()
        self.loop.set_task_factory(self.factory)

    def factory(self, loop, coro, **kwargs):
        original = coro
        started = False

        async def staged():
            nonlocal started
            await self.import_gate.wait()
            started = True
            return await original

        gated = self.importing and not self.import_gate.is_set()
        if gated:
            coro = staged()
        if self.previous_factory is None:
            task = asyncio.Task(coro, loop=loop, **kwargs)
        else:
            task = self.previous_factory(loop, coro, **kwargs)
        self.scopes[task] = self.scope.get()
        if gated:
            # Cancellation before the wrapper ever runs must not leak the
            # original coroutine or cause it to execute in a rejected generation.
            def cleanup(_task):
                if not started:
                    original.close()
            task.add_done_callback(cleanup)
        return task

    async def drain(self, selected):
        current = asyncio.current_task()
        tasks = [task for task in asyncio.all_tasks(self.loop)
                 if task is not current and task is not self.root_task
                 and selected(self.scopes.get(task))]
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        await asyncio.gather(self.executor.drain(selected), self.handlers.drain(selected))

    async def run_callback(self, callback):
        try:
            return await callback
        except asyncio.CancelledError:
            # Keep the request active until its children and running threads
            # have stopped. A stuck thread is handled by the parent's deadline.
            request = self.scope.get()
            await self.drain(lambda scope: scope == request)
            raise

    def close(self):
        self.loop.set_task_factory(self.previous_factory)
        self.scopes.clear()


class Bridge:
    async def retire(self, runtime):
        await runtime.reload_retire()
        live = set(self.wire.live_task_scopes())
        await self.generation_tasks.drain(lambda scope: scope not in live)

    async def load(self, dialect, event):
        packet, operations, identity = self.wire.load(getattr(self, dialect), dialect, event)
        results = await asyncio.gather(*operations)
        if identity:
            self.pyro.me = results[0]
        return packet

    async def event(self, dialect, event, kind="message"):
        packet = await self.packet(dialect, event)
        view, pending = self.wire.event_view(self, packet, event, dialect, kind)
        return await view if pending else view

    async def observe(self, event):
        task = self.wire.observer(event)
        if task is not None:
            await asyncio.shield(task)

    async def notify(self, event, dialogs, conversations):
        if dialogs is not None:
            await dialogs.observe(await self.event("pyro", event))
        if conversations:
            built = await self.packet("modify", event)
            await asyncio.gather(*self.wire.notify(built, conversations))

    async def owner_eval(self, event, code):
        if self.starting is not None:
            await asyncio.shield(self.starting)
        message = await self.event("pyro", event)
        return {"evaluation": await self.generation_tasks.run_callback(evaluate(code, message, self.pyro))}

    async def dispatch(self, runtime, dialect, kind, plugin, handler, event):
        if self.starting is not None:
            await asyncio.shield(self.starting)
        await self.observe(event)
        if (view := await self.event(dialect, event, kind)) is None:
            return "skipped"
        return await self.generation_tasks.run_callback(
            self.wire.invoke(runtime, plugin, handler, view, event))


async def serve(wire):
    bridge = Bridge()
    bridge.generation_tasks = GenerationTasks()
    wire.configure(bridge, Pyro, Modify)
    # Pyrogram submits synchronous handlers to its own pool, independently of
    # asyncio.to_thread. Track both pools without changing Pyrogram's size.
    bridge.pyro.executor.shutdown(wait=False)
    bridge.pyro.executor = bridge.generation_tasks.handlers = GenerationExecutor(
        bridge.generation_tasks.scope, bridge.pyro.workers)
    await bridge.pyro.storage.open()
    # The SDK seeds DC 2. Zero denotes the Rust account's home DC until metadata arrives.
    await bridge.pyro.storage.dc_id(0)
    try:
        await wire.start(bridge)
    finally:
        try:
            await wire.cancel_tasks()
            if hasattr(getattr(bridge, "runtime", None), "shutdown"):
                await bridge.runtime.shutdown()
        finally:
            await bridge.pyro.storage.close()
            bridge.pyro.executor.shutdown(wait=False, cancel_futures=True)
            bridge.generation_tasks.close()
