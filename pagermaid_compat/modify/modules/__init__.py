"""Modify imports of the application's built-ins and plugin inventory."""

from importlib import import_module as _import_module

from pagermaid import modules as _core


def __getattr__(name):
    if name in _core.module_list:
        return _import_module("." + name, __name__)
    if name in _core.plugin_list:
        return _import_module("plugins." + name)
    return getattr(_core, name)


def __dir__():
    return sorted(set(globals()) | set(dir(_core)) | set(_core.__all__))
