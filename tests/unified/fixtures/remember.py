"""A Pyro-style leaf plugin which remembers a word and reacts to a private message."""

import asyncio

from pyrogram import Client, filters
from pyrogram.types import Message as NativeMessage

from pagermaid import bot
from pagermaid.config import Config
from pagermaid.enums import Message, SqliteDict
from pagermaid.hook import Hook
from pagermaid.listener import listener
from pagermaid.services import bot as service_bot
from pagermaid.services import scheduler, sqlite

commands = []
notices = []
lifecycle = []
loaded_services = []


@Hook.load_success()
async def loaded():
    lifecycle.append("loaded")
    loaded_services.append((service_bot, Config, sqlite, scheduler))


@Hook.on_startup()
async def started():
    lifecycle.append("started")


@listener(command="remember", description="Remember a word")
async def remember(client: Client, message: Message, store: SqliteDict):
    commands.append((client, message, store, asyncio.get_running_loop()))
    store["mixed.word"] = message.arguments
    await message.edit(f"Remembered {message.arguments}")


@bot.on_message(
    filters.incoming
    & filters.private
    & filters.user(202)
    & filters.regex(r"^notice (?!modify-only$)(.+)$")
)
async def notice(client: Client, message: NativeMessage):
    notices.append((client, message, message.matches[0][1], asyncio.get_running_loop()))


@listener(
    command="stamp", need_admin=True, description="Stamp with the Pyro account view"
)
async def stamp(message: Message):
    await message.edit(f"Pyro stamp {message.arguments}")


@listener(pattern=r"^(,literal) ([a-z]+)$")
async def literal(message: Message):
    await message.edit(f"Pyro literal {message.arguments}")
