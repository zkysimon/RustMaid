from typing import TYPE_CHECKING

from pagermaid.dependence import get_sudo_list, status_sudo
from pagermaid.group_manager import enforce_permission
from pagermaid.utils._listener_permissions import (
    get_permission_name as get_permission_name,  # noqa: PLC0414 - plugin re-export
)
from pagermaid.utils._listener_permissions import sudo_principal
from pyrogram import filters
from pyrogram.errors import RPCError

if TYPE_CHECKING:
    from pagermaid.enums import Message


def sudo_filter(permission: str):
    async def if_sudo(flt, _, message: "Message"):
        if not status_sudo():
            return False
        try:
            from_id = (
                message.from_user.id if message.from_user else message.sender_chat.id
            )
            principal = sudo_principal(
                from_id, get_sudo_list(), lambda: message.chat.id
            )
            return principal is not None and enforce_permission(
                principal, flt.permission
            )
        except Exception:  # noqa
            return False

    return filters.create(if_sudo, permission=permission)


def from_self(message: "Message") -> bool:
    if message.outgoing:
        return True
    return message.from_user.is_self if message.from_user else False


def from_msg_get_sudo_uid(message: "Message") -> int:
    """Get the sudo uid from the message."""
    from_id = message.from_user.id if message.from_user else message.sender_chat.id
    return from_id if from_id in get_sudo_list() else message.chat.id


def check_manage_subs(message: "Message") -> bool:
    return from_self(message) or enforce_permission(
        from_msg_get_sudo_uid(message), "modules.manage_subs"
    )


def format_exc(e: BaseException) -> str:
    if isinstance(e, RPCError):
        return f"<code>API [{e.CODE} {e.ID or e.NAME}] — {e.MESSAGE.format(value=e.value)}</code>"
    return f"<code>{e.__class__.__name__}: {e}</code>"
