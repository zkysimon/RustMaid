"""Native callback conventions used by the Pyrogram listener."""

from typing import TYPE_CHECKING

from pyrogram import StopPropagation

__all__ = ["MESSAGE_PARAMETER_NAMES", "NativeCommandHandler", "StopPropagation"]

if TYPE_CHECKING:
    from pagermaid.enums import Client, Message


MESSAGE_PARAMETER_NAMES = ("message",)


class NativeCommandHandler:
    async def handler(self, client: "Client", message: "Message"):
        await self._invoke(message, client)
