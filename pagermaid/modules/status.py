"""PagerMaid module that contains utilities related to system status."""

from datetime import datetime  # noqa: F401 - legacy plugin export

from pyrogram import __version__
from pyrogram.enums import ChatType
from pyrogram.enums.parse_mode import ParseMode
from pyrogram.raw.functions import Ping
from pyrogram.raw.functions.help import GetNearestDc

# Retain the system helpers that plugins can import from this module.
from pagermaid.common._command_status import (  # noqa: F401
    PIPE,
    Config,
    DCs,
    Popen,
    boot_time,
    disk_partitions,
    disk_usage,
    execute,
    get_ram,
    get_status,
    get_uptime,
    gethostname,
    getuser,
    neofetch_win,
    partitions,
    platform,
    python_version,
    re,
    readable,
    show_dc_times,
    show_ping,
    show_stats,
    show_status,
    show_sysinfo,
    time,
    uname,
    virtual_memory,
    which,
    wmic,
)
from pagermaid.enums import Client, Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.version import pgm_version  # noqa: F401 - legacy plugin export

_CHAT_KINDS = {
    ChatType.BOT: "bot",
    ChatType.PRIVATE: "private",
    ChatType.GROUP: "group",
    ChatType.SUPERGROUP: "supergroup",
    ChatType.CHANNEL: "channel",
}


def _dialog_kind(dialog):
    return _CHAT_KINDS.get(dialog.chat.type)


@listener(is_plugin=False, command="sysinfo", description=lang("sysinfo_des"))
async def sysinfo(message: Message):
    return await show_sysinfo(message, ParseMode.HTML)


@listener(is_plugin=False, command="status", description=lang("status_des"))
async def status(message: Message):
    if getattr(message, "parameter", None) == ["health"]:
        from pagermaid_compat.health import summary
        return await message.edit(summary(lang))
    await show_status(message, "status_pyrogram", __version__)


@listener(is_plugin=False, command="stats", description=lang("stats_des"))
async def stats(client: Client, message: Message):
    await show_stats(client, message, _dialog_kind)


@listener(
    is_plugin=False,
    outgoing=True,
    command="connection",
    description=lang("connection_des"),
)
async def connection(client: Client, message: Message):
    dc = await client.invoke(GetNearestDc())
    await message.edit(
        f"**{lang('connection_hint')}** \n"
        f"{lang('connection_country')}: `{dc.country}` \n"
        f"{lang('connection_dc')}: `{dc.this_dc}` \n"
        f"{lang('connection_nearest_dc')}: `{dc.nearest_dc}`"
    )


@listener(is_plugin=False, command="pingdc", description=lang("pingdc_des"))
async def ping_dc(message: Message):
    await show_dc_times(message)


@listener(is_plugin=False, command="ping", description=lang("ping_des"))
async def ping(client: Client, message: Message):
    await show_ping(message, client.invoke(Ping(ping_id=0)))
