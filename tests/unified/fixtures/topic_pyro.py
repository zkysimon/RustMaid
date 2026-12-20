"""Pyrogram plugin which publishes a report and posts a delayed follow-up."""

import asyncio

from pyrogram.types import Message

from pagermaid import bot
from pagermaid.listener import listener

release_followups = asyncio.Event()
followups = []


async def follow_up(chat, number):
    await release_followups.wait()
    await bot.send_message(chat, f"later {number}")


@listener(command="pyrotopic", ignore_edited=True)
async def report(message: Message):
    chat, number = message.chat.id, message.id
    await message.edit(f"edit {number}")
    await bot.send_message(chat, f"send {number}")
    await message.reply_text(f"reply {number}")
    await bot.send_photo(
        chat, "https://example.invalid/report.jpg", caption=f"media {number}"
    )
    copy = await bot.send_message(202, f"private {number}")
    await copy.forward(chat)
    await message.forward(-1_000_000_000_902)
    await bot.send_message(-1_000_000_000_902, f"other {number}")
    followups.append(asyncio.create_task(follow_up(chat, number)))
