"""Modify plugin which publishes a report and posts a delayed follow-up."""

import asyncio

from telethon import events

from pagermaid import bot
from pagermaid.listener import listener

release_followups = asyncio.Event()
followups = []


async def follow_up(chat, number):
    await release_followups.wait()
    await bot.send_message(chat, f"later {number}")


@listener(command="modifytopic", ignore_edited=True)
async def report(context: events.NewMessage.Event):
    chat, number = context.chat_id, context.id
    await context.edit(f"edit {number}")
    await bot.send_message(chat, f"send {number}")
    await context.reply(f"reply {number}")
    await bot.send_file(
        chat, "https://example.invalid/report.jpg", caption=f"media {number}"
    )
    copy = await bot.send_message(202, f"private {number}")
    await copy.forward_to(chat)
    await context.forward_to(-1_000_000_000_902)
    await bot.send_message(-1_000_000_000_902, f"other {number}")
    followups.append(asyncio.create_task(follow_up(chat, number)))
