# ruff: noqa: F401 -- Public Modify imports for third-party plugins.
from telethon.errors import UnauthorizedError, UsernameInvalidError

from .._shared import shared_exports

__getattr__, __dir__ = shared_exports("pagermaid.modules.sentry", globals())
