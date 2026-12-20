"""Native callback conventions used by the Telethon listener."""

from typing import TYPE_CHECKING

from telethon.events import StopPropagation

__all__ = ["MESSAGE_PARAMETER_NAMES", "NativeCommandHandler", "StopPropagation"]

if TYPE_CHECKING:
    from .enums import Message


MESSAGE_PARAMETER_NAMES = ("message", "context")


class NativeCommandHandler:
    ignore_sub_commands_key = "_ignore_sub_commands"

    async def handler(self, context: "Message"):
        await self._invoke(context)
