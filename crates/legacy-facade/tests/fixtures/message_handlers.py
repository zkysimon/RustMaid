"""Exercise the normal SDK dispatcher and the account's parent-owned route offline."""
import asyncio
import inspect
import threading
from contextvars import ContextVar
from datetime import datetime, timezone
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import AsyncMock

from pagermaid import bot
from pyrogram import Client, ContinuePropagation
from pyrogram.dispatcher import Dispatcher as NativeDispatcher
from pyrogram.handlers import EditedMessageHandler as NativeEdited, MessageHandler as NativeMessage
from pyromod.listen import MessageHandler as PackageMessage
from pyromod.listen.listen import Dispatcher, EditedMessageHandler, MessageHandler
from pyromod.utils.errors import ListenerCanceled, TimeoutConversationError

assert PackageMessage is MessageHandler
assert MessageHandler.__bases__ == (NativeMessage,)
assert EditedMessageHandler.__bases__ == (NativeEdited,)
assert EditedMessageHandler.resolve_listener is MessageHandler.resolve_listener
for cls in (MessageHandler, EditedMessageHandler):
    for name in ("check", "resolve_listener"):
        method = vars(cls)[name]
        assert inspect.iscoroutinefunction(method) and method.patchable
        assert method is getattr(cls.__bases__[0], name)
assert inspect.signature(MessageHandler.check_) == inspect.signature(MessageHandler.check)
assert str(inspect.signature(MessageHandler.check_)) == "(self, client: 'Client', update: 'Message')"
assert str(inspect.signature(EditedMessageHandler.check)) == "(self, client, update)"
for name in ("check_", "resolve_listener_"):
    assert isinstance(vars(MessageHandler)[name], staticmethod)
    assert inspect.iscoroutinefunction(getattr(MessageHandler, name))
    assert not hasattr(NativeMessage, name)
assert str(inspect.signature(MessageHandler.resolve_listener_)) == "(self, client, message, *args)"
assert Dispatcher.remove_all_handlers is NativeDispatcher.remove_all_handlers
assert str(inspect.signature(Dispatcher.remove_all_handlers)) == "(self)"

case = TestCase()
context = ContextVar("handler_test_context")
managed_filters, managed_calls = [], []


class ManagedHandler(NativeMessage):
    async def check(self, client, update):
        managed_filters.append(update.id)
        return await super().check(client, update)


def managed_callback(client, message):
    managed_calls.append((client, message.id, context.get(), threading.get_ident()))
    async def complete():
        message.completed = True
    return complete()


bot.add_handler(ManagedHandler(managed_callback), group=31)
bot.add_handler(NativeEdited(managed_callback), group=32)


def message(number, *, chat=71, outgoing=False, edited=False):
    return SimpleNamespace(chat=SimpleNamespace(id=chat), id=number, outgoing=outgoing,
                           edit_date=datetime.now(timezone.utc) if edited else None)


async def dispatch_sdk(client, update, handler_type):
    # Use the real worker loop, including its group, check, callback and propagation rules.
    class Packet:
        pass
    async def parse(packet, users, chats):
        return update, handler_type
    dispatcher = client.dispatcher
    dispatcher.update_parsers[Packet] = parse
    try:
        dispatcher.updates_queue.put_nowait((Packet(), {}, {}))
        dispatcher.updates_queue.put_nowait(None)
        await asyncio.wait_for(dispatcher.handler_worker(), 2)
    finally:
        del dispatcher.update_parsers[Packet]


async def independent():
    client = Client("sdk-handler-test", api_id=1, api_hash="offline", in_memory=True, no_updates=True)
    loop = asyncio.get_running_loop()
    thread = threading.get_ident()
    context.set("sdk")
    seen = []
    def on_message(client, update, *args):
        assert threading.get_ident() != thread and context.get() == "sdk"
        async def finish():
            seen.append((update.id, args))
            return 123
        return finish()
    first = MessageHandler(on_message)
    assert first.user_callback is on_message and first.callback == first.resolve_listener
    client.add_handler(first, 2)

    try:
        update = message(1)
        wait = asyncio.create_task(client.listen(71, timeout=2))
        await asyncio.sleep(0)
        await dispatch_sdk(client, update, NativeMessage)
        assert await wait is update and not seen and not client.listening
        await dispatch_sdk(client, message(2), NativeMessage)
        assert seen == [(2, ())]
        assert await first.resolve_listener(client, message(3), "extra", 7) is None
        assert seen[-1] == (3, ("extra", 7))

        attempts = []
        def second_packet(client, update):
            attempts.append(update.id)
            return len(attempts) == 2
        waiting = asyncio.create_task(client.listen(71, second_packet, timeout=2))
        await asyncio.sleep(0)
        await dispatch_sdk(client, message(17), NativeMessage)
        assert attempts == [17] and not waiting.done()
        second = message(18)
        await dispatch_sdk(client, second, NativeMessage)
        assert await waiting is second and attempts == [17, 18]

        # No edited handler except the SDK fallback. An edited outgoing prompt
        # may answer an ask, but the original unedited prompt must never do so.
        prompted = message(4, outgoing=True)
        async def send(chat, text):
            await dispatch_sdk(client, prompted, NativeMessage)
            assert not client.listening[chat]["future"].done()
            return prompted
        client.send_message = send
        asking = asyncio.create_task(client.ask(71, "prompt", timeout=2))
        await asyncio.sleep(0)
        while client.listening[71]["sending"]:
            await asyncio.sleep(0)
        await dispatch_sdk(client, prompted, NativeMessage)
        assert not asking.done()
        edit = message(4, outgoing=True, edited=True)
        await dispatch_sdk(client, edit, NativeEdited)
        assert await asking is edit and edit.request is prompted

        ordinary = AsyncMock(return_value=False)
        callback = AsyncMock()
        handler = EditedMessageHandler(callback, ordinary)
        entered, resume = asyncio.Event(), asyncio.Event()
        checked = []
        async def accept(client, update):
            checked.append(update.id)
            entered.set()
            await resume.wait()
            return True
        waiting = asyncio.create_task(client.listen(71, accept, timeout=2))
        await asyncio.sleep(0)
        a, b = message(5, edited=True), message(6, edited=True)
        first_check = asyncio.create_task(handler.check(client, a))
        await entered.wait()
        second_check = asyncio.create_task(MessageHandler.check_(self=handler, client=client, update=b))
        await asyncio.sleep(0)
        resume.set()
        assert await first_check is True and await second_check is False
        assert checked == [5] and a._pyromod_claim == (handler, client.listening[71]["future"])
        other = MessageHandler(AsyncMock())
        await other.callback(client, a)
        other.user_callback.assert_awaited_once_with(client, a)
        assert not waiting.done() and a._pyromod_claim[0] is handler
        await EditedMessageHandler.resolve_listener(self=handler, client=client, message=a)
        assert await waiting is a and not hasattr(a, "_pyromod_claim")
        callback.assert_not_called()
        ordinary.assert_awaited_once_with(client, b)

        for passes in (False, True):
            ordinary.return_value = passes
            future = loop.create_future()
            client.listening[71] = {"future": future, "filters": None}
            item = message(7)
            assert await MessageHandler.check_(handler, client, item)
            client.cancel_listener(71)
            assert isinstance(future.exception(), ListenerCanceled)
            replacement = loop.create_future()
            client.listening[71] = {"future": replacement, "filters": None}
            call = MessageHandler.resolve_listener_(handler, client, item, "cancelled")
            if passes:
                assert await call is None
                callback.assert_awaited_once_with(client, item, "cancelled")
            else:
                with case.assertRaises(ContinuePropagation):
                    await call
            assert client.listening[71]["future"] is replacement and not replacement.done()
            replacement.cancel()
            client.clear_listener(71, replacement)

        ordinary.return_value = False
        entered.clear()
        resume.clear()
        stale = asyncio.create_task(client.listen(71, accept, timeout=2))
        await asyncio.sleep(0)
        item = message(8)
        checking = asyncio.create_task(handler.check(client, item))
        await entered.wait()
        client.cancel_listener(71)
        with case.assertRaises(ListenerCanceled):
            await stale
        replacement = asyncio.create_task(client.listen(71, timeout=0.05))
        await asyncio.sleep(0)
        resume.set()
        assert not await checking and not hasattr(item, "_pyromod_claim")
        with case.assertRaises(TimeoutConversationError):
            await replacement
        assert not client.listening

        saved = client.dispatcher.groups
        assert Dispatcher.remove_all_handlers(self=client.dispatcher) is None
        assert client.dispatcher.groups == {} and saved[2] == [first]
        assert client.dispatcher.remove_all_handlers() is None
        assert first.user_callback is on_message
    finally:
        client.executor.shutdown()


async def managed(runtime, event):
    loop_thread = threading.get_ident()
    context.set("managed")
    for kind in ("message", "edited"):
        event.completed = False
        row = next(r for r in runtime.registrations() if r["kind"] == kind)
        # Custom Pyrogram filters often return None for a miss.
        wait_filter = AsyncMock(return_value=None)
        waiting = asyncio.create_task(bot.listen(event.chat.id, wait_filter))
        await asyncio.sleep(0)
        await bot._pagermaid_dialogs.observe(event)
        assert await runtime.dispatch(row["plugin"], row["handler"], event) is False
        wait_filter.assert_awaited_once_with(bot, event)
        assert event.completed and not bot.listening[event.chat.id]["future"].done()
        wait_filter.return_value = True
        await bot._pagermaid_dialogs.observe(event)
        assert await waiting is event and wait_filter.await_count == 2
    assert managed_filters == [event.id]
    assert len(managed_calls) == 2
    for client, number, marker, thread in managed_calls:
        assert client is bot and number == event.id and marker == "managed" and thread != loop_thread


bot.handler_independent = independent
bot.handler_managed = managed
