"""Import shared PagerMaid services under their canonical module identity."""

import sys
from importlib import import_module
from importlib.machinery import PathFinder
from importlib.util import find_spec, spec_from_loader

_PREFIX = __package__ + "."
# Native portions have files in this facade. Other modules in these areas
# belong to the running application, including any installed built-ins.
_AREAS = {
    "_dispatch",
    "_legacy_config",
    "_legacy_storage",
    "_runtime_backend",
    "_settings",
    "common",
    "config",
    "dependence",
    "group_manager",
    "hook",
    "modules",
    "static",
    "sub_utils",
    "update",
    "utils",
    "web",
}

# Built-ins historically re-exported these bindings when they imported them.
# Keep the same SDK for a plugin that imports a helper from a built-in.
_NATIVE = {
    "bot": "services",
    "Client": "enums",
    "Message": "enums",
    "CommandHandler": "enums.command",
    "listener": "listener",
    "attach_log": "utils.bot_utils",
    "edit_delete": "utils.bot_utils",
    "log": "utils.bot_utils",
    "upload_attachment": "utils.bot_utils",
    "from_self": "utils.listener",
    "from_msg_get_sudo_uid": "utils.listener",
    "pgm_pyrogram": "version",
    "pgm_telethon": "version",
}


def shared_exports(canonical, namespace):
    """Delegate missing built-in exports without registering another command suite."""
    commands = {}

    def directory():
        return sorted(set(namespace) | set(dir(import_module(canonical))))

    def lookup(name):
        if name == "__all__":
            return [key for key in directory() if not key.startswith("_")]
        if name.startswith("__"):
            raise AttributeError(name)
        value = getattr(import_module(canonical), name)
        if name in ("_telethon", "_pyrogram"):
            return name == "_telethon"
        if name in _NATIVE:
            return getattr(import_module(_PREFIX + _NATIVE[name]), name)
        from pagermaid.enums.command import CommandHandler

        if isinstance(value, CommandHandler):
            from .modules._commands import view

            cached = commands.get(name)
            if cached is None or cached[0] is not value:
                commands[name] = cached = (value, view(canonical, name, value))
            return cached[1]
        return value

    return lookup, directory


class _SharedModule:
    def __init__(self, target):
        self.target = target

    def create_module(self, spec):
        return None

    def exec_module(self, module):
        if self.target.startswith("pagermaid.modules."):
            module.__getattr__, module.__dir__ = shared_exports(
                self.target, vars(module)
            )
        else:
            # Leave canonical __spec__, __package__ and reload behavior intact.
            sys.modules[module.__name__] = import_module(self.target)


class _SharedImports:
    def find_spec(self, fullname, path, target=None):
        if not fullname.startswith(_PREFIX):
            return None
        relative = fullname[len(_PREFIX) :]
        if relative.partition(".")[0] not in _AREAS:
            return None

        parent = sys.modules[fullname.rpartition(".")[0]]
        if parent.__name__ == __package__ or parent.__name__.startswith(_PREFIX):
            native = PathFinder.find_spec(fullname, path)
            if native is not None:
                return native

        canonical = "pagermaid." + relative
        if canonical in sys.modules:
            is_package = hasattr(sys.modules[canonical], "__path__")
        else:
            spec = find_spec(canonical)
            if spec is None:
                return None
            is_package = spec.submodule_search_locations is not None
        return spec_from_loader(
            fullname, _SharedModule(canonical), is_package=is_package
        )


def install():
    if not any(isinstance(finder, _SharedImports) for finder in sys.meta_path):
        sys.meta_path.insert(0, _SharedImports())
