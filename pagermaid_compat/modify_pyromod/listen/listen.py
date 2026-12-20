from typing import Optional  # noqa: F401 - compatibility export.

import telethon
from pagermaid_compat.modify.dependence import add_delete_message_job, get_sudo_list
from telethon.errors import MessageAuthorRequiredError

from ..methods.get_dialogs_list import get_dialogs_list as get_dialogs_list_func
from ..utils import patch, patchable
from ..utils.handler_priority import HandlerList
from ..utils.message import command_result, text_attachment


@patch(telethon.TelegramClient)
class TelegramClient(telethon.TelegramClient):
    @patchable
    def __init__(self, *args, **kwargs):
        self.old__init__(*args, **kwargs)
        handlers = HandlerList()
        for entry in self._event_builders:
            handlers.append(entry)
        self._event_builders = handlers

    @patchable
    async def get_dialogs_list(self: "telethon.TelegramClient"):
        return await get_dialogs_list_func(self)


@patch(telethon.tl.patched.Message)
class Message(telethon.tl.patched.Message):
    @patchable
    async def safe_delete(self, *args, **kwargs):
        try:
            return await self.delete(*args, **kwargs)
        except Exception:  # noqa: BLE001 - safe_delete is best-effort by contract.
            return False

    @patchable
    async def obtain_message(self) -> str | None:
        """Read command arguments or lazily fetch the original reply."""
        arguments = getattr(self, "arguments", None)
        if arguments:
            return arguments
        reply = await self.get_reply_message()
        return reply.text if reply else None

    @patchable
    async def delay_delete(self, delay: int = 60):
        add_delete_message_job(self, delay)

    @patchable
    async def edit(self, *args, **kwargs):
        text = args[0] if args else kwargs.get("message")
        no_reply = kwargs.pop("no_reply", False)
        if isinstance(text, str) and len(text) >= 4096:
            with text_attachment(text) as document:
                result = await self._client.send_file(
                    await self.get_input_chat(), document, reply_to=self.id
                )
            return command_result(self, result)

        kwargs.setdefault("link_preview", bool(self.web_preview))
        kwargs.setdefault("buttons", self.reply_markup)
        sudo_users = get_sudo_list()
        sudo = self.sender_id in sudo_users or self.chat_id in sudo_users
        if sudo and not self.out:
            if no_reply:
                return self
            kwargs["reply_to"] = self.reply_to_msg_id or self.id
            result = await self._client.send_message(
                await self.get_input_chat(), *args, **kwargs
            )
        else:
            chat = await self.get_input_chat()
            try:
                result = await self._client.edit_message(chat, self.id, *args, **kwargs)
            except MessageAuthorRequiredError:
                if sudo:
                    raise
                if no_reply:
                    return self
                kwargs["reply_to"] = self.id
                result = await self._client.send_message(chat, *args, **kwargs)
        return command_result(self, result)
