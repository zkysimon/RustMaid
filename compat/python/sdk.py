"""Bind the two pinned SDKs to one asyncio loop and the parent's RPC endpoint."""
import asyncio
from pyrogram import Client, raw
from telethon import TelegramClient, errors, helpers, utils
from telethon.tl import TLRequest


# wire.configure binds the native result handlers for these SDK coroutines.
async def hydrate_message(parser, args, options, marked, bare):
    peer = await args[0].get_chat(marked, force_full=False)
    return await _parse_hydrated(parser, args, options, marked, bare, peer)


async def account_call(method, *args, **kwargs):
    return await method.begin(args, kwargs)


async def account_operation(method):
    async with method.lock:
        receipt = await method.request()
        await helpers._maybe_await(method.apply(receipt))
        return method.result(receipt)


async def reset_storage(storage, owner):
    await storage.close()
    await storage.open()
    await storage.dc_id(0)
    await storage.user_id(owner)


class Managed:
    async def __aenter__(self):
        return self if self._pagermaid_account.active else await self.start()

    async def __aexit__(self, *args):
        pass

    def __enter__(self):
        return self._pagermaid_account.borrow(self)

    def __exit__(self, *args):
        pass


class Pyro(Managed, Client):
    async def get_session(self, dc_id=None, is_media=False, is_cdn=False, business_connection_id=None, **options):
        if is_cdn:
            raise NotImplementedError("The account backend does not expose CDN sessions")
        if business_connection_id and not dc_id:
            info = await self.invoke(raw.functions.account.GetBotBusinessConnection(connection_id=business_connection_id))
            dc_id = info.updates[0].connection.dc_id
        return self.session.wire.endpoint(dc_id or None)


class Modify(Managed, TelegramClient):
    @property
    def disconnected(self):
        return self._pagermaid_account.disconnected

    async def get_me(self, input_peer=False):
        if not self.is_connected():
            return None
        if input_peer and self._mb_entity_cache.get(self._self_id) is not None:
            return await super().get_me(True)
        return _get_me_result(self, await super().get_me(), input_peer)

    async def _borrow_exported_sender(self, dc_id):
        return self._sender.wire.endpoint(dc_id)

    _create_exported_sender = _borrow_exported_sender

    async def _return_exported_sender(self, sender):
        pass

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
            failures = [r if isinstance(r, BaseException) else None for r in results]
            if any(failures):
                raise errors.MultiError(failures, [None if e else r for e, r in zip(failures, results)], requests)
            return results
        if not isinstance(request, TLRequest):
            raise TypeError("Expected a Telethon TLRequest")
        await request.resolve(self, utils)
        result = await sender.send(request)
        self.session.process_entities(result)
        return result


class Bridge:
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

    async def dispatch(self, runtime, dialect, kind, plugin, handler, event):
        if self.starting is not None:
            await asyncio.shield(self.starting)
        await self.observe(event)
        if (view := await self.event(dialect, event, kind)) is None:
            return "skipped"
        return await self.wire.invoke(runtime, plugin, handler, view, event)


async def serve(wire):
    bridge = Bridge()
    wire.configure(bridge, Pyro, Modify)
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
