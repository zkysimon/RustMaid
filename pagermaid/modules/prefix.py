"""Manage this account's command prefixes from chat."""

from pyrogram.enums import ParseMode

from pagermaid.common._help_format import command_example
from pagermaid.enums import Message
from pagermaid.listener import listener
from pagermaid.utils import lang
from pagermaid.utils.listener import from_self
from pagermaid_compat import prefixes


@listener(
    is_plugin=False,
    outgoing=True,
    command="prefix",
    need_admin=True,
    description=lang("prefix_des"),
    parameters=lang("prefix_parameters"),
)
async def prefix(message: Message):
    # An explicitly granted system.prefix sudo permission still reaches the callback.
    if not from_self(message):
        return

    words = (message.arguments or "").split()
    active = prefixes.current()
    invalid = False
    if words:
        action, *values = words
        if not values and action not in ("set", "add", "remove", "reset"):
            action, values = "set", [action]
        try:
            active = await prefixes.update(action, values)
        except ValueError:
            invalid = True
            active = prefixes.current()

    lines = [lang("prefix_invalid")] if invalid else []
    lines.extend([lang("prefix_active"), "  ".join(active)])
    hint = lang("prefix_usage" if invalid or not words else "prefix_next")
    lines.append(hint.format(command=command_example(message, "prefix", active=active)))
    await message.edit("\n".join(lines), parse_mode=ParseMode.DISABLED)
