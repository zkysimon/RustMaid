"""Module to automate message deletion."""

import contextlib
from asyncio import sleep  # noqa: F401 - legacy plugin export
from functools import partial

from pagermaid.common._prune import delete_batches, finish_prune, message_count
from ..enums import Message
from ..enums.command import CommandHandler
from ..listener import listener  # noqa: F401 - legacy import
from pagermaid.utils import lang
from ..utils.bot_utils import log


def _entry(command):
    """Expose the original callable handler without installing another listener."""

    def decorate(function):
        return CommandHandler(function, command)

    return decorate


async def _range_ids(context, chat):
    first, last = context.reply_to_msg_id, context.id
    if last < first:
        return
    found = False
    async for item in context.client.iter_messages(
        chat, min_id=first, max_id=last + 1, limit=last - first + 1
    ):
        if first < item.id <= last:
            yield item.id
            found = True
    if found:
        # Telethon's min_id is exclusive. Include the replied-to message once.
        yield first


async def _sender_ids(message, sender, *, offset=0):
    async for item in message.client.iter_messages(
        message.chat_id, from_user=sender, min_id=offset, max_id=message.id + 1
    ):
        if offset < item.id <= message.id:
            yield item.id


@_entry("prune")
async def prune(context: Message):
    if not context.reply_to_msg_id:
        await context.edit(lang("not_reply"))
        return
    chat = await context.get_input_chat()
    removed = await delete_batches(context.client, chat, _range_ids(context, chat))
    # The Modify notification counts the messages after the reply.
    count = max(removed - 1, 0)
    await finish_prune(partial(send_prune_notify, context), count, count)


@_entry("selfprune")
async def self_prune(message: Message):
    offset = 0
    if len(message.parameter) == 1:
        try:
            count = message_count(message.parameter[0])
        except ValueError:
            await message.edit(lang("arg_error"))
            return
        await message.delete()
    elif not message.parameter:
        offset = message.reply_to_msg_id
        if not offset:
            return await message.edit(lang("arg_error"))
        count = max(0, message.id - offset)
    else:
        return await message.edit(lang("arg_error"))
    identifiers = _sender_ids(message, "me", offset=offset)
    removed = await delete_batches(message.client, message.chat_id, identifiers, count)
    await finish_prune(partial(send_prune_notify, message), removed, count, "sp_hint")


async def selfprune(context):
    """Historical Modify plugin entry point, including calls with context=."""
    return await self_prune(context)


@_entry("yourprune")
async def your_prune(message: Message):
    if not message.reply_to_msg_id:
        return await message.edit(lang("not_reply"))
    target = await message.get_reply_message()
    if not target or target.sender_id is None:
        return await message.edit(lang("not_reply"))
    sender = target.sender_id
    if len(message.parameter) != 1:
        return await message.edit(lang("arg_error"))
    try:
        count = message_count(message.parameter[0])
    except ValueError:
        return await message.edit(lang("arg_error"))
    with contextlib.suppress(Exception):
        await message.delete()
    identifiers = _sender_ids(message, sender)
    removed = await delete_batches(message.client, message.chat_id, identifiers, count)
    await finish_prune(partial(send_prune_notify, message), removed, count, "yp_hint")


@_entry("del")
async def delete(message: Message):
    """Deletes the message you replied to."""
    target = await message.get_reply_message()
    if message.reply_to_msg_id:
        with contextlib.suppress(Exception):
            await target.delete()
        await message.safe_delete()
        await log(lang("del_notification"))
    else:
        await message.safe_delete()


async def send_prune_notify(context: "Message", count_buffer, count):
    return await context.client.send_message(
        context.chat_id,
        f"{lang('spn_deleted')} {count_buffer} / {count} {lang('prune_hint2')}",
    )
