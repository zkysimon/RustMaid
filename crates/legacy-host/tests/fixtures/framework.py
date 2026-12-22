import asyncio
from pagermaid import bot, _bridge
from pagermaid.hook import Hook
from pyrogram import types

wire = _bridge.wire

async def denied(params):
    try:
        await wire.framework("command", "ping", params)
    except (PermissionError, ValueError):
        return
    raise AssertionError("unscoped or caller-supplied packet authority was accepted")

@Hook.on_startup()
async def startup():
    await denied({})
    assert await wire.framework("query", "status", {}) == "ready"

async def detached():
    await denied({})
    await wire.framework("query", "status", {"source": "detached"})

@bot.on_message()
async def handle(client, message: types.Message):
    if message.text == "untagged":
        await denied({})
        return
    await denied({"packet_id": 999})
    assert await wire.framework("command", "ping", {"argument": "hello"}) == "ok"
    asyncio.get_running_loop().call_soon(asyncio.create_task, detached())
