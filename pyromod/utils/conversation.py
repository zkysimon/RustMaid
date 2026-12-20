import asyncio
import functools
from contextlib import asynccontextmanager
from contextvars import ContextVar
from typing import Union  # noqa: F401 - compatibility export.

from pyrogram import utils

# Plugins have historically imported these native peer types from here.
from pyrogram.raw.types import (  # noqa: F401
    InputPeerChannel,
    InputPeerChat,
    InputPeerSelf,
    InputPeerUser,
)

from .errors import AlreadyInConversationError, TimeoutConversationError

# Bound chat/user helpers inherit the enclosing conversation, including in child tasks.
_scopes = ContextVar("pyromod_conversation_scopes", default=())


@asynccontextmanager
async def _pending(client, chat_id, filters, owner):
    address = chat_id
    if not isinstance(chat_id, int):
        chat_id = (await client.get_chat(chat_id)).id
    if owner is not None and owner._cancelled:
        raise asyncio.CancelledError("The conversation was cancelled before")

    active = client._mod_conversations.get(chat_id)
    if owner is None and active is not None and active._scope in _scopes.get():
        owner = active
    previous = client.listening.get(chat_id)
    if (active is not None and active is not owner) or (
        previous is not None and not previous["future"].done()
    ):
        raise AlreadyInConversationError()

    future = asyncio.get_running_loop().create_future()
    if owner is not None:
        owner._chat_id = chat_id
    listener = {
        "future": future,
        "filters": filters,
        "owner": owner,
        "address": address,
    }
    client.listening[chat_id] = listener
    try:
        yield listener
    finally:
        client.clear_listener(chat_id, future)
        if not future.done():
            future.cancel()
        elif not future.cancelled():
            # A failed or cancelled send may exit before ask can await the reply.
            future.exception()


async def _receive(future, timeout):
    try:
        return await asyncio.wait_for(future, timeout)
    except asyncio.TimeoutError as exc:
        raise TimeoutConversationError() from exc


async def _listen(client, owner, chat_id, filters, timeout):
    async with _pending(client, chat_id, filters, owner) as listener:
        return await _receive(listener["future"], timeout)


async def _ask(client, owner, chat_id, text, filters, timeout, *args, **kwargs):
    async with _pending(client, chat_id, filters, owner) as listener:
        # A fast reply may be dispatched before send_message returns to this task.
        listener["sending"] = True
        request = await client.send_message(chat_id, text, *args, **kwargs)
        listener["sending"] = False
        listener["request_id"] = request.id
        response = await _receive(listener["future"], timeout)
        response.request = request
        return response


def _checks_cancelled(f):
    @functools.wraps(f)
    def wrapper(self, *args, **kwargs):
        if self._cancelled:
            raise asyncio.CancelledError("The conversation was cancelled before")
        return f(self, *args, **kwargs)

    return wrapper


class Conversation:
    def __init__(
        self, client, chat_id: int | str, once_timeout: int = 60, filters=None
    ):
        self._client = client
        self._chat_id = chat_id
        self._once_timeout = once_timeout
        self._filters = filters
        self._scope = None
        self._cancelled = False

    @_checks_cancelled
    async def send_message(self, *args, **kwargs):
        return await self._client.send_message(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_media_group(self, *args, **kwargs):
        return await self._client.send_media_group(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_photo(self, *args, **kwargs):
        return await self._client.send_photo(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_document(self, *args, **kwargs):
        return await self._client.send_document(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_sticker(self, *args, **kwargs):
        return await self._client.send_sticker(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_voice(self, *args, **kwargs):
        return await self._client.send_voice(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def send_video(self, *args, **kwargs):
        return await self._client.send_video(self._chat_id, *args, **kwargs)

    @_checks_cancelled
    async def ask(self, text, filters=None, timeout=None, *args, **kwargs):
        return await _ask(
            self._client,
            self,
            self._chat_id,
            text,
            self._filters if filters is None else filters,
            self._once_timeout if timeout is None else timeout,
            *args,
            **kwargs,
        )

    @_checks_cancelled
    async def get_response(self, filters=None, timeout=None):
        return await _listen(
            self._client,
            self,
            self._chat_id,
            self._filters if filters is None else filters,
            self._once_timeout if timeout is None else timeout,
        )

    def mark_as_read(self, message=None):
        return self._client.read_chat_history(
            self._chat_id, max_id=message.id if message else 0
        )

    def cancel(self):
        self._cancelled = True
        if self._client._mod_conversations.get(self._chat_id) is self:
            del self._client._mod_conversations[self._chat_id]
        listener = self._client.listening.get(self._chat_id)
        if listener is not None and listener.get("owner") is self:
            self._client.cancel_listener(self._chat_id)

    async def __aenter__(self):
        self._peer_chat = await self._client.resolve_peer(self._chat_id)
        if isinstance(self._peer_chat, InputPeerSelf):
            self._chat_id = (await self._client.get_chat(self._chat_id)).id
        else:
            self._chat_id = utils.get_peer_id(self._peer_chat)
        if (
            self._scope is not None
            or self._chat_id in self._client._mod_conversations
            or self._chat_id in self._client.listening
        ):
            raise AlreadyInConversationError()
        self._scope = object()
        _scopes.set((*_scopes.get(), self._scope))
        self._client._mod_conversations[self._chat_id] = self
        self._cancelled = False
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb):
        self.cancel()
        _scopes.set(tuple(scope for scope in _scopes.get() if scope is not self._scope))
        self._scope = None
