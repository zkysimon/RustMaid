"""Module to automate message deletion."""

import contextlib
from asyncio import sleep  # noqa: F401 - legacy plugin export
from functools import partial

from pagermaid.common._plugin_backend import command_prefix
from pagermaid.common._prune import delete_batches, finish_prune, message_count
from pagermaid.enums import Client, Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log


async def _range_ids(client, message):
    first = message.reply_to_message.id
    last = message.id
    limit = last - first + 1
    if limit <= 0:
        return
    if message.topic is None:
        history = client.get_chat_history(
            message.chat.id, limit=limit, min_id=first, max_id=last
        )
    else:
        history = client.get_discussion_replies(message.chat.id, message.topic.id)
    async for item in history:
        if item.id < first:
            break
        if item.id <= last:
            yield item.id


async def _sender_ids(client, message, sender, *, offset=0):
    chat = message.chat.id
    recent = set()
    async for item in client.get_chat_history(chat, limit=100):
        if item.id < offset:
            break
        author = item.from_user or getattr(item, "sender_chat", None)
        if item.id > message.id or not author:
            continue
        matches = (
            getattr(author, "is_self", False) if sender == "me" else author.id == sender
        )
        if matches:
            recent.add(item.id)
            yield item.id
        if offset and item.id == offset:
            return
    options = {"min_id": offset} if sender == "me" else {}
    async for item in client.search_messages(chat, from_user=sender, **options):
        if item.id < offset:
            break
        if item.id <= message.id and item.id not in recent:
            yield item.id


@listener(
    is_plugin=False,
    outgoing=True,
    command="prune",
    need_admin=True,
    description=lang("prune_des"),
)
async def prune(client: Client, message: Message):
    if not message.reply_to_message:
        await message.edit(lang("not_reply"))
        return
    count = await delete_batches(client, message.chat.id, _range_ids(client, message))
    if command_prefix(message) == "-":
        count = max(
            0, count - 1
        )  # Legacy notification counts messages after the reply.
    await finish_prune(partial(send_prune_notify, client, message), count, count)


@listener(
    is_plugin=False,
    outgoing=True,
    command="selfprune",
    need_admin=True,
    description=lang("sp_des"),
    parameters=lang("sp_parameters"),
)
async def self_prune(bot: Client, message: Message):
    offset = 0
    if len(message.parameter) == 1:
        try:
            count = message_count(message.parameter[0])
        except ValueError:
            await message.edit(lang("arg_error"))
            return
        await message.delete()
    elif not message.parameter:
        offset = message.reply_to_message.id if message.reply_to_message else 0
        if not offset:
            return await message.edit(lang("arg_error"))
        count = max(0, message.id - offset)
        if command_prefix(message) == "-":
            offset += 1  # Telethon's min_id excluded the replied-to message.
    else:
        return await message.edit(lang("arg_error"))
    identifiers = _sender_ids(bot, message, "me", offset=offset)
    removed = await delete_batches(bot, message.chat.id, identifiers, count)
    await finish_prune(
        partial(send_prune_notify, bot, message), removed, count, "sp_hint"
    )


@listener(
    is_plugin=False,
    outgoing=True,
    command="yourprune",
    need_admin=True,
    description=lang("yp_des"),
    parameters=lang("sp_parameters"),
)
async def your_prune(bot: Client, message: Message):
    target = message.reply_to_message
    author = target and (target.from_user or getattr(target, "sender_chat", None))
    if not author:
        return await message.edit(lang("not_reply"))
    sender = author.id
    if len(message.parameter) != 1:
        return await message.edit(lang("arg_error"))
    try:
        count = message_count(message.parameter[0])
    except ValueError:
        return await message.edit(lang("arg_error"))
    with contextlib.suppress(Exception):
        await message.delete()
    identifiers = _sender_ids(bot, message, sender)
    removed = await delete_batches(bot, message.chat.id, identifiers, count)
    await finish_prune(
        partial(send_prune_notify, bot, message), removed, count, "yp_hint"
    )


@listener(
    is_plugin=False,
    outgoing=True,
    command="del",
    need_admin=True,
    description=lang("del_des"),
)
async def delete(message: Message):
    """Deletes the message you replied to."""
    if target := message.reply_to_message:
        with contextlib.suppress(Exception):
            await target.delete()
        await message.delete()
        await log(lang("del_notification"))
    else:
        await message.delete()


async def send_prune_notify(bot: Client, message: Message, count_buffer, count):
    return await bot.send_message(
        message.chat.id,
        f"{lang('spn_deleted')} {count_buffer!s} / {count!s} {lang('prune_hint2')}",
        message_thread_id=message.message_thread_id,
    )
