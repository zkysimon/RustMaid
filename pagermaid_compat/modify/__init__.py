"""The historical Modify package bound to the running PagerMaid account."""

import sys as _sys
from importlib import import_module as _import_module

import pagermaid as _core
from pagermaid import logs as logs, module_dir as module_dir, working_dir as working_dir

from ._shared import install as _install
from .version import pgm_pyrogram as pgm_pyrogram, pgm_telethon as pgm_telethon

_install()

_MODULES = {
    "common",
    "config",
    "dependence",
    "enums",
    "group_manager",
    "hook",
    "inject",
    "listener",
    "modules",
    "services",
    "single_utils",
    "static",
    "sub_utils",
    "update",
    "utils",
    "version",
    "web",
}
_LAZY = {
    "bot",
    "log",
    "persistent_vars",
    "redis",
    "redis_status",
    "scheduler",
    "silent",
    "user_id",
}


def __getattr__(name):
    if name == "__all__":
        return [key for key in __dir__() if not key.startswith("_")]
    if name in _MODULES:
        return _import_module("." + name, __name__)
    if name == "bot":
        from .services import bot

        return bot
    if name == "log":
        from ._legacy import log

        return log
    if name == "user_id":
        services = _sys.modules.get(__name__ + ".services")
        me = getattr(getattr(services, "bot", None), "me", None)
        return getattr(me, "id", 0) or _core.user_id
    if name in _LAZY:
        return getattr(_core, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def __dir__():
    # A star import historically includes the submodules already imported at
    # application startup. Resolve those names to their Modify views.
    return sorted(set(globals()) | _LAZY | (_MODULES & vars(_core).keys()))
