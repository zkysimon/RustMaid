"""Telethon event builders, callbacks and propagation for PagerMaid listeners."""
# ruff: noqa: PLC0414 -- Explicit re-exports preserve the plugin namespace.

import asyncio as asyncio
import contextlib
import re
import sys as sys
from asyncio import CancelledError
from time import gmtime as gmtime
from time import strftime as strftime
from time import time
from traceback import format_exc

from pagermaid._dispatch import Registration, active_message, format_report
from pagermaid._dispatch import _lock as _lock
from pagermaid.common.ignore import ignore_groups_manager
from pagermaid.config import Config
from .enums import Message
from .enums.command import CommandHandler, CommandHandlerDecorator
from pagermaid.group_manager import Permission as Permission
from pagermaid.hook import HookRunner
from .services import bot
from pagermaid.static import all_permissions as all_permissions
from pagermaid.static import help_messages as help_messages
from pagermaid.static import read_context as read_context
from pagermaid.utils import alias_command as alias_command
from pagermaid.utils import lang, logs
from .utils.bot_utils import attach_report
from .utils.listener import (
    format_exc as format_exc_text,
)
from .utils.listener import (
    get_permission_name as get_permission_name,
)
from .utils.listener import (
    sudo_filter,
)
from pagermaid.web import web
from ..modify_pyromod.utils.handler_priority import HandlerList
from telethon import events
from telethon.errors import (
    ForbiddenError,
    MessageEmptyError,
    MessageIdInvalidError,
    MessageNotModifiedError,
    MessageTooLongError,
    PeerIdInvalidError,
    UserNotParticipantError,
)
from telethon.events import StopPropagation

# Every other keyword belongs to the native event builder (e.g. chats and func).
_LISTENER_OPTIONS = {
    "__parent_command",
    "command",
    "allow_parent",
    "disallow_alias",
    "need_admin",
    "description",
    "parameters",
    "diagnostics",
    "ignore_edited",
    "ignore_reacted",
    "ignore_forwarded",
    "is_plugin",
    "groups_only",
    "privates_only",
    "support_inline",
    "priority",
    "block_process",
}


def __getattr__(name):
    if name == "config":
        # Plugins are re-imported after pagermaid.config loads the new YAML.
        from pagermaid.config import config

        return config
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def listener(**args) -> CommandHandlerDecorator:
    """Register an event listener."""
    registration = Registration.from_options(args, "modify")
    native = {key: value for key, value in args.items() if key not in _LISTENER_OPTIONS}
    native.setdefault("incoming", False)
    native.setdefault("outgoing", True)
    native["pattern"] = (
        registration.pattern.match
        if registration.command is not None
        else registration.pattern
    )
    groups_only = args.get("groups_only", False)
    privates_only = args.get("privates_only", False)
    support_inline = args.get("support_inline", False)
    ignore_forwarded = args.get("ignore_forwarded", bool(native["outgoing"]))
    ignore_edited = args.get("ignore_edited", False)

    def add_events(callback, options, priority):
        setattr(callback, HandlerList.PRIORITY_KEY, priority)
        bot.add_event_handler(callback, events.NewMessage(**options))
        if not ignore_edited:
            bot.add_event_handler(callback, events.MessageEdited(**options))

    def decorator(function) -> CommandHandler:
        name = (
            registration.route_name
            if registration.command and not registration.parent
            else None
        )
        func = CommandHandler(function, name)

        async def handler(context: "Message"):
            if registration.command and not registration.accepts_sudo(
                "modify", context.raw_text or ""
            ):
                return
            if groups_only and not context.is_group:
                return
            if privates_only and not context.is_private:
                return
            if not support_inline and context.via_bot_id:
                return
            if ignore_forwarded and context.forward is not None:
                return
            with contextlib.suppress(BaseException):
                if ignore_groups_manager.check_id(context.chat_id):
                    return

            async with active_message((context.chat_id, context.id)) as acquired:
                if not acquired:
                    return
                try:
                    skip_parent = getattr(
                        handler, CommandHandler.ignore_sub_commands_key, False
                    )
                    if not registration.set_arguments(
                        context, lambda: context.pattern_match, skip_parent
                    ):
                        return
                    await registration.invoke(func.handler, context)
                except (StopPropagation, KeyboardInterrupt, CancelledError):
                    raise
                except MessageTooLongError:
                    await context.edit(lang("too_long"))
                except (
                    UserNotParticipantError,
                    MessageNotModifiedError,
                    MessageEmptyError,
                    ForbiddenError,
                    PeerIdInvalidError,
                ):
                    logs.warning(
                        "An unknown chat error occurred while processing a command."
                    )
                except MessageIdInvalidError:
                    logs.warning("Please Don't Delete Commands While it's Processing..")
                except SystemExit:
                    await HookRunner.shutdown(context)
                    web.stop()
                except BaseException as exc:  # noqa: BLE001 - plugin error boundary
                    trace = format_exc()
                    with contextlib.suppress(BaseException):
                        await context.edit(
                            f"{lang('run_error')}\n\n{format_exc_text(exc)}",
                            no_reply=True,
                        )
                    if not registration.diagnostics:
                        return
                    report = format_report(
                        context.chat_id, context.sender_id, context.text, exc, trace
                    )
                    logs.error(report)
                    if Config.ERROR_REPORT:
                        await attach_report(
                            report,
                            f"exception.{time()}.pgm.txt",
                            None,
                            "PGM Error report generated.",
                        )
                    await HookRunner.process_error_exec(
                        context, registration.command, exc, trace
                    )

            if registration.stops_after:
                raise StopPropagation

        handler._pagermaid_owner = function
        # A command may itself contain regex syntax. Only index literal routes.
        literal = re.fullmatch(r"[\w-]+(?: [\w-]+)*", registration.route_name, re.ASCII)
        if literal:
            handler._pagermaid_route = (registration.route_name, ",，-")
        add_events(handler, native, registration.priority)
        if registration.command and registration.sudo_pattern:
            sudo_options = dict(
                native, pattern=registration.sudo_pattern, incoming=True, outgoing=False
            )
            # Authorization precedes arbitration in the shared native callback.
            sudo = sudo_filter(registration.permission, handler)
            sudo._pagermaid_owner = function
            # The compiled router indexes both /name and /modify:name.
            if literal:
                sudo._pagermaid_route = (registration.route_name, "/")
            add_events(sudo, sudo_options, 50 + registration.priority)
        func.set_handler(handler)
        return func

    registration.publish_help(args, "modify")
    return decorator
