"""Telethon calling conventions for the shared command-handler protocol."""

from pagermaid.enums.command import CommandHandler as _CoreHandler
from pagermaid.enums.command import CommandHandlerDecorator, CommandHandlerFunc

from .._dispatch_backend import NativeCommandHandler
from ..inject import inject

__all__ = ["CommandHandler", "CommandHandlerDecorator", "CommandHandlerFunc"]


class CommandHandler(NativeCommandHandler, _CoreHandler):
    async def _invoke(self, message):
        function = self.func()
        values = inject(message, function)
        if values:
            return await function(**values)

        count = function.__code__.co_argcount
        if count == 0:
            await function()
        elif count == 1:
            await function(message)
        elif count == 2:
            await function(message.client, message)

    def sub_command(self, **kwargs) -> CommandHandlerDecorator:
        if self._pgp_command__ is None:
            raise ValueError("Cannot add subcommand to a handler without a command")
        if self.get_handler() is None:
            raise ValueError("Cannot add subcommand to a handler without init")
        setattr(self.get_handler(), self.ignore_sub_commands_key, True)
        from ..listener import listener

        def decorator(func: CommandHandlerFunc) -> CommandHandlerFunc:
            return listener(__parent_command=self._pgp_command__, **kwargs)(func)

        return decorator
