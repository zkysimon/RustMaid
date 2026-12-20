"""Legacy Modify utilities with the canonical logger, configuration and storage."""

from importlib import import_module as _import_module

from pagermaid import utils as _core

_NATIVE = {
    "Message": ("..enums", "Message"),
    "attach_log": (".bot_utils", "attach_log"),
    "edit_delete": (".bot_utils", "edit_delete"),
    "from_self": (".listener", "from_self"),
    "obtain_message": (".._legacy", "obtain_message"),
    "upload_attachment": (".._legacy", "upload_attachment"),
    "sdk_logger": ("._log", "sdk_logger"),
    "telethon_logger": ("._log", "telethon_logger"),
    "pgm_pyrogram": ("..version", "pgm_pyrogram"),
    "pgm_telethon": ("..version", "pgm_telethon"),
}


def __getattr__(name):
    if name == "__all__":
        return [key for key in __dir__() if not key.startswith("_")]
    if name in _NATIVE:
        module, member = _NATIVE[name]
        return getattr(_import_module(module, __name__), member)
    if name in {"bot_utils", "listener", "_log"}:
        return _import_module("." + name, __name__)
    return getattr(_core, name)


def __dir__():
    return sorted(set(globals()) | set(dir(_core)) | _NATIVE.keys())
