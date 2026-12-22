import asyncio
import inspect
from unittest import TestCase
from pagermaid import bot, _bridge
from pagermaid.services import bot as services_bot
from pyrogram import Client, errors
from telethon import TelegramClient, functions

dispatcher = bot.dispatcher

@bot.on_message()
async def check(pyro, event):
    modify = _bridge.modify
    assert pyro is bot is services_bot and isinstance(pyro, Client)
    assert isinstance(modify, TelegramClient)
    loop = inspect.getattr_static(modify, "loop")
    assert loop is TelegramClient.loop and loop.fget(self=modify) is asyncio.get_running_loop()
    assert modify.loop is asyncio.get_running_loop()
    for client, native, names in (
        (modify, TelegramClient, ("start", "connect", "disconnect", "log_out", "is_user_authorized")),
        (pyro, Client, ("start", "connect", "disconnect", "initialize", "log_out", "stop", "load_session")),
    ):
        for name in names:
            managed = getattr(client, name)
            original = getattr(native, name).__get__(client)
            assert inspect.ismethod(managed) and managed.__self__ is client
            assert inspect.isroutine(inspect.getattr_static(client, name))
            assert managed.__func__ is getattr(type(client), name)
            assert inspect.iscoroutinefunction(managed) == inspect.iscoroutinefunction(original)
            assert inspect.signature(managed) == inspect.signature(original)
            try:
                managed(unexpected=True)
            except TypeError:
                pass
            else:
                raise AssertionError(f"{name} accepted an invalid argument")
    for options in ({"phone": None}, {"code_callback": False}, {"phone": "100", "bot_token": "123:fixture"}):
        try:
            modify.start(**options)
        except ValueError:
            pass
        else:
            raise AssertionError("start bypassed the SDK's value checks")
    try:
        modify.start("phone", None, "extra")
    except TypeError:
        pass
    else:
        raise AssertionError("invalid start call bypassed the SDK signature")
    async with modify:
        async with pyro:
            assert pyro.is_connected and modify.is_connected()
    with TestCase().assertRaises(KeyError):
        async with modify as borrowed, pyro as primary:
            assert borrowed is modify and primary is pyro
            raise KeyError("leave both borrowed scopes")
    assert pyro.is_connected and modify.is_connected()

    async def another_loop():
        assert modify.loop is asyncio.get_running_loop() and modify.loop is not pyro._loop
        pending = pyro.initialize()
        assert asyncio.isfuture(pending) and pending.get_loop() is asyncio.get_running_loop()
        with TestCase().assertRaisesRegex(ConnectionError, "already initialized"):
            await pending
    await asyncio.to_thread(asyncio.run, another_loop())
    waiter = modify.disconnected
    disconnecting = type(modify).disconnect(modify)
    assert asyncio.isfuture(disconnecting) and await disconnecting is None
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
    assert await asyncio.to_thread(pyro.start, use_qr=True, except_ids=[42]) is pyro and modify.is_connected()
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
    assert await pyro.stop(True, False) is pyro and not modify.is_connected()
    assert dispatcher.groups
    def no_prompt():
        raise AssertionError("An authorized account requested credentials")
    assert await asyncio.to_thread(modify.start, no_prompt, no_prompt, code_callback=no_prompt) is modify
    assert pyro.is_initialized
    assert await pyro.stop(block=False) is pyro
    with TestCase().assertWarns(UserWarning):
        assert await modify.start(bot_token="999:fixture") is modify
    assert pyro.is_initialized
    assert not dispatcher.groups
    assert await pyro.log_out() is True
    assert not modify.is_connected() and pyro.me is None and await pyro.storage.user_id() is None
