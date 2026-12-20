"""Installed as plugins.compat_example in each throwaway deployment."""

from pagermaid import services
from pagermaid.enums import Client, Message, SqliteDict
from pagermaid.hook import Hook
from pagermaid.listener import listener
from pagermaid.version import pgm_pyrogram

if pgm_pyrogram:
    from pyrogram.types import Message as NativeMessage
else:
    from telethon.events import NewMessage
    from telethon.tl.patched import Message as NativeMessage


trace = []


@Hook.load_success()
async def loaded():
    trace.append(["loaded"])


@Hook.on_startup()
async def started():
    trace.append(["started"])


@Hook.command_preprocessor()
async def before(command, sub_command):
    trace.append(["before", command, sub_command])


@Hook.command_postprocessor()
async def after(command, sub_command):
    trace.append(["after", command, sub_command])


async def record(label, message, client, store):
    if client is not services.bot or store is not services.sqlite:
        raise AssertionError("Plugin service injection returned the wrong instance")
    if pgm_pyrogram:
        native = isinstance(message, NativeMessage)
        obtained = message.obtain_message()
    else:
        native = isinstance(message, NewMessage.Event) and isinstance(
            message.message, NativeMessage
        )
        obtained = await message.obtain_message() if message.arguments else None
    if not native:
        raise AssertionError("Plugin did not receive a native SDK message/event")
    store["compat_calls"] = store.get("compat_calls", 0) + 1
    trace.append(
        [label, message.arguments, message.parameter, obtained, store["compat_calls"]]
    )


@listener(
    command="compat_echo",
    description="Compatibility probe",
    parameters="[text]",
    groups_only=True,
    priority=18,
)
async def echo(message: Message, client: Client, store: SqliteDict):
    await record("echo", message, client, store)


@echo.sub_command(command="show", groups_only=True, priority=17, ignore_edited=True)
async def show(message: Message, client: Client, store: SqliteDict):
    await record("show", message, client, store)


@listener(
    pattern=r"^(compat notice)(?: |$)([\s\S]*)",
    incoming=True,
    outgoing=False,
    privates_only=True,
    ignore_edited=True,
)
async def notice(message: Message, client: Client, store: SqliteDict):
    await record("notice", message, client, store)


registering_native = True
if pgm_pyrogram:
    from pyrogram import filters

    @services.bot.on_message(filters.regex(r"^native probe$"), group=42)
    async def native_notice(client, message):
        if client is services.bot and isinstance(message, NativeMessage):
            trace.append(["native", message.text])
else:

    @services.bot.on(NewMessage(pattern=r"^native probe$"))
    async def native_notice(event):
        if event.client is services.bot and isinstance(event.message, NativeMessage):
            trace.append(["native", event.raw_text])


registering_native = False
