import contextlib
import sys as _sys
import warnings

import pagermaid.update  # noqa: F401 - run migrations before reading configuration
from pagermaid.config import Config as _Config
from pagermaid.static import working_dir as working_dir
from pagermaid.utils import logs as _logs
from pagermaid.version import pgm_telethon

if pgm_telethon:
    warnings.filterwarnings("ignore", module="telethon")

module_dir = __path__[0]

if not _Config.API_ID or not _Config.API_HASH:
    _logs.warning("Api-ID or Api-HASH Not Found!")
    _Config.API_ID = _Config.DEFAULT_API_ID
    _Config.API_HASH = _Config.DEFAULT_API_HASH

with contextlib.suppress(ImportError):
    import winuvloop

    winuvloop.install()


logs = _logs


def __getattr__(name):
    if name == "__all__":
        # Include existing public attributes (including imported submodules) as
        # well as lazy exports when an older plugin explicitly requests them all.
        return [key for key in __dir__() if not key.startswith("_")]
    if name == "silent":
        return bool(_Config.SILENT)
    if name == "user_id":
        # Startup sets the native client's me before loading plugins. An import
        # before that point must neither connect a client nor schedule a get_me().
        services = _sys.modules.get(__name__ + ".services")
        bot = getattr(services, "bot", None)
        return getattr(getattr(bot, "me", None), "id", 0) or 0
    if name == "bot":
        from .services import bot

        return bot
    if name == "scheduler":
        from .dependence import scheduler

        return scheduler
    if name == "log":
        from ._legacy import log

        return log
    if name in {"persistent_vars", "redis", "redis_status"}:
        from ._legacy_storage import get_legacy_storage

        return get_legacy_storage(name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def __dir__():
    return sorted(
        set(globals())
        | {
            "bot",
            "scheduler",
            "log",
            "user_id",
            "silent",
            "persistent_vars",
            "redis",
            "redis_status",
        }
    )
