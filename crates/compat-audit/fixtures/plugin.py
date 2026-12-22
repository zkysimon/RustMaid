"""Test-only plugin template. The Rust binary supplies DIALECT as a literal."""
from importlib import import_module

from _compat_measure import add_probe, import_target


def resolve(name):
    module = import_module(name)
    if __import__(name, globals(), locals(), ("__name__",), 0) is not module:
        raise ValueError(f"inconsistent scoped imports for {name}")
    return module


def catalog_import(key):
    return import_target(key, globals())


def register():
    from pagermaid.listener import listener

    @listener(command="compat_probe_" + DIALECT, ignore_edited=True)
    async def probe(message):
        raise AssertionError("the import audit must never dispatch its fixture")

    return probe


add_probe(DIALECT, globals().get("__pagermaid_dialect__"), resolve, catalog_import, register)
