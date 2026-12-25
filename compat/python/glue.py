"""Await native SDK filters and callbacks on the worker's existing event loop."""
import asyncio
from functools import wraps
from pyrogram import ContinuePropagation, StopPropagation, raw, utils
from telethon.events import StopPropagation as TelethonStop
from telethon.helpers import _maybe_await

async def dispatch(route, event):
    claim = None
    try:
        update = await route.view(event)
        if update is None or not await route.check(update) or not route.prepare(update):
            return "skipped"
        if route.legacy:
            async with route.lock:
                claim = route.claim(update)
            if claim is False:
                return True if route.stop and not route.telethon else "skipped"
        await _maybe_await(route.hook(update, "command_pre"))
        await route.call(update, event)
        await _maybe_await(route.hook(update, "command_post"))
        return True if route.stop else ("continue" if route.legacy else False)
    except (ContinuePropagation, StopPropagation, TelethonStop) as signal:
        return "continue" if isinstance(signal, ContinuePropagation) and not route.stop else True
    finally:
        if claim:
            await asyncio.shield(release(route, claim))

async def release(route, claim):
    async with route.lock:
        route.release(claim)

async def pause_scheduler(runtime):
    """Stop admitting managed jobs; drain jobs already submitted to executors.

    In particular, cancelling a Future from run_in_executor does not stop its
    underlying thread. Wait for such jobs rather than claiming they are gone.
    The parent lifecycle deadline bounds the drain and rejects the reload if
    a job cannot be quiesced.
    """
    scheduler = runtime.shared.get("scheduler")
    if scheduler is None or not scheduler.running:
        return
    was_running = scheduler.state == 1
    scheduler.pause()
    # The pinned APScheduler AsyncIOExecutor tracks in-flight futures here.
    # Snapshot after pause, on the same event loop. No new scheduler ticks
    # can add work while paused.
    pending = [future
               for executor in scheduler._executors.values()
               for future in getattr(executor, "_pending_futures", ())]
    if pending:
        await asyncio.gather(*(asyncio.shield(future) for future in pending),
                             return_exceptions=True)
    # Preserve the actual old callback objects and next due time. A pre-hook
    # may remove its managed jobs, e.g. newspaper. Restore only jobs missing
    # on failure, without running unrelated load-success hooks or duplicating
    # a job that was never removed.
    runtime.shared["_reload_saved_jobs"] = (was_running, [
        dict(func=job.func, trigger=job.trigger, args=job.args, kwargs=job.kwargs,
             id=job.id, name=job.name, misfire_grace_time=job.misfire_grace_time,
             coalesce=job.coalesce, max_instances=job.max_instances,
             next_run_time=job.next_run_time, executor=job.executor,
             jobstore=job._jobstore_alias)
        for job in scheduler.get_jobs()
    ])


async def resume_scheduler(runtime, compensate=False):
    scheduler = runtime.shared.get("scheduler")
    if compensate:
        if runtime.shared.get("_reload_retired"):
            raise RuntimeError("previous generation is retired; restart required")
        saved = runtime.shared.get("_reload_saved_jobs")
        if saved is None:
            return
        if scheduler is None or not scheduler.running:
            raise RuntimeError("previous scheduler cannot be restored; restart required")
        was_running, jobs = saved
        for job in jobs:
            if scheduler.get_job(job["id"], job["jobstore"]) is None:
                scheduler.add_job(**job)
        runtime.shared.pop("_reload_saved_jobs", None)
        if was_running:
            scheduler.resume()
    elif scheduler is not None and scheduler.running:
        scheduler.resume()


async def lifecycle(runtime, phase, hook_names):
    if runtime.in_lifecycle:
        return
    async with runtime.lifecycle_lock:
        with runtime.lifecycle_scope():
            if phase == "reload_pre":
                await pause_scheduler(runtime)
            elif phase == "reload_resume":
                await resume_scheduler(runtime, compensate=True)
                return
            elif phase == "reload_retire":
                await retire_resources(runtime)
                return
            else:
                await _maybe_await(runtime.refresh_plugins(phase))
                if phase == "reloaded" and runtime.shared.pop("_reload_staged_scheduler", False):
                    await resume_scheduler(runtime)
            if hooks := runtime.shared.get("hooks"):
                for name in hook_names:
                    await getattr(hooks, name)()

async def retire_resources(runtime):
    # Only run plugin shutdown hooks once, while the old module graph is still
    # intact. The SDK/client itself remains attached until callbacks drain.
    if not runtime.shared.get("_reload_retired"):
        runtime.shared["_reload_retired"] = True
        if hooks := runtime.shared.get("hooks"):
            await hooks.shutdown(None)


async def shutdown(runtime):
    try:
        if runtime.shared.get("_reload_unactivated"):
            scheduler = runtime.shared.get("scheduler")
            if scheduler is not None and scheduler.running:
                scheduler.shutdown(wait=False)
        else:
            await retire_resources(runtime)
    finally:
        try:
            if client := runtime.shared.get("client"):
                await client.aclose()
        finally:
            runtime.detach()

def _checks_cancelled(method):
    @wraps(method)
    def checked(self, *args, **kwargs):
        _ensure_active(self)
        return method(self, *args, **kwargs)
    return checked

def _send_method(name):
    async def send(self, *args, **kwargs):
        return await getattr(self._client, name)(self._chat_id, *args, **kwargs)
    return send

class Conversation:
    def __init__(self, client, chat_id: int | str, once_timeout: int = 60, filters=None):
        self._client, self._chat_id = client, chat_id
        self._once_timeout, self._filters = once_timeout, filters
        self._scope, self._cancelled = None, False

    async def __aenter__(self):
        peer = self._peer_chat = await self._client.resolve_peer(self._chat_id)
        if isinstance(peer, raw.types.InputPeerSelf):
            return self.enter((await self._client.get_chat(self._chat_id)).id)
        return self.enter(utils.get_peer_id(peer))

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        self.cancel()
        self._leave()

    async def get_response(self, filters=None, timeout=None):
        return await self._listen(filters, timeout)

    async def ask(self, text, filters=None, timeout=None, *args, **kwargs):
        return await self._ask(text, filters, timeout, *args, **kwargs)

async def receive(store, chat, filters, timeout, send, owner=None):
    key = chat if isinstance(chat, int) else (await store.client.get_chat(chat)).id
    wait = store.register(key, filters, send is not None, chat, owner)
    try:
        if send is not None:
            wait.request = await send(store.client)
        try:
            response = await asyncio.wait_for(wait.future, timeout)
        except asyncio.TimeoutError as error:
            raise store.timeout_error() from error
        if send is not None:
            response.request = wait.request
        return response
    finally:
        store.remove(key, wait)

async def check_wait(claim):
    async with claim.lock():
        return claim.available() and bool(await claim.matches()) and claim.accept()

async def check_routed_handler(checker, client, update, context):
    token = context.set((checker, asyncio.current_task()))
    try:
        return await _maybe_await(checker.check(client, update))
    finally:
        context.reset(token)

async def read_forum_history(methods, client, chat_id, max_id):
    peer = await client.resolve_peer(chat_id)
    if (query := methods.forum_topics(peer)) is not None:
        try:
            for read in methods.topic_reads(peer, await client.invoke(query)):
                await client.invoke(read)
        except methods.BadRequest:
            pass
    return await client.oldread_chat_history(chat_id, max_id)

def add_handler(self, handler, group: int, first: bool = False):
    return self._pagermaid_add_handler(handler, group, first)
