import asyncio
import inspect
from contextlib import ExitStack
from unittest import TestCase
from unittest.mock import patch

from pagermaid import bot, _bridge
from pyrogram import Client, raw
from telethon import functions

@bot.on_message()
async def check(client, event):
    with ExitStack() as guard:
        for name in ("pyrogram.session.Session.start", "pyrogram.client.Auth.create", "telethon.network.MTProtoSender.connect"):
            guard.enter_context(patch(name, side_effect=AssertionError("worker attempted a second connection")))
        await exercise_sessions(client)


async def exercise_sessions(client):
    case = TestCase()
    modify = _bridge.modify
    get_session = client.get_session
    assert inspect.ismethod(get_session) and get_session.__self__ is client
    assert inspect.iscoroutinefunction(get_session)
    original = inspect.signature(Client.get_session.__get__(client))
    assert list(inspect.signature(get_session).parameters) == list(original.parameters)
    for name, parameter in inspect.signature(get_session).parameters.items():
        assert (parameter.kind, parameter.default) == (original.parameters[name].kind, original.parameters[name].default)
    for args, kwargs in [((1,) * 9, {}), ((2,), {"dc_id": 2}), ((), {"misspelled": True})]:
        with case.assertRaises(TypeError):
            get_session(*args, **kwargs)

    # Exercise the original positional calls all the way through the await.
    assert await type(client).load_session(client) is None
    assert await client.storage.user_id() == 42
    assert await client.storage.auth_key() is None and modify.session.auth_key is None
    await client.storage.dc_id(2)
    primary = client.session
    assert await get_session(None, False, False, None) is primary
    assert await get_session(None, False, False, None, True) is primary
    assert await get_session(None, False, False, None, True, None, None, False) is primary
    assert await get_session(2, False, False, None, False, "ignored", 443, False) is primary
    assert primary.dc_id == 2 and not hasattr(primary, "auth_key")

    foreign = await get_session(4)
    assert foreign is client.sessions[4] and foreign.dc_id == 4
    assert await get_session(4, False, False, None, False, "ignored", 443) is foreign
    media = await get_session(4, True)
    assert media is client.media_sessions[4] and media is not foreign and media.is_media
    client.business_connections["business"] = 4
    assert await get_session(2, False, False, "business") is foreign
    client.business_connections["uncached"] = None
    # An async plugin can ask from a foreign live loop. Its raw receipt and
    # the canonical session cache still belong to the single account view.
    assert await asyncio.to_thread(asyncio.run, get_session(2, False, False, "uncached")) is foreign
    assert await get_session(2, False, False, "uncached") is foreign
    assert client.business_connections["uncached"] == 4

    temp = await get_session(4, True, False, None, True, None, None, True)
    other = await get_session(4, True, temporary=True)
    assert temp is not other and temp is not media
    stopping = await asyncio.to_thread(temp.stop)
    assert inspect.iscoroutine(stopping) and temp.is_connected()
    assert await stopping is None
    with case.assertRaises(ConnectionError):
        await temp.invoke(raw.functions.updates.GetState())
    assert (await other.invoke(raw.functions.updates.GetState())).pts == 7
    assert await other.stop() is None and client.is_connected

    for args in [(8, False, True), (8, False, False, None, False),
                 (8, False, False, None, True, "custom.invalid", 443, True)]:
        with case.assertRaises(NotImplementedError):
            await get_session(*args)

    modify.session.set_dc(2, None, None)
    assert await modify._borrow_exported_sender(2) is modify._sender
    sender = await modify._borrow_exported_sender(4)
    assert await modify._return_exported_sender(sender) is None and client.is_connected
    with case.assertRaises(ConnectionError):
        await sender.send(functions.updates.GetStateRequest())

    client.business_connections.pop("uncached")
    lookup = asyncio.create_task(get_session(business_connection_id="uncached"))
    await asyncio.sleep(0)
    waiter = modify.disconnected
    disconnecting = modify.disconnect()
    disconnecting.cancel()
    with case.assertRaises(asyncio.CancelledError):
        await disconnecting
    assert await waiter is None and client.session is None
    assert not await modify.is_user_authorized()
    with case.assertRaises(ConnectionError):
        await lookup
    assert not client.sessions and not client.media_sessions and not client.business_connections
    with case.assertRaises(ConnectionError):
        await get_session()
    # Resume directly from a synchronous with in another thread's running event loop.
    async def borrow():
        with modify as borrowed:
            assert borrowed is modify
    await asyncio.to_thread(asyncio.run, borrow())
    assert client.is_initialized and client.session is not primary
    for session in (primary, foreign, media):
        with case.assertRaises(ConnectionError):
            await session.invoke(raw.functions.updates.GetState())
    reopened = await get_session(4)
    assert reopened is not foreign

    # A parent-confirmed account replacement retires the previous sender even
    # if a plugin has overwritten its public Pyrogram session attribute.
    old_waiter = modify.disconnected
    modify._phone_code_hash["fixture"] = "obsolete"
    client.session = None
    assert await client.load_session() is None
    assert await old_waiter is None and not modify.disconnected.done()
    assert not modify._phone_code_hash and not client.sessions
    assert await client.storage.user_id() == modify._mb_entity_cache.self_id == 99
    assert await client.storage.auth_key() is None and modify.session.auth_key is None
    with case.assertRaises(ConnectionError):
        await reopened.invoke(raw.functions.updates.GetState())
