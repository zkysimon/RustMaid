"""Native Telegram helpers alongside the shared application services."""

from importlib import import_module as _import_module

from pagermaid import common as _core


def __getattr__(name):
    if not name.startswith("__"):
        fullname = __name__ + "." + name
        try:
            return _import_module(fullname)
        except ModuleNotFoundError as error:
            if error.name != fullname:
                raise
    raise AttributeError(name)


def __dir__():
    return sorted(set(globals()) | set(dir(_core)))
