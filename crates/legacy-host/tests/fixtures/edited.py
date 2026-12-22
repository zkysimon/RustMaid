import asyncio
import os
import subprocess
import sys
from pagermaid import bot
from pyrogram import Client, errors, filters, raw
from pyrogram.types import Message

print("legacy plugin stdout", flush=True)
os.write(1, b"legacy native stdout\n")
assert os.read(0, 1) == b""
subprocess.run([sys.executable, "--version"], check=True)

@bot.on_edited_message(filters.regex("^probe$"))
async def probe(client, message):
    assert isinstance(message, Message) and isinstance(client, Client) and message._client is bot
    assert message.edit_date is not None
    assert message.message_thread_id == 17 and message.chat.id == -1000000000500
    try:
        await client.invoke(raw.functions.help.GetConfig())
    except errors.MessageIdInvalid:
        previous = None
        for _ in range(2):
            waiting = asyncio.create_task(client.listen(-123, timeout=10))
            await asyncio.sleep(0)
            secondary = await client.get_session(4, is_media=True)
            state = await secondary.invoke(raw.functions.updates.GetState())
            assert isinstance(state, raw.types.updates.State) and state.pts == 7
            answer = await waiting
            assert answer is not previous and answer.text == "answer" and answer.chat.title == "Studio"
            previous = answer
        return
    raise AssertionError("expected a typed RPC error")
