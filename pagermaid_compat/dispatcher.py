"""Dispatch one Pyrogram queue through the two SDKs' native subscriptions."""

import asyncio
import inspect
import logging
import threading
from collections import OrderedDict, defaultdict, deque
from contextlib import contextmanager
from contextvars import ContextVar
from copy import copy
from functools import partial, wraps
from itertools import count
from types import MethodType

import pyrogram
from _pagermaid_native import Router
from pyrogram import raw, utils
from pyrogram.handlers import (
    EditedMessageHandler,
    ErrorHandler,
    Handler,
    MessageHandler,
    RawUpdateHandler,
)
from telethon import errors, events
from telethon.tl.custom.conversation import Conversation

from . import plugin_health
from .context import EventViews
from .prefixes import packet_scope, routing_text
from .transport import get_client

log = logging.getLogger(__name__)
_active = ContextVar("pagermaid_handler_event", default=None)
_STOP = (pyrogram.StopPropagation, events.StopPropagation)
_SHORT_MESSAGES = (raw.types.UpdateShortMessage, raw.types.UpdateShortChatMessage)
_MESSAGE_KINDS = {MessageHandler: "new", EditedMessageHandler: "edit"}
_BUILDER_KINDS = {events.NewMessage: "new", events.MessageEdited: "edit"}
_BUILT_EVENT = "telethon.Event"


def _handler_kind(handler):
    cls = type(handler)
    if cls in _MESSAGE_KINDS:
        return _MESSAGE_KINDS[cls]
    if (
        cls is not RawUpdateHandler
        and getattr(pyrogram.handlers, cls.__name__, None) is cls
    ):
        return cls.__name__
    # A plugin subclass can implement several handler interfaces.
    return "*"


def current_event():
    """Return the exact SDK event being filtered or delivered in this dispatch."""
    reference = _active.get()
    return reference[0] if reference else None


@contextmanager
def _delivering(event):
    # A detached plugin task inherits the context but must not pin the packet.
    reference = [event]
    token = _active.set(reference)
    try:
        yield
    finally:
        reference.clear()
        _active.reset(token)


def _share_executor_context(primary):
    # Pyrogram filters and pyromod's sync user_callback submit work themselves.
    # Keep the existing per-client executor and its normal shutdown semantics.
    submit = primary.executor.submit

    @wraps(submit)
    def submit_callback(fn, /, *args, **kwargs):
        return plugin_health.submit_plugin_work(primary, submit, fn, args, kwargs)

    primary.executor.submit = submit_callback


async def _packet_key(views, typed_handlers):
    update = views.update
    primary = views.primary
    dispatcher = primary.dispatcher
    if isinstance(update, raw.types.UpdateShort):
        update = update.update
    if isinstance(update, dispatcher.NEW_MESSAGE_UPDATES + _SHORT_MESSAGES):
        kind = "new"
    elif isinstance(update, dispatcher.EDIT_MESSAGE_UPDATES):
        kind = "edit"
    else:
        # Ordinary messages are classified without parsing or fetching a reply.
        # For all other SDK parsers, their actual return type is authoritative.
        if typed_handlers and type(views.update) in dispatcher.update_parsers:
            _, handler_type = await views.pyrogram()
            return _MESSAGE_KINDS.get(handler_type, handler_type.__name__), ""
        return type(update).__name__, ""

    message = update.message
    text = message if isinstance(message, str) else getattr(message, "message", "")
    listening = getattr(primary, "listening", None)
    if listening:
        peer = getattr(message, "peer_id", None)
        if peer is None or utils.get_peer_id(peer) in listening:
            kind += "-listen"
    return kind, text or ""


def _hint(handler, callback):
    for owner in (handler, callback, getattr(handler, "user_callback", None)):
        value = getattr(owner, "_pagermaid_route", None)
        if (
            isinstance(value, tuple)
            and len(value) == 2
            and all(isinstance(part, str) and part for part in value)
        ):
            return value
    return "", ""


class _Subscriptions:
    """Observe the SDK registries. Workers hold immutable per-packet snapshots."""

    def __init__(self, primary):
        self.dispatcher = primary.dispatcher
        self.modify = get_client(primary)
        self.health = plugin_health.for_client(primary)
        # Include SDK-internal writers such as stop(clear_handlers=True). Native
        # registration re-enters this lock while publishing its copy-on-write map.
        self.lock = self.dispatcher._groups_lock = threading.RLock()
        self.serial = count()
        self.groups = None
        self.pyro = {}
        self.builders = None
        self.tele = ()
        self.compiled = None

        self._read_groups()
        self._watch_builders()
        self._watch_pyro()
        self.modify._dispatch_event = self._deliver_built_event

        # A registered Telethon callback can expand into multiple builders, and
        # removal iterates backwards over the list. Serialize each whole operation.
        for name in ("add_event_handler", "remove_event_handler"):
            method = getattr(self.modify, name)
            setattr(self.modify, name, self._observe(method, self._ensure_builders))

    def _observe(self, method, changed=None):
        @wraps(method)
        def mutate(*args, **kwargs):
            with self.lock:
                try:
                    return method(*args, **kwargs)
                finally:
                    if changed is not None:
                        changed()

        return mutate

    def _watch_pyro(self):
        add = self.dispatcher.add_handler
        remove = self.dispatcher.remove_handler

        @wraps(add)
        def add_handler(handler, group, *args, **kwargs):
            with self.lock:
                self._read_groups()
                result = add(handler, group, *args, **kwargs)
                entry = (handler, next(self.serial))
                members = self.pyro.setdefault(group, [])
                first = args[0] if args else kwargs.get("first", False)
                if first:
                    members.insert(0, entry)
                else:
                    members.append(entry)
                self.groups = self.dispatcher.groups
                self.compiled = None
                return result

        @wraps(remove)
        def remove_handler(handler, group):
            with self.lock:
                self._read_groups()
                result = remove(handler, group)
                # Native remove deletes the first occurrence, even when the same
                # object was installed twice with a Modify handler in between.
                del self.pyro[group][self.groups[group].index(handler)]
                if not self.pyro[group]:
                    del self.pyro[group]
                self.groups = self.dispatcher.groups
                self.compiled = None
                return result

        self.dispatcher.add_handler = add_handler
        self.dispatcher.remove_handler = remove_handler
        clear = getattr(self.dispatcher, "remove_all_handlers", None)
        if clear is not None:
            self.dispatcher.remove_all_handlers = self._observe(
                clear, self._read_groups
            )

    def _stamp(self, items, previous):
        # Keep separate admissions even when the same object is registered twice.
        if not items:
            return []
        known = defaultdict(deque)
        for item, serial in previous:
            known[id(item)].append(serial)
        stamped = []
        for item in items:
            orders = known.get(id(item))
            stamped.append((item, orders.popleft() if orders else next(self.serial)))
        return stamped

    def _read_groups(self):
        groups = self.dispatcher.groups
        if groups is not self.groups or len(groups) != len(self.pyro):
            # The pinned dispatcher and pyromod publish copy-on-write group maps.
            self.pyro = {
                group: self._stamp(handlers, self.pyro.get(group, ()))
                for group, handlers in groups.items()
            }
            self.groups = groups
            self.compiled = None

    def _read_builders(self):
        self._read_groups()
        self.tele = self._stamp(self.modify._event_builders, self.tele)
        self.compiled = None

    def _ensure_builders(self):
        if self.modify._event_builders is not self.builders:
            self._watch_builders()

    def _watch_builders(self):
        # Preserve list behavior, including Modify's priority-aware append. The
        # native SDK mutates this list in place, and plugin reload calls clear().
        original = self.modify._event_builders
        base = type(original)
        mutators = (
            "append",
            "extend",
            "insert",
            "clear",
            "pop",
            "remove",
            "reverse",
            "sort",
            "__delitem__",
            "__setitem__",
            "__iadd__",
            "__imul__",
        )
        namespace = {
            name: self._observe(getattr(base, name), self._read_builders)
            for name in mutators
        }

        # Fast paths for the native list and the priority list's insert. A
        # priority-aware append calls insert itself, which already records it.
        def append(entries, pair):
            with self.lock:
                result = base.append(entries, pair)
                if entries is self.builders and len(entries) != len(self.tele):
                    if entries[-1] is pair and len(entries) == len(self.tele) + 1:
                        self.tele.append((pair, next(self.serial)))
                        self.compiled = None
                    else:
                        self._read_builders()
                return result

        def insert(entries, index, pair):
            with self.lock:
                list.insert(entries, index, pair)
                if entries is self.builders:
                    self.tele.insert(index, (pair, next(self.serial)))
                    self.compiled = None

        namespace["append"] = append
        if base.insert is list.insert:
            namespace["insert"] = insert
        watched = type("ObservedEventBuilders", (base,), namespace)
        self.builders = self.modify._event_builders = watched(original)
        self._read_builders()

    def snapshot(self):
        with self.lock:
            self._read_groups()
            self._ensure_builders()
            if self.compiled is None:
                self.compiled = self._compile()
            return self.compiled

    async def _deliver_built_event(self, event):
        # Telethon's AlbumHack timer emits a completed Event for several packets.
        # Submit that event through the same index and callback delivery path.
        router, slots, _ = self.snapshot()
        with self.health.packet_generation():
            await _deliver(self, slots, router.match(_BUILT_EVENT, ""), event=event)

    def _compile(self):
        rows = []
        for group, handlers in self.pyro.items():
            for handler, serial in handlers:
                if isinstance(handler, ErrorHandler):
                    # The dispatcher consults these if a Pyrogram callback fails.
                    continue
                kind = _handler_kind(handler)
                hint = (
                    _hint(handler, handler.callback)
                    if kind in ("new", "edit")
                    else ("", "")
                )
                rows.append((serial, group, "pyro", kind, hint, handler, None))

        for (builder, callback), serial in self.tele:
            group = getattr(callback, "_priority", 50)
            kind = _BUILDER_KINDS.get(type(builder), "*")
            hint = _hint(builder, callback) if kind != "*" else ("", "")
            rows.append((serial, group, "modify", kind, hint, builder, callback))

        # An explicit insertion before existing members (e.g. first=True) takes
        # their position. Ordinary ties across SDKs retain registration order.
        earliest = {}
        ordered = []
        for row in reversed(rows):
            serial, group, sdk = row[:3]
            key = (sdk, group)
            serial = earliest[key] = min(serial, earliest.get(key, serial))
            ordered.append((serial, row))
        ordered.reverse()
        ordered.sort(key=lambda item: item[0])

        slots, records = [], []
        for slot, (_, row) in enumerate(ordered):
            _, group, sdk, kind, (command, prefixes), handler, callback = row
            slots.append((sdk, group, handler, callback))
            records.append((slot, group, sdk, kind, command, prefixes))
            if kind in ("new", "edit"):
                if sdk == "modify":
                    records.append((slot, group, sdk, _BUILT_EVENT, "", ""))
                # A pyromod wait may claim a reply even when this message handler's
                # ordinary command filter would reject it. Keep the real check.
                records.append(
                    (
                        slot,
                        group,
                        sdk,
                        kind + "-listen",
                        "" if sdk == "pyro" else command,
                        prefixes,
                    )
                )
        typed_handlers = any(
            sdk == "pyro" and kind not in ("*", "new", "edit")
            for _, _, sdk, kind, *_ in rows
        )
        return Router(records), tuple(slots), typed_handlers


async def _pyro_callback(primary, callback, args):
    if inspect.iscoroutinefunction(callback) or inspect.iscoroutinefunction(
        callback.__call__
    ):
        return await callback(primary, *args)
    result = await asyncio.get_running_loop().run_in_executor(
        primary.executor, callback, primary, *args
    )
    return await result if inspect.isawaitable(result) else result


def _filter_owner(condition, fallback):
    if condition is None:
        return fallback
    pending = [condition]
    seen = set()
    external = {}
    while pending:
        item = pending.pop()
        if id(item) in seen:
            continue
        seen.add(id(item))
        for origin in (item, type(item).__call__):
            candidate = plugin_health.owner_of(origin)
            if candidate.plugin:
                external[candidate.key] = candidate
                break
        else:
            if type(item) in (pyrogram.filters.AndFilter, pyrogram.filters.OrFilter):
                pending.extend((item.base, item.other))
            elif type(item) is pyrogram.filters.InvertFilter:
                pending.append(item.base)
    if len(external) == 1:
        return next(iter(external.values()))
    if external:
        # Multiple third-party components: isolate this composite registration.
        return plugin_health.owner_of(condition)
    return fallback


def _protect_listener(primary, event):
    listening = getattr(primary, "listening", None)
    if not listening:
        return
    listener = listening.get(getattr(getattr(event, "chat", None), "id", None))
    if not listener:
        return
    condition = listener.get("filters")
    if not callable(condition) or listener.get("_pagermaid_checked") is condition:
        return listener
    owner = _filter_owner(condition, plugin_health.owner_of(condition))

    async def checked(client, message):
        result = await plugin_health.guarded_call(
            client, owner, partial(_pyro_callback, client, condition, (message,))
        )
        return result is not plugin_health.SKIPPED and result

    # Native pyromod still owns claiming, per-chat locking, and cancellation.
    listener["filters"] = listener["_pagermaid_checked"] = checked
    return listener


async def _reject_message(client, message):
    return False


def _release_claim(event, handler, listener):
    claim = getattr(event, "_pyromod_claim", None)
    if listener and claim and claim[0] is handler and listener["future"] is claim[1]:
        listener["claimed"] = False
        del event._pyromod_claim


def _built_event(built, builder):
    cls = type(builder)
    if getattr(cls.build, "__module__", "").startswith("plugins."):
        from .attribution import plugin_section

        with plugin_section(plugin_health.owner_of(cls.build).label):
            return built[cls]
    return built[cls]


async def _conversation_event(built, builder):
    event = _built_event(built, builder)
    if event:
        result = builder.filter(event)
        if inspect.isawaitable(result):
            result = await result
        if result:
            return event
    return None


async def _custom_waits(primary, conv, built):
    # Two workers can test the same waiting future. A timed-out or superseded
    # wait must never complete a replacement listener.
    for key, (builder, future) in tuple(conv._custom.items()):
        owner = _filter_owner(
            getattr(builder, "func", None), plugin_health.owner_of(builder)
        )
        event = await plugin_health.guarded_call(
            primary, owner, partial(_conversation_event, built, builder)
        )
        if (
            event is not plugin_health.SKIPPED
            and event is not None
            and conv._custom.get(key) == (builder, future)
        ):
            if not future.done():
                future.set_result(event)
            del conv._custom[key]


def _protect_conversations(primary, modify):
    for group in tuple(modify._conversations.values()):
        for conv in tuple(group):
            if (
                isinstance(conv, Conversation)
                and conv._custom
                and "_check_custom" not in vars(conv)
            ):
                conv._check_custom = partial(_custom_waits, primary, conv)


def _matches_before(event):
    return (
        getattr(event, "command", None),
        getattr(event, "matches", None),
        getattr(event, "pattern_match", None),
    )


def _requested(event, handler, callback, before):
    # Grant the longer budget only after the native filter accepts the update.
    # A generic observer seeing a command or forwarded media stays passive.
    message = getattr(event, "message", None)
    native = message if message is not None and not isinstance(message, str) else event
    outgoing = getattr(native, "outgoing", False) or getattr(native, "out", False)
    if not outgoing and not getattr(
        getattr(native, "from_user", None), "is_self", False
    ):
        return False
    if getattr(event, "_pyromod_claim", None) is not None:
        return False
    if getattr(callback, "__dict__", {}).get("_pagermaid_long_running") is True:
        return True
    text = (
        getattr(native, "raw_text", None)
        or getattr(native, "text", None)
        or getattr(native, "caption", None)
        or getattr(native, "message", None)
    )
    if not isinstance(text, str) or not text:
        return False
    text = routing_text(text)
    if not text:
        return False
    command, prefixes = _hint(handler, callback)
    if command and text[0] in prefixes:
        body = text[1:].casefold()
        if text[0] == "/":
            body = body.removeprefix("modify:").removeprefix("pyro:")
        name = command.casefold()
        if body == name or body == name + "\n" or body.startswith(name + " "):
            return True
    # SDK event objects are shared within the packet. Only this registration's
    # own match can promote a job, never stale captures from an earlier handler.
    commands, matches, pattern = _matches_before(event)
    if commands and commands is not before[0]:
        return True
    match = pattern if pattern is not before[2] else None
    if match is None and matches and matches is not before[1]:
        match = matches[0]
    return bool(
        text[0] in ",，-/"
        and hasattr(match, "start")
        and match.start() == 0
        and match.end() > 1
    )


async def _handle_error(primary, error, failed, views):
    # Native error groups have their own Continue/Stop scope. A timed-out error
    # callback belongs to that error handler, not to the original command.
    handled = False
    for group in primary.dispatcher.groups.values():
        for handler in group:
            if not isinstance(handler, ErrorHandler) or not isinstance(
                error, handler.exceptions
            ):
                continue
            args = (error, failed, views.update, views.users, views.chats)
            try:
                value = await plugin_health.guarded_call(
                    primary,
                    handler.callback,
                    partial(_pyro_callback, primary, handler.callback, args),
                )
            except _STOP:
                return
            except pyrogram.ContinuePropagation:
                handled = True
                continue
            except Exception:
                log.exception("Pyrogram error handler failed")
            else:
                if value is plugin_health.SKIPPED:
                    continue
                handled = True
            break
    if not handled:
        log.error(
            "Unhandled Pyrogram callback exception",
            exc_info=(type(error), error, error.__traceback__),
        )


async def _dispatch_pyro(primary, views, handler):
    if type(handler) is RawUpdateHandler:
        args = (views.update, views.users, views.chats)
    else:
        parsed, handler_type = await views.pyrogram()
        if isinstance(handler, handler_type):
            args = (parsed,)
        elif isinstance(handler, RawUpdateHandler):
            args = (views.update, views.users, views.chats)
        else:
            return False

    event = args[0]
    callback = getattr(handler, "user_callback", handler.callback)
    owner = plugin_health.owner_of(callback, handler)
    listener = _protect_listener(primary, event)
    condition_owner = _filter_owner(getattr(handler, "filters", None), owner)
    if listener and getattr(handler.check, "__module__", "") == "pyromod.listen.listen":
        health = plugin_health.for_client(primary)
        if health.suppressed(owner) or health.suppressed(condition_owner):
            # pyromod can claim an unrelated user's pending conversation on any
            # MessageHandler. Keep its native claim/resolve checks while disabling
            # the quarantined handler's ordinary filter and stale-claim fallback.
            handler = copy(handler)
            handler.filters = _reject_message
            handler.callback = handler.resolve_listener
            owner = condition_owner = plugin_health.owner_of(listener["future"])
    with _delivering(event):
        before = _matches_before(event)
        try:
            check = handler.check
            if not callable(handler.filters) and (
                getattr(check, "__func__", None) is Handler.check
                or (
                    getattr(check, "__module__", "") == "pyromod.listen.listen"
                    and not getattr(primary, "listening", None)
                )
            ):
                accepted = await check(primary, event)
            else:
                accepted = await plugin_health.guarded_call(
                    primary, condition_owner, partial(check, primary, event)
                )
        except Exception:
            log.exception("Pyrogram handler filter failed")
            return False
        if accepted is plugin_health.SKIPPED or not accepted:
            return False
        try:
            result = await plugin_health.guarded_call(
                primary,
                owner,
                lambda: _pyro_callback(primary, handler.callback, args),
                command=_requested(event, handler, callback, before),
            )
            if result is plugin_health.SKIPPED:
                _release_claim(event, handler, listener)
                return False
        except _STOP:
            raise
        except pyrogram.ContinuePropagation:
            return False
        except Exception as error:  # noqa: BLE001 - SDK error handlers accept plugin exceptions.
            await _handle_error(primary, error, handler, views)
        return True


async def _dispatch_modify(event, subscriptions, builder, callback):
    primary = subscriptions.dispatcher.client
    owner = plugin_health.owner_of(callback, builder)

    async def check():
        if not builder.resolved:
            await builder.resolve(subscriptions.modify)
        accepted = builder.filter(event)
        return await accepted if inspect.isawaitable(accepted) else accepted

    with _delivering(event):
        before = _matches_before(event)
        condition_owner = _filter_owner(getattr(builder, "func", None), owner)
        if (
            type(builder) in _BUILDER_KINDS
            and builder.resolved
            and builder._no_check
            and getattr(builder.filter, "__func__", None) is events.NewMessage.filter
        ):
            accepted = await check()
        else:
            accepted = await plugin_health.guarded_call(primary, condition_owner, check)
        if accepted is not plugin_health.SKIPPED and accepted:
            try:
                await plugin_health.guarded_call(
                    primary,
                    owner,
                    lambda: callback(event),
                    command=_requested(event, builder, callback, before),
                )
            except _STOP:
                raise
            except errors.AlreadyInConversationError:
                log.debug("Telethon handler already has an open conversation")
            except Exception:
                log.exception("Telethon event callback failed")


async def _deliver(
    subscriptions, slots, candidates, *, views=None, built=None, event=None
):
    closed_group = None
    try:
        for slot in candidates:
            sdk, group, handler, callback = slots[slot]
            if sdk == "pyro":
                if (
                    views is not None
                    and group != closed_group
                    and await _dispatch_pyro(views.primary, views, handler)
                ):
                    closed_group = group
                continue

            if event is not None:
                if isinstance(handler, events.Raw) or not isinstance(
                    event, getattr(handler, "Event", ())
                ):
                    continue
                selected = event
            else:
                selected = _built_event(built, handler) if built is not None else None
            if selected:
                await _dispatch_modify(selected, subscriptions, handler, callback)
    except _STOP:
        pass


async def dispatch_packet(primary, update, users, chats):
    """Deliver one raw packet using the registrations present at its arrival."""
    subscriptions = getattr(primary.dispatcher, "_pagermaid_subscriptions", None)
    if subscriptions is None:
        subscriptions = install(primary)
    router, slots, typed_handlers = subscriptions.snapshot()
    with (
        subscriptions.health.packet_generation(),
        packet_scope(),
        EventViews(primary, update, users, chats) as views,
    ):
        kind, text = await _packet_key(views, typed_handlers)
        candidates = router.match(kind, routing_text(text))
        built = None
        if subscriptions.modify._conversations or any(
            slots[i][0] == "modify" for i in candidates
        ):
            # A preceding Pyrogram callback can itself open a new conversation.
            # Only conversations already open for this packet may consume it.
            if subscriptions.modify._conversations:
                _protect_conversations(primary, subscriptions.modify)
            built = await views.telethon()
        await _deliver(subscriptions, slots, candidates, views=views, built=built)


class _Inbox:
    """FIFO backing store for the SDK's asyncio.Queue, with two readiness indexes.

    Selective reads go through Queue.get_nowait too, preserving queue size and
    bounded queue wakeups. Each raw packet has a single entry and sequence key.
    """

    def __init__(self, dispatcher):
        self.queue = dispatcher.updates_queue
        self.primary = dispatcher.client
        self.modify = dispatcher._pagermaid_subscriptions.modify
        self.health = dispatcher._pagermaid_subscriptions.health
        self.serial = count()
        self.entries = OrderedDict()
        self.owner_updates = OrderedDict()
        self.chat_updates = {}
        self.selected = None
        self.sentinels = deque()
        for packet in self.queue._queue:
            self.append(packet)
        self.queue._queue = self

    def __len__(self):
        return len(self.entries)

    def __iter__(self):
        return (packet for packet, _ in self.entries.values())

    def __getitem__(self, index):
        # The connection monitor peeks at the oldest original packet.
        if index == 0 and self.entries:
            return next(iter(self.entries.values()))[0]
        return tuple(self)[index]

    def _address(self, update):
        if isinstance(update, raw.types.UpdateShort):
            update = update.update
        if isinstance(update, _SHORT_MESSAGES):
            chat = (
                update.user_id
                if isinstance(update, raw.types.UpdateShortMessage)
                else -update.chat_id
            )
            return bool(update.out), chat
        message = getattr(update, "message", None)
        peer = getattr(message, "peer_id", None) or getattr(update, "peer", None)
        if isinstance(
            peer, (raw.types.PeerUser, raw.types.PeerChat, raw.types.PeerChannel)
        ):
            chat = utils.get_peer_id(peer)
        else:
            channel = getattr(update, "channel_id", None)
            chat = utils.get_channel_id(channel) if isinstance(channel, int) else None
        sender = getattr(getattr(message, "from_id", None), "user_id", None)
        owner = getattr(getattr(self.primary, "me", None), "id", None)
        outgoing = bool(getattr(message, "out", False)) or (
            owner is not None and owner == sender
        )
        return outgoing, chat

    def append(self, packet):
        key = next(self.serial)
        if packet is None:
            owner, chat = False, None
            self.sentinels.append(key)
        else:
            owner, chat = self._address(packet[0])
        self.entries[key] = packet, chat
        if owner:
            self.owner_updates[key] = None
        if chat is not None:
            self.chat_updates.setdefault(chat, OrderedDict())[key] = None
        self.health.wake_reader()

    def popleft(self):
        key = self.selected if self.selected is not None else next(iter(self.entries))
        self.selected = None
        packet, chat = self.entries.pop(key)
        self.owner_updates.pop(key, None)
        if chat is not None:
            members = self.chat_updates[chat]
            del members[key]
            if not members:
                del self.chat_updates[chat]
        if packet is None:
            self.sentinels.popleft()
        return packet

    def _priority(self):
        # This is an intake hint, not command recognition or authorization.
        # Owner updates cover custom prefixes and captionless media. Only the
        # native router, filters and propagation decide what is delivered.
        stop = self.sentinels[0] if self.sentinels else None
        owner = next(iter(self.owner_updates), None)
        if owner is not None and (stop is None or owner < stop):
            return owner
        first = None
        listening = getattr(self.primary, "listening", None) or ()
        conversations = (
            chat for chat, active in self.modify._conversations.items() if active
        )
        for peers in (listening, conversations):
            for peer in peers:
                members = self.chat_updates.get(peer)
                if members:
                    key = next(iter(members))
                    if (stop is None or key < stop) and (first is None or key < first):
                        first = key
        return first

    async def read(self, reader):
        while self.health.reserve_reader is reader:
            # A shutdown sentinel terminates the stream at its original position.
            # It must not hide an owner command already queued in front of it.
            if self.sentinels and next(iter(self.entries)) == self.sentinels[0]:
                break
            key = self._priority()
            if key is not None:
                self.selected = key
                return self.queue.get_nowait(), False
            if self.entries and self.health.probe_packet is None:
                return self.queue.get_nowait(), True
            if self.sentinels:
                break
            # Queue arrival, completion of the probe or release of the passive
            # lease wakes this reader. A retained ordinary backlog never spins.
            await self.health.wait_for_input()
        return await self.queue.get(), False


async def _handler_worker(dispatcher):
    health = dispatcher._pagermaid_subscriptions.health
    reader = object()
    health.worker_started(dispatcher.client.workers, reader)
    inbox = dispatcher.updates_queue._queue
    if not isinstance(inbox, _Inbox):
        inbox = _Inbox(dispatcher)
    pending = set()

    def completed(task):
        pending.discard(task)
        if not task.cancelled():
            error = task.exception()
            if error is not None:
                log.error(
                    "Could not dispatch Telegram update",
                    exc_info=(type(error), error, error.__traceback__),
                )

    try:
        while True:
            packet, probe = await inbox.read(reader)
            if packet is None:
                # Give admitted packets a bounded opportunity to drain on stop.
                if pending:
                    await asyncio.wait(
                        tuple(pending), timeout=min(1.0, health.callback_timeout or 1.0)
                    )
                return
            ticket = plugin_health.Packet(health, reader)
            task = asyncio.create_task(
                ticket.dispatch(dispatch_packet, dispatcher.client, *packet)
            )
            pending.add(task)
            task.add_done_callback(completed)
            if probe and not task.done():
                health.probe_packet = ticket
                ticket.handoff()
            # A plugin's CancelledError cancels this packet, never the queue reader.
            await asyncio.wait(
                (task, ticket.released), return_when=asyncio.FIRST_COMPLETED
            )
    finally:
        health.worker_stopped(reader)
        for task in tuple(pending):
            task.cancel()
        if pending:
            await asyncio.wait(
                tuple(pending), timeout=min(1.0, health.callback_timeout or 1.0)
            )


def install(primary):
    """Bind the unified worker before the primary dispatcher starts its workers."""
    dispatcher = primary.dispatcher
    if not hasattr(dispatcher, "_pagermaid_subscriptions"):
        subscriptions = _Subscriptions(primary)
        _share_executor_context(primary)
        dispatcher.handler_worker = MethodType(_handler_worker, dispatcher)
        dispatcher._pagermaid_subscriptions = subscriptions
    return dispatcher._pagermaid_subscriptions
