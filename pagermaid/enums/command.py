from typing import TYPE_CHECKING, Any, Awaitable, Callable, NewType, Optional, Union  # noqa: UP035

from .._dispatch_backend import NativeCommandHandler
from ..inject import inject

if TYPE_CHECKING:
    from . import Message

CommandHandlerFunc = NewType("CommandHandlerFunc", Callable[[Any, Any], Awaitable[Any]])
CommandHandlerDecorator = NewType(
    "CommandHandlerDecorator",
    Callable[[Union["CommandHandler", CommandHandlerFunc]], "CommandHandler"],
)

_EVENT_CLIENT = object()


class CommandHandler(NativeCommandHandler):
    def __init__(self, func: CommandHandlerFunc, command: Optional[str]) -> None:  # noqa: UP045 - public signature
        self._pgp_func__ = func
        self._pgp_command__ = command
        self._pgp_raw_handler = None

    def func(self) -> CommandHandlerFunc:
        return self._pgp_func__

    def __call__(self, *args, **kwargs):
        return self.func()(*args, **kwargs)

    def set_handler(self, handler):
        self._pgp_raw_handler = handler

    def get_handler(self):
        return self._pgp_raw_handler

    async def _invoke(self, message: "Message", client=_EVENT_CLIENT):
        function = self.func()
        values = inject(message, function)
        if values:
            await function(**values)
            return

        count = function.__code__.co_argcount
        if count == 0:
            await function()
        elif count == 1:
            await function(message)
        elif count == 2:
            if client is _EVENT_CLIENT:
                client = message.client
            await function(client, message)

    def sub_command(self, **kwargs) -> CommandHandlerDecorator:
        if self._pgp_command__ is None:
            raise ValueError("Cannot add subcommand to a handler without a command")
        if self._pgp_raw_handler is None:
            raise ValueError("Cannot add subcommand to a handler without init")

        # Telethon marks the parent callback; Pyrogram orders the child first.
        marker = getattr(self, "ignore_sub_commands_key", None)
        if marker is not None:
            setattr(self._pgp_raw_handler, marker, True)

        from pagermaid.listener import listener

        def decorator(func: CommandHandlerFunc) -> CommandHandlerFunc:
            return listener(__parent_command=self._pgp_command__, **kwargs)(func)

        return decorator
