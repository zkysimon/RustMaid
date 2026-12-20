"""SQLite settings shared by the ghost and deny commands."""

from pagermaid.dependence import sqlite
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log


def _key(rule, chat_id):
    prefix = "ghosted" if rule == "ghost" else "denied"
    return f"{prefix}.chat_id.{chat_id}"


def active(rule, chat_id):
    return bool(sqlite.get(_key(rule, chat_id)))


async def set_rule(client, message, chat_id, rule, enabled):
    if chat_id == (await client.get_me()).id:
        result = await message.edit(lang("ghost_e_mark"))
        return result if enabled else None

    key = _key(rule, chat_id)
    if enabled:
        sqlite[key] = True
    else:
        try:
            del sqlite[key]
        except KeyError:
            return await message.edit(lang(f"{rule}_e_noexist"))

    await message.safe_delete()
    if rule == "ghost":
        action = lang("ghost_set_l" if enabled else "ghost_cancel")
        await log(f"{lang('ghost_set_f')} ChatID {chat_id} {action}")
    else:
        action = lang("deny_set" if enabled else "deny_cancel")
        await log(f"ChatID {chat_id} {action}")


async def show_rule(message, chat_id, rule):
    state = "exist" if active(rule, chat_id) else "noexist"
    await message.edit(lang(f"{rule}_e_{state}"))
