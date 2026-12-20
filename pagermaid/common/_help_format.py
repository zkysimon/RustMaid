from pyrogram.enums import ParseMode
from pyrogram.types import LinkPreviewOptions

from pagermaid.common._plugin_backend import command_prefix
from pagermaid.utils import alias_command
from pagermaid_compat import prefixes

HELP_PREFIX = ","
ALIAS_OPTIONS = {"outgoing": True}


def command_example(message, name, *, active=None):
    """Use the invoking prefix when it still works in the displayed configuration."""
    name = alias_command(name)
    prefix = command_prefix(message)
    if active is None:
        if prefix == "/":
            return prefix + name
        active = prefixes.current()
    if prefix not in active:  # The command itself may just have replaced its prefix.
        preferred = prefixes.preferred()
        prefix = preferred if preferred in active else active[0]
    example = prefix + name
    # With e.g. "!" and "!p", "!prefix" matches "!p" followed by "refix".
    if any(len(other) > len(prefix) and example.startswith(other) for other in active):
        return max(active, key=len) + name
    return example


def edit_options():
    return {
        "parse_mode": ParseMode.MARKDOWN,
        "link_preview_options": LinkPreviewOptions(is_disabled=True),
    }
