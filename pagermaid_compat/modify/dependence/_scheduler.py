"""Schedule deletion of a Telethon message on the application scheduler."""

import datetime
from typing import TYPE_CHECKING

import pytz
from apscheduler.schedulers.asyncio import AsyncIOScheduler as AsyncIOScheduler
from pagermaid.config import Config
from pagermaid.dependence._scheduler import delete_message, scheduler

from ..version import pgm_pyrogram as pgm_pyrogram


if TYPE_CHECKING:
    from ..enums import Message


def add_delete_message_job(message: "Message", delete_seconds: int = 60):
    job_id = f"{message.chat_id}|{message.id}|delete_message"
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
