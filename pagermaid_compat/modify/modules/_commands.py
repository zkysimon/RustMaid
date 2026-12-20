"""Direct legacy calls into a built-in use its one registered implementation."""

from functools import wraps
from inspect import Parameter, Signature, signature

from pagermaid import services
from pagermaid.enums.command import CommandHandler as CoreCommand
from pagermaid.inject import inject
from pyrogram.types import Message as PyroMessage
from telethon.events import NewMessage

from ..enums import Client, Message
from ..enums.command import CommandHandler

# The other built-in callables kept the same public parameter names.
_CONTEXT_ONLY = {
    "account.username",
    "account.name",
    "account.profile",
    "account.block_user",
    "account.unblock_user",
    "avoid.set_read_acknowledgement",
    "avoid.message_removal",
    "message.userid",
    "status.connection",
}
_BOT_CONTEXT = {"account.pfp", "account.bio", "account.rmpfp"}


def view(module, name, registered: CoreCommand):
    original = registered.func()
    key = module.removeprefix("pagermaid.modules.") + "." + name
    names = tuple(signature(original).parameters)
    if key in _CONTEXT_ONLY:
        names = ("context",)
    elif key in _BOT_CONTEXT:
        names = ("bot", "context")
    elif key == "status.ping":
        names = ("bot", "message")
    elif names not in {("message",), ("client", "message"), ("bot", "message")}:
        # Custom built-in packages may define their own calling convention.
        return registered
    native_signature = Signature(
        Parameter(
            name,
            Parameter.POSITIONAL_OR_KEYWORD,
            annotation=Client if name in ("client", "bot") else Message,
        )
        for name in names
    )

    @wraps(original)
    async def call(*args, **kwargs):
        from pagermaid_compat.context import hook_arguments
        from pagermaid_compat.dispatcher import current_event
        from pagermaid_compat.transport import convert_hook_message

        arguments = native_signature.bind(*args, **kwargs).arguments
        message = (
            arguments["context"] if "context" in arguments else arguments["message"]
        )
        if isinstance(message, NewMessage.Event) and message is current_event():
            # The dispatcher may have already parsed this exact packet.
            values = await hook_arguments(message, original)
        else:
            converted = await convert_hook_message(services.bot, message)
            values = inject(converted, original)
        result = await original(**values)
        if isinstance(result, PyroMessage):
            if result is values.get("message"):
                return (
                    message.message
                    if isinstance(message, NewMessage.Event)
                    else message
                )
            event = await convert_hook_message(services.bot, result)
            return event.message
        return result

    call.__module__ = module.replace("pagermaid.", "pagermaid_compat.modify.", 1)
    call.__signature__ = native_signature
    return CommandHandler(call, registered._pgp_command__)
