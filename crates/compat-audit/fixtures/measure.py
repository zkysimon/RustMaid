"""Test-only measurements. Facade lookups always come from a discovered plugin."""
import asyncio
import inspect
import json
import os
import sys
import traceback
from functools import cache, cached_property
from importlib import import_module
from pathlib import Path
from types import ModuleType, SimpleNamespace

from legacy_api import describe, error_text, function_shape, lookup

probes = {}


def import_target(key, scope):
    # Keys come only from the Rust-validated, embedded catalog. Use the actual
    # import bytecode, including fromlist and package submodule fallback.
    module, member = key.split(":")
    statement = f"from {module} import {member} as value" if member else f"import {module} as value"
    local = {}
    exec(statement, scope, local)
    return local["value"]


def observe(key, read, project=lambda value: value):
    try:
        value = read()
    except (Exception, SystemExit) as exc:
        missing = isinstance(exc, AttributeError)
        module, _, member = key.partition(":")
        if isinstance(exc, ModuleNotFoundError):
            # The Rust scoped importer supplies the message but not exc.name.
            candidates = [module, module + "." + member]
            absent = exc.name or str(exc).removeprefix("No module named '").removesuffix("'")
            missing = any(name == absent or name.startswith(absent + ".") for name in candidates)
        elif isinstance(exc, ImportError):
            missing = bool(member and str(exc).startswith(f"cannot import name '{member}'"))
        return {"status": "missing" if missing else "lookup_error", "error": error_text(exc)}
    try:
        return {"status": "resolved", "value": project(value)}
    except (Exception, SystemExit) as exc:
        return {"status": "inspection_error", "error": error_text(exc)}


def catalog_shape(value):
    if inspect.ismodule(value):
        return {"module": value.__name__}
    cls = type(value)
    result = {"type": f"{cls.__module__}.{cls.__qualname__}"}
    if inspect.isclass(value):
        result["class"] = value.__qualname__
        if value.__module__.split(".")[0] in {"pyrogram", "telethon", "httpx2"}:
            result["native_module"] = value.__module__
    if callable(value):
        result["async"] = inspect.iscoroutinefunction(value)
        try:
            sig = inspect.signature(value)
        except (TypeError, ValueError):
            return result
        params = [p.replace(annotation=p.empty) for p in sig.parameters.values()]
        result["signature"] = str(sig.replace(parameters=params, return_annotation=sig.empty))
    return result


def surface_row(scope, key, handler_types):
    module, path = key.split(":")
    parent, _, attr = path.rpartition(".")

    def shape(raw):
        if parent and inspect.isroutine(raw) and not isinstance(raw, (property, cached_property)):
            receiver = lookup(scope.resolve(module), parent)
            if not isinstance(receiver, (type, ModuleType)):
                # Match the reference's bound instance signatures, including
                # SDK-installed closures. Never evaluate property getters.
                return {"kind": "instance callable", **function_shape(getattr(receiver, attr), True)}
        return describe(raw, bool(parent), {}, detailed=True, handler_types=handler_types)

    return observe(key, lambda: lookup(scope.resolve(module), path), shape)


def module_name(module):
    if not inspect.ismodule(module):
        raise TypeError(f"resolved to {type(module).__name__}, expected a module")
    return module.__name__


def measure(dialect, plan, peer):
    scope = probes[dialect]
    sdk_name = "pyrogram" if dialect == "pyro" else "telethon"
    sdk = import_module(sdk_name)
    cls = sdk.Client if dialect == "pyro" else sdk.TelegramClient
    groups = {}
    groups["catalog"] = {
        key: observe(key, lambda: scope.target(key), catalog_shape) for key in plan["catalog"]
    }
    groups["native_identities"] = {
        key: observe(key, lambda: scope.target(key) is import_target(key, globals()))
        for key in plan["native_identities"]
    }

    handler_types = []
    for plugin in (scope, peer):
        try:
            handler = plugin.resolve("pagermaid.enums.command").CommandHandler
        except (Exception, SystemExit):
            # The ordinary declared-symbol row records this failed lookup.
            continue
        if isinstance(handler, type):
            handler_types.append(handler)
    for group in ("declared", "sdk"):
        modules = group + "_modules"
        groups[modules] = {
            key: observe(key, lambda: scope.resolve(key), module_name)
            for key in plan[modules]
        }
        symbols = group + "_symbols"
        groups[symbols] = {key: surface_row(scope, key, tuple(handler_types)) for key in plan[symbols]}

    def decorator(name):
        if name == "sub_command":
            if scope.registration_error:
                raise RuntimeError(scope.registration_error)
            return scope.handler.sub_command
        return scope.target("pagermaid.listener:" + name)

    def parameters(method):
        return [
            [p.name, p.kind.name, p.default is p.empty]
            for p in inspect.signature(method).parameters.values()
        ]

    groups["decorator_signatures"] = {
        name: observe(name, lambda: decorator(name), parameters) for name in plan["decorator_signatures"]
    }

    def service(name, plugin=scope):
        return getattr(plugin.resolve("pagermaid.services"), name)

    def sqlite_exchange():
        key = "compat_audit_" + dialect
        service("sqlite")[key] = dialect
        return service("sqlite", peer).get(key)

    def shared(module, member):
        value = getattr(scope.resolve(module), member)
        return value is not None and value is getattr(peer.resolve(module), member)

    def permissions():
        name = scope.resolve("pagermaid.utils.listener").get_permission_name
        return [name(plugin, admin, "sample") for plugin in (False, True) for admin in (False, True)]

    def flags():
        version = scope.resolve("pagermaid.version")
        return [version.pgm_pyrogram, version.pgm_telethon]

    def native_bot():
        bot = service("bot")
        return isinstance(bot, cls) and bot is scope.target("pagermaid:bot")

    roles = {
        "assigned_dialect": lambda: scope.assigned,
        "sdk_version": lambda: sdk.__version__,
        "native_bot_and_root_alias": native_bot,
        "version_flags": flags,
        "permission_names": permissions,
        "peer_sqlite_read_after_write": sqlite_exchange,
        "shared_scheduler": lambda: shared("pagermaid.services", "scheduler"),
        "shared_http_client": lambda: shared("pagermaid.services", "client"),
        "shared_read_context": lambda: shared("pagermaid.static", "read_context"),
        "scoped_pagermaid_modules": lambda: scope.resolve("pagermaid") is not peer.resolve("pagermaid"),
    }
    groups["roles"] = {key: observe(key, check) for key, check in roles.items()}
    return {"sdk_file": sdk.__file__, "sdk_version": sdk.__version__, "groups": groups}


def finish():
    try:
        directory = Path(__file__).parent
        plan = json.loads((directory / "plan.json").read_bytes())
        observed = {
            "pid": os.getpid(), "python": sys.version, "platform": sys.platform,
            "dialects": {
                "pyro": measure("pyro", plan["pyro"], probes["modify"]),
                "modify": measure("modify", plan["modify"], probes["pyro"]),
            },
        }
        with (directory / "observations.json").open("x", encoding="utf-8") as out:
            json.dump(observed, out, allow_nan=False)
    except BaseException:
        traceback.print_exc()
        raise


def add_probe(dialect, assigned, resolve, target, register):
    guard = sys.modules.get("sitecustomize")
    expected = Path(__file__).with_name("sitecustomize.py").resolve()
    if not getattr(guard, "active", False) or Path(guard.__file__).resolve() != expected:
        raise RuntimeError("offline startup hook was not installed")
    guard.inspecting = True
    if dialect in probes:
        raise RuntimeError(f"duplicate audit fixture: {dialect}")
    try:
        handler, error = register(), None
    except (Exception, SystemExit) as exc:
        handler, error = None, error_text(exc)
    probes[dialect] = SimpleNamespace(assigned=assigned, resolve=cache(resolve), target=target,
                                      handler=handler, registration_error=error)
    if len(probes) == 2:
        # Run after discovery has restored the SDK's temporary registration hooks.
        asyncio.get_running_loop().call_soon(finish)
