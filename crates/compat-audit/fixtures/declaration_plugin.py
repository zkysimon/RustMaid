"""Test-only entry loaded in the production plugin import scope."""
from importlib import import_module

from _compat_declarations import record


def resolve(name, member=None):
    if member is not None:
        module = __import__(name, globals(), locals(), (member,), 0)
        return getattr(module, member)
    module = import_module(name)
    if __import__(name, globals(), locals(), ("__name__",), 0) is not module:
        raise ImportError(f"inconsistent scoped imports for {name}")
    return module


def register_parent():
    from pagermaid.listener import listener

    @listener(command="compat_probe_" + DIALECT, ignore_edited=True)
    async def parent(message):
        raise AssertionError("declaration binding must never dispatch a callback")

    return parent


record(DIALECT, __pagermaid_dialect__, resolve, register_parent)
