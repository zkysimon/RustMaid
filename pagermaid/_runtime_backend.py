"""Pyrogram operations used by the common application lifecycle."""

import asyncio
from contextlib import suppress

from pyrogram.errors import AuthKeyUnregistered
from pyrogram.handlers import DisconnectHandler

from pagermaid_compat.topics import install_topic_routing

InvalidAuthKey = AuthKeyUnregistered


def run(client, coroutine):
    return client.run(coroutine)


def prepare_loop(client):
    client._loop = asyncio.get_running_loop()
    client._rebuild_loop_bound_state()
    install_topic_routing(client)


def is_connected(client):
    return client.is_connected


async def wait_disconnected(client):
    loop = asyncio.get_running_loop()
    disconnected = asyncio.Event()

    async def on_disconnect(_client, _update):
        loop.call_soon_threadsafe(disconnected.set)

    registration = client.add_handler(DisconnectHandler(on_disconnect))
    try:
        # A disconnect can occur between connecting and installing the handler.
        if client.is_connected:
            await disconnected.wait()
    finally:
        with suppress(Exception):
            client.remove_handler(*registration)


async def current_user(client):
    user = await client.get_me()
    await client.storage.user_id(user.id)
    return user


def is_bot_account(user):
    return user.is_bot


async def close(client):
    await client.stop()
