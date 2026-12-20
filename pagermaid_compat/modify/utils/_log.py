import logging

from pagermaid.utils import _log as _core

from ..version import pgm_pyrogram as pgm_pyrogram

telethon_logger = sdk_logger = logging.getLogger("telethon")
sdk_logger.setLevel(logging.INFO if _core.Config.DEBUG else logging.CRITICAL)


def __getattr__(name):
    if name == "__all__":
        return [key for key in __dir__() if not key.startswith("_")]
    return getattr(_core, name)


def __dir__():
    return sorted(set(globals()) | set(dir(_core)))
