"""
pyromod - A monkeypatcher add-on for Pyrogram
Copyright (C) 2020 Cezar H. <https://github.com/usernein>

This file is part of pyromod.

pyromod is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.

pyromod is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with pyromod.  If not, see <https://www.gnu.org/licenses/>.
"""

# Keep imports exposed to existing plugins by this module.
import asyncio
import contextlib  # noqa: F401
import functools  # noqa: F401
import inspect
from collections import OrderedDict  # noqa: F401
from typing import List, Optional, Union  # noqa: F401, UP035

import pyrogram
from pagermaid.dependence import add_delete_message_job, get_sudo_list
from pyrogram.enums import ChatType

from ..methods.get_dialogs_list import get_dialogs_list as get_dialogs_list_func
from ..methods.read_chat_history import read_chat_history as read_chat_history_func
from ..utils import patch, patchable
from ..utils.conversation import Conversation, _ask, _listen
from ..utils.errors import (
    ListenerCanceled,
    TimeoutConversationError,  # noqa: F401 - public compatibility import.
)
from ..utils.message import command_result, text_attachment

pyrogram.errors.ListenerCanceled = ListenerCanceled

# Retained for plugins that import these names from older pyromod releases.
LOCK = asyncio.Lock()
DONE = []
DONE_MAP = {}


@patch(pyrogram.Client)
class Client(pyrogram.Client):
    @patchable
    def __init__(self, *args, **kwargs):
        self.listening = {}
        self._mod_conversations = {}
        self.using_mod = True
        self.old__init__(*args, **kwargs)

    @patchable
    async def listen(self, chat_id, filters=None, timeout=None):
        return await _listen(self, None, chat_id, filters, timeout)

    @patchable
    async def ask(self, chat_id, text, filters=None, timeout=None, *args, **kwargs):
        return await _ask(self, None, chat_id, text, filters, timeout, *args, **kwargs)

    @patchable
    def clear_listener(self, chat_id, future):
        listener = self.listening.get(chat_id)
        if listener is not None and listener["future"] is future:
            del self.listening[chat_id]

    @patchable
    def cancel_listener(self, chat_id):
        if not isinstance(chat_id, int):
            chat_id = next(
                (
                    key
                    for key, entry in self.listening.items()
                    if entry.get("address") == chat_id
                ),
                chat_id,
            )
        listener = self.listening.pop(chat_id, None)
        if listener is not None and not listener["future"].done():
            listener["future"].set_exception(ListenerCanceled())

    @patchable
    def cancel_all_listener(self):
        for conversation in tuple(self._mod_conversations.values()):
            conversation.cancel()
        for chat_id in tuple(self.listening):
            self.cancel_listener(chat_id)

    cancel_all_listeners = cancel_all_listener

    @patchable
    def conversation(self, chat_id: int | str, once_timeout: int = 60, filters=None):
        return Conversation(self, chat_id, once_timeout, filters)

    @patchable
    async def read_chat_history(
        self: "pyrogram.Client", chat_id: int | str, max_id: int = 0
    ) -> bool:
        return await read_chat_history_func(self, chat_id, max_id)

    @patchable
    async def get_dialogs_list(self: "Client"):
        return await get_dialogs_list_func(self)


async def _invoke(callback, client, *args):
    """Run synchronous plugin code on the same executor as native handlers."""
    if inspect.iscoroutinefunction(callback) or inspect.iscoroutinefunction(
        callback.__call__
    ):
        return await callback(client, *args)
    result = await asyncio.get_running_loop().run_in_executor(
        client.executor, callback, client, *args
    )
    return await result if inspect.isawaitable(result) else result


async def _matches(filters, client, message):
    return not callable(filters) or await _invoke(filters, client, message)


def _available(listener):
    return not listener["future"].done() and not listener.get("claimed")


@patch(pyrogram.handlers.MessageHandler)
class MessageHandler(pyrogram.handlers.MessageHandler):
    @patchable
    def __init__(self, callback: callable, filters=None):
        self.user_callback = callback
        self.old__init__(self.resolve_listener, filters)

    @staticmethod
    async def resolve_listener_(self, client, message, *args):  # noqa: PLW0211
        chat_id = getattr(message.chat, "id", None)
        claim = getattr(message, "_pyromod_claim", None)
        if claim is not None and claim[0] is self:
            del message._pyromod_claim
            future = claim[1]
            listener = client.listening.get(chat_id)
            if (
                listener is not None
                and listener["future"] is future
                and not future.done()
            ):
                future.set_result(message)
                client.clear_listener(chat_id, future)
                return
            # A cancelled claim had bypassed this handler's ordinary filter.
            if not await _matches(self.filters, client, message):
                raise pyrogram.ContinuePropagation
        await _invoke(self.user_callback, client, message, *args)

    @patchable
    async def resolve_listener(self, client, message, *args):
        await MessageHandler.resolve_listener_(self, client, message, *args)

    @staticmethod
    async def check_(self, client: "Client", update: "Message"):  # noqa: PLW0211
        chat_id = getattr(update.chat, "id", None)
        listener = client.listening.get(chat_id)
        if listener is not None and _available(listener):
            # Serialize plugin filters for this wait only. Other chats and replacement
            # listeners can dispatch while a filter is awaiting a result.
            lock = listener.get("lock")
            if lock is None:
                lock = listener["lock"] = asyncio.Lock()
            async with lock:
                prompt = (
                    update.outgoing
                    and not update.edit_date
                    and (
                        listener.get("sending")
                        or listener.get("request_id") == update.id
                    )
                )
                if not prompt and _available(listener):
                    matched = await _matches(listener["filters"], client, update)
                    if (
                        matched
                        and client.listening.get(chat_id) is listener
                        and not listener["future"].done()
                    ):
                        listener["claimed"] = True
                        update._pyromod_claim = (self, listener["future"])
                        return True
        return await _matches(self.filters, client, update)

    @patchable
    async def check(self, client: "Client", update: "Message"):
        return await MessageHandler.check_(self, client, update)


@patch(pyrogram.handlers.EditedMessageHandler)
class EditedMessageHandler(pyrogram.handlers.EditedMessageHandler):
    __init__ = MessageHandler.__init__
    resolve_listener = MessageHandler.resolve_listener

    @patchable
    async def check(self, client, update):
        return await MessageHandler.check_(self, client, update)


@patch(pyrogram.types.Chat)
class Chat(pyrogram.types.Chat):
    @patchable
    def listen(self, *args, **kwargs):
        return self._client.listen(self.id, *args, **kwargs)

    @patchable
    def ask(self, *args, **kwargs):
        return self._client.ask(self.id, *args, **kwargs)

    @patchable
    def cancel_listener(self):
        return self._client.cancel_listener(self.id)


@patch(pyrogram.types.User)
class User(pyrogram.types.User):
    listen = Chat.listen
    ask = Chat.ask
    cancel_listener = Chat.cancel_listener


@patch(pyrogram.types.Message)
class Message(pyrogram.types.Message):
    @patchable
    async def safe_delete(self, revoke: bool = True):
        try:
            return await self._client.delete_messages(
                chat_id=self.chat.id, message_ids=self.id, revoke=revoke
            )
        except Exception:  # noqa: BLE001 - safe_delete is best-effort by contract.
            return False

    @patchable
    def obtain_message(self) -> str | None:
        """Read command arguments or the text of the message being replied to."""
        return getattr(self, "arguments", None) or (
            self.reply_to_message.text if self.reply_to_message else None
        )

    @patchable
    def obtain_user(self) -> int | None:
        if self.reply_to_message and self.reply_to_message.from_user:
            return self.reply_to_message.from_user.id
        parameters = getattr(self, "parameter", None)
        if parameters and len(parameters) == 1:
            argument = parameters[0]
            if argument.isdecimal():
                return int(argument)
            for entity in self.entities or ():
                if (
                    entity.type == pyrogram.enums.MessageEntityType.TEXT_MENTION
                    and entity.user
                ):
                    return entity.user.id
        if self.chat and self.chat.type == ChatType.PRIVATE:
            return self.chat.id
        return None

    @patchable
    async def delay_delete(self, delay: int = 60):
        add_delete_message_job(self, delay)

    @patchable
    async def edit_text(
        self,
        text: str | None = None,
        parse_mode: pyrogram.enums.ParseMode | None = None,
        entities: list[pyrogram.types.MessageEntity] | None = None,
        link_preview_options: pyrogram.types.LinkPreviewOptions | None = None,
        reply_markup: pyrogram.types.InlineKeyboardMarkup | None = None,
        rich_message: pyrogram.types.InputRichMessage | None = None,
        no_reply: bool | None = None,
    ) -> "Message":
        if text is not None and len(text) >= 4096:
            with text_attachment(text) as document:
                result = await self._client.send_document(
                    chat_id=self.chat.id,
                    document=document,
                    reply_parameters=pyrogram.types.ReplyParameters(message_id=self.id),
                )
            return command_result(self, result)

        sender = self.from_user or self.sender_chat
        sender_id = sender.id if sender else self.chat.id
        is_self = (
            self.from_user.is_self
            if self.from_user
            else (sender is None and self.chat.type == ChatType.PRIVATE)
        )
        sudo_users = get_sudo_list()
        sudo = sender_id in sudo_users or self.chat.id in sudo_users
        options = {
            "text": text,
            "entities": entities,
            "parse_mode": parse_mode,
            "link_preview_options": link_preview_options,
            "reply_markup": reply_markup,
        }
        if sudo and not is_self:
            if no_reply:
                return self
            target = self.reply_to_message or self
            result = await target.reply(**options)
        else:
            try:
                result = await self.oldedit_text(**options, rich_message=rich_message)
            except pyrogram.errors.MessageAuthorRequired:
                if sudo:
                    raise
                if no_reply:
                    return self
                result = await self.reply(**options)
        return command_result(self, result)

    edit = edit_text


@patch(pyrogram.dispatcher.Dispatcher)
class Dispatcher(pyrogram.dispatcher.Dispatcher):
    @patchable
    def remove_all_handlers(self):
        with self._groups_lock:
            self.groups = {}

    @patchable
    def add_handler(self, handler, group: int, first: bool = False):
        if not first:
            return self.oldadd_handler(handler, group)
        with self._groups_lock:
            groups = self._copy_groups()
            groups.setdefault(group, []).insert(0, handler)
            self.groups = dict(sorted(groups.items()))
