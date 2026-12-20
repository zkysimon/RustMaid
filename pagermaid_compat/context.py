"""Native SDK views of one update, shared by all callbacks for that packet."""

import asyncio
from contextvars import ContextVar

from .topics import current_topic, topic_for_update

_current = ContextVar("pagermaid_update", default=None)
_unset = object()


class EventViews:
    def __init__(self, primary, update, users, chats):
        self.primary = primary
        self.update = update
        self.users = users
        self.chats = chats
        self._pyro = self._modify = _unset
        self._parse_lock = self._build_lock = None
        self.active = False

    def __enter__(self):
        self.active = True
        self._topic_token = current_topic.set(topic_for_update(self.update, self.chats))
        self._token = _current.set(self)
        return self

    def __exit__(self, *exc):
        self.active = False
        _current.reset(self._token)
        current_topic.reset(self._topic_token)
        del self._token, self._topic_token
        # Detached plugin tasks inherit contextvars. Do not retain a full
        # Telegram update and its entity table after dispatch has finished.
        self._pyro = self._modify = _unset
        self.primary = self.update = self.users = self.chats = None

    async def pyrogram(self):
        if self._pyro is _unset:
            if self._parse_lock is None:
                self._parse_lock = asyncio.Lock()
            async with self._parse_lock:
                if self._pyro is _unset:
                    parser = self.primary.dispatcher.update_parsers.get(
                        type(self.update)
                    )
                    self._pyro = (
                        await parser(self.update, self.users, self.chats)
                        if parser is not None
                        else (None, type(None))
                    )
        return self._pyro

    async def telethon(self):
        if self._modify is _unset:
            if self._build_lock is None:
                self._build_lock = asyncio.Lock()
            async with self._build_lock:
                if self._modify is _unset:
                    from .transport import get_client, prepare_events

                    self._modify = await prepare_events(
                        get_client(self.primary), self.update, self.users, self.chats
                    )
        return self._modify


async def hook_arguments(message, hook, **extra):
    """Inject the client and message of the hook's own plugin dialect."""
    from pagermaid.inject import inject as pyro_inject

    function = getattr(hook, "__func__", hook)
    modify = getattr(function, "__globals__", {}).get(
        "__pagermaid_dialect__"
    ) == "modify" or getattr(function, "__module__", "").startswith(
        "pagermaid_compat.modify."
    )
    if modify:
        from pagermaid_compat.modify.inject import inject
    else:
        inject = pyro_inject

    views = _current.get()
    if message is not None and views is not None and views.active:
        from pyrogram.types import Message as PyroMessage
        from telethon import events

        if modify and isinstance(message, PyroMessage):
            builders = await views.telethon()
            if builders is not None:
                other = builders[events.MessageEdited] or builders[events.NewMessage]
            else:
                other = None
        elif not modify and isinstance(message, events.common.EventCommon):
            other, _ = await views.pyrogram()
        else:
            other = None
        if other is not None and other is not message:
            if modify:
                matches = getattr(message, "matches", None)
                if matches:
                    other.pattern_match = matches[0]
            else:
                match = getattr(message, "pattern_match", None)
                if match is not None:
                    other.matches = [match]
            for name in ("arguments", "parameter"):
                if hasattr(message, name):
                    setattr(other, name, getattr(message, name))
            message = other
    return inject(message, hook, **extra)
