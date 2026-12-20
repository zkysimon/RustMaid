"""A Pyro plugin with a parent command, an admin subcommand and an ordinary SDK send."""

from pyrogram import Client
from pyrogram.types import Message

from pagermaid.listener import listener

pages = []


@listener(command="pybook", description="Open the Pyro book")
async def book(message: Message):
    await message.edit("Pyro book")


@book.sub_command(command="page", need_admin=True, priority=12)
async def page(client: Client, message: Message):
    match = message.matches[0]
    pages.append(
        (
            message.id,
            str(message.text),
            message.raw.message,
            match.string,
            match.group(0),
            match.groups(),
            message.arguments,
            tuple(message.parameter),
        )
    )
    await client.send_message(message.chat.id, "Pyro page")
