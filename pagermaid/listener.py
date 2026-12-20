"""Pyrogram filters, handlers and propagation for PagerMaid listeners."""
# ruff: noqa: PLC0414 -- Explicit re-exports preserve the plugin namespace.

import asyncio as asyncio
import contextlib
import sys
from time import gmtime as gmtime
from time import strftime as strftime
from time import time
from traceback import format_exc

from pagermaid._dispatch import Registration, active_message, format_report
from pagermaid._dispatch import _lock as _lock
from pagermaid.common.ignore import ignore_groups_manager
from pagermaid.config import Config
from pagermaid.enums import Message
from pagermaid.enums.command import CommandHandler, CommandHandlerDecorator
from pagermaid.group_manager import Permission as Permission
from pagermaid.hook import HookRunner
from pagermaid.services import bot
from pagermaid.static import all_permissions as all_permissions
from pagermaid.static import help_messages as help_messages
from pagermaid.static import read_context as read_context
from pagermaid.utils import alias_command as alias_command
from pagermaid.utils import lang, logs
from pagermaid.utils.bot_utils import attach_report
from pagermaid.utils.listener import (
    format_exc as format_exc_text,
)
from pagermaid.utils.listener import (
    get_permission_name as get_permission_name,
)
from pagermaid.utils.listener import (
    sudo_filter,
)
from pagermaid.web import web
from pyrogram import Client, ContinuePropagation, StopPropagation, filters
from pyrogram.errors import Flood, Forbidden
from pyrogram.errors.exceptions.bad_request_400 import (
    MessageEmpty,
    MessageIdInvalid,
    MessageNotModified,
    PeerIdInvalid,
    UserNotParticipant,
)
from pyrogram.handlers import EditedMessageHandler, MessageHandler
from pyromod.utils import mod_filters
from pyromod.utils.errors import (
    AlreadyInConversationError,
    ListenerCanceled,
    TimeoutConversationError,
)


def _owner_regex(pattern):
    # The pinned SDK passes inputs other than re.Pattern to re.compile.
    # Keep its native Message.text/caption and matches handling for every revision.
    selected = pattern.compiled()
    last = (selected, filters.regex(selected))

    async def check(_, client, update):
        nonlocal last
        selected = pattern.compiled()
        cached = last
        if cached[0] is not selected:
            cached = last = (selected, filters.regex(selected))
        return await cached[1](client, update)

    return filters.create(check)


def _filters(registration, options):
    incoming = options.get("incoming", False)
    outgoing = options.get("outgoing", True)
    if outgoing and not incoming:
        base = filters.me & ~filters.via_bot
    elif incoming and not outgoing:
        base = filters.incoming & ~filters.me
    else:
        base = filters.all

    sudo = sudo_filter(registration.permission) & ~filters.via_bot & ~filters.me
    if options.get("ignore_forwarded", True):
        base &= ~filters.forwarded
        sudo &= ~filters.forwarded
    if options.get("ignore_reacted", True):
        base &= ~mod_filters.reacted
        sudo &= ~mod_filters.reacted
    if registration.pattern:
        if registration.command is None:
            base &= filters.regex(registration.pattern)
        else:
            base &= _owner_regex(registration.pattern)
        sudo &= filters.regex(registration.sudo_pattern)
    if options.get("groups_only", False):
        base &= filters.group
        sudo &= filters.group
    if options.get("privates_only", False):
        base &= filters.private
        sudo &= filters.private
    return base, sudo


def _ignored(message):
    try:
        return ignore_groups_manager.check_id(message.chat.id)
    except ContinuePropagation:
        return True
    except BaseException:  # noqa: BLE001 - ignore lookup is best effort
        return False


def _skip(block_process):
    if block_process:
        raise StopPropagation
    raise ContinuePropagation


def _report(message, exc, trace):
    sender = message.from_user if message.from_user else message.sender_chat
    return format_report(message.chat.id, sender.id, message.content, exc, trace)


async def _conversation_error(message, exc):
    if isinstance(exc, AlreadyInConversationError):
        warning, key = (
            "Please Don't Send Commands In The Same Conversation..",
            "conversation_already_in_error",
        )
    elif isinstance(exc, TimeoutConversationError):
        warning, key = (
            "Conversation Timed out while processing commands..",
            "conversation_timed_out_error",
        )
    else:
        warning, key = "Listener Canceled While Processing Commands..", "reload_des"
    logs.warning(warning)
    with contextlib.suppress(BaseException):
        await message.edit(lang(key))


def listener(**args) -> CommandHandlerDecorator:
    """Register an event listener."""
    registration = Registration.from_options(args, "pyro")
    base_filters, sudo_filters = _filters(registration, args)
    ignore_edited = args.get("ignore_edited", False)
    registration.publish_help(args, "pyro")

    def decorator(function) -> CommandHandler:
        func = registration.wrap(function)

        async def handler(client: Client, message: Message):
            text = (
                getattr(message, "text", None)
                or getattr(message, "caption", None)
                or ""
            )
            if not registration.accepts_sudo("pyro", text):
                raise ContinuePropagation
            if _ignored(message):
                _skip(registration.block_process)
            async with active_message((message.chat.id, message.id)) as acquired:
                if not acquired:
                    _skip(registration.block_process)
                try:
                    registration.set_arguments(message, lambda: message.matches[0])
                    await registration.invoke(func.handler, message, client)
                except (StopPropagation, KeyboardInterrupt, asyncio.CancelledError):
                    raise
                except ContinuePropagation as exc:
                    if registration.block_process:
                        raise StopPropagation from exc
                    raise
                except (
                    UserNotParticipant,
                    MessageNotModified,
                    MessageEmpty,
                    Flood,
                    Forbidden,
                    PeerIdInvalid,
                ):
                    logs.warning(
                        "An unknown chat error occurred while processing a command."
                    )
                except MessageIdInvalid:
                    logs.warning("Please Don't Delete Commands While it's Processing..")
                except (
                    AlreadyInConversationError,
                    TimeoutConversationError,
                    ListenerCanceled,
                ) as exc:
                    await _conversation_error(message, exc)
                except SystemExit:
                    await HookRunner.shutdown(message)
                    web.stop()
                except BaseException as exc:  # noqa: BLE001 - plugin error boundary
                    trace = format_exc()
                    with contextlib.suppress(BaseException):
                        await message.edit(
                            f"{lang('run_error')}\n\n{format_exc_text(exc)}",
                            no_reply=True,
                        )
                    if not registration.diagnostics:
                        return
                    report = _report(message, exc, trace)
                    logs.error(report)
                    if Config.ERROR_REPORT:
                        await attach_report(
                            report,
                            f"exception.{time()}.pgp.txt",
                            None,
                            "PGP Error report generated.",
                        )
                    await HookRunner.process_error_exec(
                        message, registration.command, exc, trace
                    )
            if registration.stops_after:
                message.stop_propagation()
            message.continue_propagation()

        handler._pagermaid_owner = function
        first = registration.parent and not registration.allow_parent
        kinds = [(MessageHandler, registration.priority)]
        if not ignore_edited:
            kinds.append((EditedMessageHandler, registration.priority + 1))
        for kind, group in kinds:
            native = kind(handler, filters=base_filters)
            native._pagermaid_owner = function
            native._pagermaid_route = (registration.route_name, ",，-")
            bot.dispatcher.add_handler(native, group=group, first=first)
            if registration.command:
                sudo = kind(handler, filters=sudo_filters)
                # Qualified /modify:name and /pyro:name also reach the SDK filters.
                sudo._pagermaid_owner = function
                sudo._pagermaid_route = (registration.route_name, "/")
                bot.dispatcher.add_handler(sudo, group=50 + group, first=first)
        func.set_handler(handler)
        return func

    return decorator


def raw_listener(filter_s):
    """Register a native Pyrogram filter with a one- or two-argument callback."""

    def decorator(function):
        async def handler(client, message):
            if _ignored(message):
                raise ContinuePropagation
            async with active_message((message.chat.id, message.id)) as acquired:
                if not acquired:
                    raise ContinuePropagation
                try:
                    count = function.__code__.co_argcount
                    if count == 1:
                        await function(message)
                    elif count == 2:
                        await function(client, message)
                except (StopPropagation, ContinuePropagation, asyncio.CancelledError):
                    raise
                except MessageIdInvalid:
                    logs.warning("Please Don't Delete Commands While it's Processing..")
                except (
                    AlreadyInConversationError,
                    TimeoutConversationError,
                    ListenerCanceled,
                ) as exc:
                    await _conversation_error(message, exc)
                except SystemExit:
                    await HookRunner.shutdown(message)
                    sys.exit(0)
                except (
                    UserNotParticipant,
                    MessageNotModified,
                    MessageEmpty,
                    Flood,
                    Forbidden,
                ):
                    pass
                except BaseException as exc:  # noqa: BLE001 - plugin error boundary
                    trace = format_exc()
                    with contextlib.suppress(BaseException):
                        await message.edit(lang("run_error"), no_reply=True)
                    if Config.ERROR_REPORT:
                        await attach_report(
                            _report(message, exc, trace),
                            f"exception.{time()}.pagermaid",
                            None,
                            "Error report generated.",
                        )
            message.continue_propagation()

        handler._pagermaid_owner = function
        native = MessageHandler(handler, filters=filter_s)
        native._pagermaid_owner = function
        bot.add_handler(native, group=2)
        return handler

    return decorator
