from typing import TYPE_CHECKING, List, Optional  # noqa: F401, UP035 - compatibility exports.

from apscheduler.schedulers.asyncio import AsyncIOScheduler
from telethon import TelegramClient as OldClient
from telethon.tl.patched import Message as OldMessage

if TYPE_CHECKING:
    from telethon.tl.custom import Dialog
    from telethon.types import User


class Message(OldMessage):
    arguments: str
    parameter: list

    if TYPE_CHECKING:

        async def obtain_message(self) -> str | None: ...
        async def delay_delete(self, delay: int = 60) -> None: ...

    async def safe_delete(self) -> None:
        return await super().safe_delete()


class Client(OldClient):
    # The class name also identifies this service to plugin argument injection.
    me: "User | None" = None
    job: AsyncIOScheduler | None = None

    if TYPE_CHECKING:

        async def get_dialogs_list(self) -> list["Dialog"]: ...
