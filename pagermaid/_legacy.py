"""Plugin helpers from Modify 0728f96d and Pyro 2553fa99, before the utils split."""

import re
from functools import lru_cache
from os.path import exists
from pathlib import Path

from .config import Config
from .utils import lang, logs
from .version import pgm_telethon


async def log(message):
    """Write to the PagerMaid logger and, when enabled, the configured log chat."""
    logs.info(message.replace("`", '"'))
    if not Config.LOG:
        return
    from .services import bot

    if pgm_telethon:
        try:
            await bot.send_message(int(Config.LOG_ID), message)
        except ValueError:
            return
    else:
        await bot.send_message(Config.LOG_ID, message)


async def obtain_message(context) -> str:
    """Read command arguments or the replied-to text for an archived callback."""
    reply = await context.get_reply_message() if pgm_telethon else context.reply_to_message
    message = context.arguments or (reply.text if reply else None)
    if not message:
        raise ValueError(lang("msg_ValueError"))
    return message


if pgm_telethon:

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
else:

    async def upload_attachment(file_path, chat_id, reply_id, caption=None, thumb=None):
        from .utils.bot_utils import upload_attachment as upload

        return await upload(file_path, chat_id, reply_id, caption=caption, thumb=thumb)


@lru_cache(maxsize=1)
def _emoji_pattern():
    # The archive pinned emoji 1.7.0. Longest-first matching preserves its treatment
    # of flags, keycaps, skin tones, variation selectors and joined sequences.
    text = Path(__file__).with_name("_legacy_emoji.txt").read_text(encoding="utf-8")
    _, _, entries = text.partition("\n\n")
    return re.compile("|".join(re.escape(emoji) for emoji in entries.splitlines()))


def clear_emojis(target: str) -> str:
    return _emoji_pattern().sub("", target)
