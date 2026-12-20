"""Telethon operations used by the common application lifecycle."""

from telethon.errors.rpcerrorlist import AuthKeyError

InvalidAuthKey = AuthKeyError


def run(client, coroutine):
    return client.loop.run_until_complete(coroutine)


def prepare_loop(client):
    # The entry point already runs on Telethon's loop.
    pass


def is_connected(client):
    return client.is_connected()


async def wait_disconnected(client):
    await client._run_until_disconnected()


async def current_user(client):
    return await client.get_me()


def is_bot_account(user):
    return user.bot


async def close(client):
    await client.disconnect()
