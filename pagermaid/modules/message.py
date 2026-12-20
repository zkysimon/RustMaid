"""Pagermaid message plugin."""

from pyrogram.enums import ChatType
from pyrogram.errors import (  # noqa: F401 - legacy plugin exports
    ChatForwardsRestricted,
    FloodWait,
    Forbidden,
    MessageIdInvalid,
)

from pagermaid.common._message_text import log_message, repeat_count, sender_lines
from pagermaid.common._plugin_backend import command_prefix
from pagermaid.config import Config  # noqa: F401 - legacy plugin export
from pagermaid.enums import Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.bot_utils import log  # noqa: F401 - legacy plugin export


def _user_lines(user, *, language=False):
    lines = sender_lines(
        user, bot_field="is_bot", extra_field="dc_id", extra_label="dc"
    )
    if language and getattr(user, "language_code", None):
        lines.append(f"lang_code: `{user.language_code}`")
    return lines


async def _forward_reply(message, chat_id):
    if not message.reply_to_message:
        return False
    await message.reply_to_message.forward(chat_id)
    return True


@listener(is_plugin=False, outgoing=True, command="id", description=lang("id_des"))
async def userid(message: Message):
    reply = message.reply_to_message
    chat = message.chat
    lines = [f"Message ID: `{message.id}`", "", "**Chat**", f"id:`{chat.id}`"]
    modify = command_prefix(message) == "-"
    if chat.type in (ChatType.PRIVATE, ChatType.BOT):
        if modify and chat.first_name is None:
            lines.append(f"**{lang('id_da')}**")
        else:
            lines.append(f"first_name: `{chat.first_name}`")
        if chat.last_name:
            lines.append(f"last_name: `{chat.last_name}`")
        if chat.username:
            lines.append(f"username: @{chat.username}")
        if modify:
            peer = getattr(message, "from_user", None)
            if not peer or peer.id != chat.id:
                peer = chat
            if code := getattr(peer, "language_code", None):
                lines.append(f"lang_code: `{code}`")
    elif chat.type in (
        ChatType.GROUP,
        ChatType.SUPERGROUP,
        ChatType.FORUM,
        ChatType.CHANNEL,
    ):
        lines.append(f"title: `{chat.title}`")
        if message.topic:
            lines.extend(
                (
                    f"topic title: `{message.topic.title}`",
                    f"topic ID: `{message.topic.id}`",
                )
            )
        if not hasattr(chat, "username"):
            return await message.edit(lang("leave_not_group"))
        if chat.username:
            lines.append(f"username: @{chat.username}")
        lines.append(f"protected: `{chat.has_protected_content}`")
    lines.append("")
    if reply:
        lines.extend((lang("id_hint"), f"Message ID: `{reply.id}`"))
        for field in ("photo", "video", "document"):
            media = getattr(reply, field, None)
            if media and media.file_id:
                lines.append(f"{field}_id: `{media.file_id}`")
        if reply.from_user:
            lines.extend(("", "**User**", f"id: `{reply.from_user.id}`"))
            lines.extend(_user_lines(reply.from_user, language=modify))
        if reply.sender_chat:
            lines.extend(
                (
                    "",
                    "**Chat**",
                    f"id: `{reply.sender_chat.id}`",
                    f"title: `{reply.sender_chat.title}`",
                )
            )
            if reply.sender_chat.username:
                lines.append(f"username: @{reply.sender_chat.username}")
        if reply.forward_from_chat:
            source = reply.forward_from_chat
            lines.extend(
                (
                    "",
                    "**Forward From Channel**",
                    f"id: `{source.id}`",
                    f"title: `{source.title}`",
                )
            )
            if source.username:
                lines.append(f"username: @{source.username}")
            if reply.forward_from_message_id:
                lines.append(f"message_id: `{reply.forward_from_message_id}`")
            signature = (
                getattr(reply, "forward_signature", None) or reply.forward_sender_name
            )
            if signature:
                lines.append(f"post_author: `{signature}`")
        elif reply.forward_from:
            lines.extend(
                ("", "**Forward From User**", f"id: `{reply.forward_from.id}`")
            )
            lines.extend(_user_lines(reply.forward_from, language=modify))
        elif reply.forward_sender_name:
            lines.extend(
                (
                    "",
                    "**Forward From User**",
                    f"sender_name: `{reply.forward_sender_name}`",
                )
            )
        if modify and getattr(reply, "forward_date", None):
            lines.append(f"date: `{reply.forward_date}`")
    await message.edit("\n".join(lines))


@listener(
    is_plugin=False,
    outgoing=True,
    command="uslog",
    description=lang("uslog_des"),
    parameters="<string>",
)
async def uslog(message: Message):
    return await log_message(message, _forward_reply)


@listener(
    is_plugin=False,
    outgoing=True,
    command="log",
    description=lang("log_des"),
    parameters="<string>",
)
async def logging(message: Message):
    return await log_message(message, _forward_reply, delete=message.safe_delete)


@listener(
    is_plugin=False,
    outgoing=True,
    command="re",
    description=lang("re_des"),
    parameters=lang("re_parameters"),
)
async def re(message: Message):
    reply = message.reply_to_message
    if not reply:
        await message.edit(lang("not_reply"))
        return
    count, error = repeat_count(message.arguments)
    if error:
        return await message.edit(lang(error))
    if message.chat.has_protected_content or getattr(
        reply, "has_protected_content", False
    ):
        await message.edit(lang("re_forbidden"))
        return
    await message.safe_delete()
    for _ in range(count):
        try:
            await reply.forward(
                reply.chat.id, message_thread_id=reply.message_thread_id
            )
        except (MessageIdInvalid, ChatForwardsRestricted):
            await message._client.send_message(
                message.chat.id,
                lang("re_forbidden"),
                message_thread_id=message.message_thread_id,
            )
            return
        except Exception:  # noqa: BLE001 - stop at the first failed forward
            return
