# These typing aliases were also importable from the plugin-facing module.
from typing import TYPE_CHECKING, List, Optional, Union  # noqa: F401, UP035

from apscheduler.schedulers.asyncio import AsyncIOScheduler
from pyrogram import Client as OldClient
from pyrogram.types import Chat as OldChat
from pyrogram.types import Dialog
from pyrogram.types import Message as OldMessage
from pyromod.utils.conversation import Conversation


# At runtime these classes inherit the methods installed on native SDK objects.
class Message(OldMessage):
    arguments: str
    parameter: list
    forum_topic: bool | None = None
    chat: "Chat"

    if TYPE_CHECKING:

        def obtain_message(self) -> str | None: ...
        def obtain_user(self) -> int | None: ...
        async def delay_delete(self, delay: int = 60) -> None: ...
        async def safe_delete(self, revoke: bool = True) -> int | bool: ...


class Client(OldClient):
    job: AsyncIOScheduler | None = None

    if TYPE_CHECKING:

        async def listen(self, chat_id, filters=None, timeout=None) -> Message: ...
        async def ask(
            self, chat_id, text, filters=None, timeout=None, *args, **kwargs
        ) -> Message: ...
        def cancel_listener(self, chat_id): ...
        def cancel_all_listener(self): ...
        def cancel_all_listeners(self): ...
        def conversation(
            self, chat_id: int | str, once_timeout: int = 60, filters=None
        ) -> Conversation: ...
        async def get_dialogs_list(self) -> list[Dialog]: ...


class Chat(OldChat):
    is_forum: bool | None = None

    async def listen(self, chat_id, filters=None, timeout=None) -> Message | None:
        return await self._client.listen(chat_id, filters, timeout)

    async def ask(
        self, chat_id, text, filters=None, timeout=None, *args, **kwargs
    ) -> Message | None:
        return await self._client.ask(chat_id, text, filters, timeout, *args, **kwargs)

    def cancel_listener(self, chat_id):
        return self._client.cancel_listener(chat_id)
