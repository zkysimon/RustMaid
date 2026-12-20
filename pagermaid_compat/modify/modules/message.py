# ruff: noqa: F401 -- Public Modify imports for third-party plugins.
from telethon.errors import AuthKeyError, ForbiddenError
from telethon.errors.rpcerrorlist import (
    ChatForwardsRestrictedError,
    FloodWaitError,
    MessageIdInvalidError,
)
from telethon.tl.types import ChannelForbidden

from .._shared import shared_exports

__getattr__, __dir__ = shared_exports("pagermaid.modules.message", globals())
