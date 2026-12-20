from pyrogram.errors import BadRequest
from pyrogram.raw.functions.account import InitTakeoutSession
from pyrogram.raw.functions.updates import GetState


async def connect(client, authorized):
    if not client.is_connected:
        return await client.connect()
    return authorized


async def fetch_user(client):
    if not await client.storage.is_bot() and client.takeout:
        client.takeout_id = (await client.invoke(InitTakeoutSession())).id
    await client.invoke(GetState())
    return await client.get_me()


async def initialize(client):
    if client.is_connected and not client.is_initialized:
        await client.initialize()


def is_bot(user):
    return user.is_bot


def error_message(error: BadRequest):
    return error.MESSAGE
