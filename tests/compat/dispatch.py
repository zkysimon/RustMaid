"""Observe real registrations and dispatch only the offline example plugin."""

import inspect
import sys
from contextlib import ExitStack
from datetime import datetime
from functools import wraps
from unittest.mock import patch

FIXTURE_DATE = datetime.fromisoformat("2025-01-01T00:00:00+00:00")


class Registrations:
    def __init__(self, backend, bot, registered):
        self.backend = backend
        self.bot = bot
        self.listeners = {}
        self.owners = {}
        self.commands = {}
        self.registered = registered
        self.active = None

    def watch(self, stack: ExitStack):
        import pagermaid.listener as listeners
        from pagermaid.enums.command import CommandHandler

        listener = listeners.listener
        sub_command = CommandHandler.sub_command

        @wraps(listener)
        def register(**options):
            apply = listener(**options)
            return self.observe(apply, options, options.get("__parent_command"))

        @wraps(sub_command)
        def register_sub(parent, **options):
            apply = sub_command(parent, **options)
            return self.observe(apply, options, self.commands[id(parent)])

        stack.enter_context(patch.object(listeners, "listener", register))
        stack.enter_context(patch.object(CommandHandler, "sub_command", register_sub))

        # Associate each native registration with the active public decorator. The
        # real SDK still installs the handler and supplies dispatch order below.
        if self.backend == "pyro":
            receiver, name = self.bot.dispatcher, "add_handler"
        else:
            receiver, name = self.bot, "add_event_handler"
        install = getattr(receiver, name)

        @wraps(install)
        def observe_install(*args, **kwargs):
            result = install(*args, **kwargs)
            owner = self.active
            fixture = sys.modules.get("plugins.compat_example")
            if owner is None and getattr(fixture, "registering_native", False):
                owner = "plugin/native_notice"
            if owner is not None:
                if self.backend == "pyro":
                    item = args[0] if args else kwargs["handler"]
                else:
                    item = args[1] if len(args) > 1 else kwargs["event"]
                self.owners[id(item)] = owner
            return result

        stack.enter_context(patch.object(receiver, name, observe_install))

    def observe(self, apply, options, parent):
        def decorate(function):
            if self.active is not None:  # sub_command may delegate to listener
                return apply(function)
            scope = (
                "plugin"
                if function.__module__ == "plugins.compat_example"
                else "builtin"
            )
            command = options.get("command")
            name = command or function.__name__
            if parent:
                name = f"{parent} {name}"
            key = f"{scope}/{name}"
            if key in self.listeners:
                raise AssertionError(f"Duplicate probe key {key}")
            outgoing = options.get("outgoing", True)
            flags = {
                "incoming": False,
                "outgoing": True,
                "is_plugin": True,
                "priority": 50,
                "need_admin": False,
                "allow_parent": False,
                "disallow_alias": False,
                "diagnostics": True,
                "ignore_edited": False,
                "ignore_forwarded": True if self.backend == "pyro" else outgoing,
                "ignore_reacted": True,
                "groups_only": False,
                "privates_only": False,
                "block_process": False,
                "description": None,
                "parameters": None,
                "pattern": None,
            }
            if self.backend == "modify":
                flags["support_inline"] = False
            flags.update({k: v for k, v in options.items() if k != "__parent_command"})
            self.listeners[key] = flags
            self.active = key
            try:
                result = apply(function)
            finally:
                self.active = None
            self.commands[id(result)] = name
            self.registered[id(result)] = function
            return result

        return decorate

    def native(self):
        if self.backend == "pyro":
            for group, handlers in self.bot.dispatcher.groups.items():
                for handler in handlers:
                    yield group, handler, handler.callback
        else:
            from pyromod.utils.handler_priority import HandlerList

            for callback, builder in self.bot.list_event_handlers():
                priority = getattr(
                    callback, HandlerList.PRIORITY_KEY, HandlerList.DEFAULT_PRIORITY
                )
                yield priority, builder, callback

    async def native_contract(self):
        result = []
        observed = set()
        for priority, native, _ in self.native():
            owner = self.owners.get(id(native))
            observed.add(owner)
            row = [priority, type(native).__name__, owner]
            if self.backend == "modify":
                pattern = getattr(native.pattern, "__self__", None)
                row.extend(
                    [
                        native.incoming,
                        native.outgoing,
                        getattr(pattern, "pattern", None),
                    ]
                )
            if owner and owner.startswith("builtin/"):
                row.append(await filter_matches(self, native, owner))
            result.append(row)
        missing = self.listeners.keys() - observed
        if missing:
            raise AssertionError(
                f"Listeners absent from the SDK registry: {sorted(missing)}"
            )
        return result

    def plugin_handlers(self):
        for group, native, callback in self.native():
            if self.owners.get(id(native), "").startswith("plugin/"):
                yield group, native, callback


def pyro_message(bot, number, text, private, outgoing):
    from pyrogram.enums import ChatType
    from pyrogram.types import Chat, Message, User

    sender = User(
        client=bot, id=101 if outgoing else 102, first_name="Probe", is_self=outgoing
    )
    chat = Chat(
        client=bot,
        id=102 if private else -200,
        type=ChatType.PRIVATE if private else ChatType.GROUP,
    )
    return Message(
        client=bot,
        id=number,
        date=FIXTURE_DATE,
        from_user=sender,
        chat=chat,
        outgoing=outgoing,
        text=text,
    )


async def dispatch_pyro(registry, number, text, private, outgoing, edited):
    from pyrogram import ContinuePropagation, StopPropagation
    from pyrogram.handlers import EditedMessageHandler, MessageHandler

    bot = registry.bot
    message = pyro_message(bot, number, text, private, outgoing)
    kind = EditedMessageHandler if edited else MessageHandler
    finished_group = None
    for group, handler, callback in registry.plugin_handlers():
        if group == finished_group or type(handler) is not kind:
            continue
        if await handler.check(bot, message):
            try:
                await callback(bot, message)
            except ContinuePropagation:
                continue
            except StopPropagation:
                return
            finished_group = group


def modify_update(number, text, private, outgoing, edited):
    from telethon.tl import types
    from telethon.tl.patched import Message

    message = Message(
        id=number,
        peer_id=types.PeerUser(102) if private else types.PeerChat(200),
        from_id=types.PeerUser(101 if outgoing else 102),
        out=outgoing,
        date=FIXTURE_DATE,
        message=text,
    )
    update_type = types.UpdateEditMessage if edited else types.UpdateNewMessage
    return update_type(message=message, pts=1, pts_count=1)


async def modify_event(bot, builder, update):
    event = builder.build(update, self_id=101)
    if event is None:
        return None
    event.original_update = update
    event._set_client(bot)
    await builder.resolve(bot)
    accepted = builder.filter(event)
    if inspect.isawaitable(accepted):
        accepted = await accepted
    return event if accepted else None


async def dispatch_modify(registry, number, text, private, outgoing, edited):
    from telethon import events

    update = modify_update(number, text, private, outgoing, edited)
    for _, builder, callback in registry.plugin_handlers():
        event = await modify_event(registry.bot, builder, update)
        if event is not None:
            try:
                await callback(event)
            except events.StopPropagation:
                return


async def filter_matches(registry, native, owner):
    """Exercise built-in SDK filters without invoking any built-in callbacks."""
    pyro = registry.backend == "pyro"
    prefix = "," if pyro else "-"
    command = (
        owner.split("/", 1)[1] if registry.listeners[owner].get("command") else "probe"
    )
    examples = [
        ("group", prefix + command, False, True),
        ("private", prefix + command, True, True),
        ("case_args", prefix + command.upper() + " sample", False, True),
        ("incoming", prefix + command, False, False),
        ("slash", "/" + command, False, False),
        ("unrelated", "unrelated text", False, True),
    ]
    matches = []
    for number, (name, text, private, outgoing) in enumerate(examples, 1):
        if pyro:
            message = pyro_message(registry.bot, number, text, private, outgoing)
            matched = await native.check(registry.bot, message)
        else:
            from telethon.events import MessageEdited

            update = modify_update(
                number, text, private, outgoing, isinstance(native, MessageEdited)
            )
            matched = await modify_event(registry.bot, native, update)
        if matched:
            matches.append(name)
    return matches


async def dispatch_cases(registry, plugin):
    from pagermaid.group_manager import Permission, add_permission_for_user
    from pagermaid.services import sqlite
    from pagermaid.static import read_context

    pyro = registry.backend == "pyro"
    prefix = "," if pyro else "-"
    dispatch = dispatch_pyro if pyro else dispatch_modify
    # (name, text, private chat, outgoing, edit, expected plugin)
    cases = [
        ("parent", prefix + "compat_alias", False, True, False, "echo"),
        (
            "subcommand",
            prefix + "COMPAT_ALIAS show alpha  beta",
            False,
            True,
            False,
            "show",
        ),
        ("edited_parent", prefix + "compat_alias", False, True, True, "echo"),
        ("original_name", prefix + "compat_echo", False, True, False, None),
        ("wrong_chat", prefix + "compat_alias", True, True, False, None),
        ("sudo_disabled", "/compat_alias", False, False, False, None),
        ("incoming_pattern", "compat notice hello there", True, False, False, "notice"),
        ("outgoing_pattern", "compat notice hello there", True, True, False, None),
        ("group_pattern", "compat notice hello there", False, False, False, None),
        ("edited_pattern", "compat notice hello there", True, False, True, None),
        ("native_registration", "native probe", True, False, False, "native"),
        ("sudo_ungranted", "/compat_alias", False, False, False, None),
        ("sudo_granted", "/compat_alias", False, False, False, "echo"),
    ]
    result = {}
    for number, (name, text, private, outgoing, edited, expected) in enumerate(
        cases, 1
    ):
        if name == "sudo_ungranted":
            sqlite["sudo_list"] = [102]
            sqlite["sudo_enable"] = True
        if name == "sudo_granted":
            add_permission_for_user("102", Permission("plugins.compat_echo"))
        plugin.trace.clear()
        await dispatch(registry, number, text, private, outgoing, edited)
        trace = list(plugin.trace)
        calls = [
            row[0] for row in trace if row[0] in {"echo", "show", "notice", "native"}
        ]
        if calls != ([expected] if expected else []):
            raise AssertionError(f"Unexpected plugin callback for {name}: {trace}")
        if read_context:
            raise AssertionError(f"Dispatch context leaked after {name}")
        result[name] = trace
    return result
