"""A Modify-style leaf plugin which recalls a word and reacts to a private message."""

import asyncio

from telethon import events
from telethon.tl.patched import Message as NativeMessage  # noqa: F401 - checked by the SDK identity assertion

from pagermaid import bot
from pagermaid.config import Config
from pagermaid.enums import Client, Message, SqliteDict
from pagermaid.hook import Hook
from pagermaid.listener import listener
from pagermaid.services import bot as service_bot
from pagermaid.services import scheduler, sqlite

commands = []
notices = []
lifecycle = []
loaded_services = []
label = "Recall"


@Hook.load_success()
async def loaded():
    lifecycle.append("loaded")
    loaded_services.append((service_bot, Config, sqlite, scheduler))


@Hook.on_startup()
async def started():
    lifecycle.append("started")


@listener(command="recall", description="Recall a word")
async def recall(context: Message, client: Client, store: SqliteDict):
    commands.append((client, context, store, asyncio.get_running_loop()))
    await context.edit(f"{label} {context.arguments} {store.get('mixed.word', '')}")


async def private_notice(event):
    return event.is_private and event.raw_text != "notice pyro-only"


@bot.on(
    events.NewMessage(
        incoming=True,
        from_users=[202],
        pattern=r"^notice (.+)$",
        func=private_notice,
    )
)
async def notice(event):
    notices.append(
        (event.client, event, event.pattern_match[1], asyncio.get_running_loop())
    )


@listener(command="stamp", description="Stamp with the Modify account view")
async def stamp(context: Message):
    await context.edit(f"Modify stamp {context.arguments}")


@listener(pattern=r"^(-literal) ([a-z]+)$")
async def literal(context: Message):
    await context.edit(f"Modify literal {context.arguments}")
