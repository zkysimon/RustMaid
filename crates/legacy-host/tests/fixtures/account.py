import asyncio
import inspect
from pagermaid import bot, _bridge
from pyrogram import errors
from telethon import TelegramClient, functions

@bot.on_message()
async def check(pyro, event):
    modify = _bridge.modify
    for name in ("start", "connect", "disconnect", "log_out", "is_user_authorized"):
        original, managed = getattr(TelegramClient, name), getattr(modify, name)
        assert inspect.iscoroutinefunction(managed) == inspect.iscoroutinefunction(original)
        assert tuple(inspect.signature(managed).parameters) == tuple(inspect.signature(original).parameters)[1:]
    try:
        modify.start("phone", None, "extra")
    except TypeError:
        pass
    else:
        raise AssertionError("invalid start call bypassed the SDK signature")
    async with modify:
        async with pyro:
            assert pyro.is_connected and modify.is_connected()
    waiter = modify.disconnected
    assert await modify.disconnect() is None
    assert await waiter is None and not pyro.is_connected and not modify.is_connected()
    assert not await modify.is_user_authorized() and await modify.get_me() is None
    try:
        await modify(functions.updates.GetStateRequest())
    except ConnectionError:
        pass
    else:
        raise AssertionError("paused SDK issued a raw request")
    assert await pyro.connect() is True and not pyro.is_initialized
    async with modify as borrowed:
        assert borrowed is modify and pyro.is_initialized
    assert await asyncio.to_thread(modify.disconnect) is None
    assert await asyncio.to_thread(pyro.start) is pyro and modify.is_connected()
    assert (await modify(functions.updates.GetStateRequest())).pts == 7
    assert await modify.log_out() is False and pyro.is_connected
    try:
        await pyro.log_out()
    except errors.SessionPasswordNeeded:
        pass
    else:
        raise AssertionError("Pyrogram logout swallowed the backend rejection")
    try:
        await modify.log_out()
    except RuntimeError as error:
        assert "transport failed" in str(error)
    else:
        raise AssertionError("Telethon logout swallowed the transport error")
    assert await pyro.stop() is pyro and not modify.is_connected()
    assert await modify.start() is modify and pyro.is_initialized
    assert await pyro.stop(block=False) is pyro
    assert await modify.start() is modify and pyro.is_initialized
    assert await pyro.log_out() is True
    assert not modify.is_connected() and pyro.me is None and await pyro.storage.user_id() is None
