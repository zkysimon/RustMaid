from typing import TYPE_CHECKING

from pagermaid.dependence import get_sudo_list, status_sudo
from pagermaid.group_manager import enforce_permission
from pagermaid.utils._listener_permissions import (
    get_permission_name as get_permission_name,  # noqa: PLC0414 - plugin re-export
)
from pagermaid.utils._listener_permissions import sudo_principal
from telethon.errors import RPCError

if TYPE_CHECKING:
    from ..enums import Message


def sudo_filter(permission: str, handler):
    async def if_sudo(message: "Message"):
        if not status_sudo():
            return False
        try:
            from_id = message.sender_id
            principal = sudo_principal(
                from_id, get_sudo_list(), lambda: message.chat_id
            )
            return principal is not None and enforce_permission(principal, permission)
        except Exception:  # noqa
            return False

    async def handler2(context: "Message"):
        if context.via_bot_id or context.out:
            return
        if not await if_sudo(context):
            return
        return await handler(context)

    return handler2


def from_self(message: "Message") -> bool:
    if message.out:
        return True
    return message.sender and message.sender.is_self


def from_msg_get_sudo_uid(message: "Message") -> int:
    """Get the sudo uid from the message."""
    from_id = message.sender_id
    return from_id if from_id in get_sudo_list() else message.chat_id


def check_manage_subs(message: "Message") -> bool:
    return from_self(message) or enforce_permission(
        from_msg_get_sudo_uid(message), "modules.manage_subs"
    )


def format_exc(e: BaseException) -> str:
    if isinstance(e, RPCError):
        return f"<code>API {e!s}</code>"
    return f"<code>{e.__class__.__name__}: {e}</code>"
