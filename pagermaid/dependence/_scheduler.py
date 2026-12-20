import contextlib
import datetime
from typing import TYPE_CHECKING

import pytz
from apscheduler.schedulers.asyncio import AsyncIOScheduler

from pagermaid.config import Config
from pagermaid.version import pgm_pyrogram

if TYPE_CHECKING:
    from pagermaid.enums import Message

scheduler = AsyncIOScheduler(timezone=pytz.timezone(Config.TIME_ZONE))


async def delete_message(message: "Message") -> bool:
    with contextlib.suppress(Exception):
        await message.delete()
        return True
    return False


def add_delete_message_job(message: "Message", delete_seconds: int = 60):
    chat_id = message.chat.id if pgm_pyrogram else message.chat_id
    job_id = f"{chat_id}|{message.id}|delete_message"
    scheduler.add_job(
        delete_message,
        "date",
        id=job_id,
        name=job_id,
        args=[message],
        run_date=datetime.datetime.now(pytz.timezone(Config.TIME_ZONE))
        + datetime.timedelta(seconds=delete_seconds),
        replace_existing=True,
    )
