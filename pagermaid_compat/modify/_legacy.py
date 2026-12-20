"""Archived Modify helpers that accept Telethon messages and file options."""

from os.path import exists

from pagermaid._legacy import clear_emojis
from pagermaid.config import Config
from pagermaid.utils import lang, logs

__all__ = ["clear_emojis", "log", "obtain_message", "upload_attachment"]


async def log(message):
    logs.info(message.replace("`", '"'))
    if Config.LOG:
        from .services import bot

        try:
            await bot.send_message(int(Config.LOG_ID), message)
        except ValueError:
            return


async def obtain_message(context) -> str:
    reply = await context.get_reply_message()
    text = context.arguments or (reply.text if reply else None)
    if not text:
        raise ValueError(lang("msg_ValueError"))
    return text


async def upload_attachment(
    file_path, chat_id, reply_id, caption=None, preview=None, document=None, thumb=None
):
    if not exists(file_path):
        return False
    from .services import bot

    await bot.send_file(
        chat_id,
        file_path,
        reply_to=reply_id,
        caption=caption,
        link_preview=preview,
        force_document=document,
        thumb=thumb,
    )
    return True
