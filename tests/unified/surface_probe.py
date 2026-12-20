"""Read both legacy import scopes inside one offline production plugin generation."""

import ast
import asyncio
import inspect
import json
import os
import sys
import textwrap
from importlib.machinery import EXTENSION_SUFFIXES
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from import_probe import client_constructors, offline_guard
from legacy_api import inventory
from system_libraries import native_library_fixture


def unconditional_result(function):
    """Describe only a literal no-op or unconditional RuntimeError in a known local API."""
    try:
        node = ast.parse(textwrap.dedent(inspect.getsource(function))).body[0]
    except (OSError, TypeError, SyntaxError, IndexError):
        return None
    if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
        return None
    body = node.body
    if (
        body
        and isinstance(body[0], ast.Expr)
        and isinstance(body[0].value, ast.Constant)
    ):
        body = body[1:]
    if len(body) == 1:
        statement = body[0]
        if isinstance(statement, ast.Pass):
            return "returns None"
        if isinstance(statement, ast.Return) and isinstance(
            statement.value, ast.Constant
        ):
            return f"returns {statement.value.value!r}"
        if isinstance(statement, ast.Raise) and isinstance(statement.exc, ast.Call):
            call = statement.exc
            if (
                isinstance(call.func, ast.Name)
                and call.func.id == "RuntimeError"
                and len(call.args) == 1
                and isinstance(call.args[0], ast.Constant)
            ):
                return f"raises RuntimeError({call.args[0].value!r})"
    return None


def observed_role(expected, exercise):
    try:
        value = exercise()
    except Exception as exc:  # noqa: BLE001 -- keep independent role failures in the report
        return {
            "expected": expected,
            "error": f"{type(exc).__name__}: {exc}",
            "passed": False,
        }
    return {"expected": expected, "observed": value, "passed": value == expected}


def role_checks(plugins):
    results = {}
    key = "pagermaid_surface_local_store"
    for dialect, plugin in plugins.items():
        peer = plugins["modify" if dialect == "pyro" else "pyro"]

        def exchange(writer=plugin, reader=peer, value=dialect):
            writer.sqlite[key] = value
            return reader.sqlite.get(key)

        def permissions(scoped=plugin):
            name = scoped.resolve("pagermaid.utils.listener").get_permission_name
            return [
                name(is_plugin, need_admin, "sample")
                for is_plugin in (False, True)
                for need_admin in (False, True)
            ]

        def version_flags(scoped=plugin):
            version = scoped.resolve("pagermaid.version")
            return [version.pgm_pyrogram, version.pgm_telethon]

        results[dialect] = {
            "peer reads this plugin's SQLite write": observed_role(dialect, exchange),
            "public permission names": observed_role(
                [
                    "modules.sample",
                    "system.sample",
                    "plugins.sample",
                    "plugins_root.sample",
                ],
                permissions,
            ),
            "version module selects the native dialect": observed_role(
                [dialect == "pyro", dialect == "modify"], version_flags
            ),
        }
    return results


async def observe(plans):
    root = Path.cwd()
    if root != Path(os.environ["TMPDIR"]) or not root.name.startswith(
        "pagermaid-surface-"
    ):
        raise RuntimeError("Use surface_check.py to stage an isolated application")
    stems = {f"surface_{dialect}" for dialect in plans}
    if {p.stem for p in Path("plugins").glob("*.py")} != stems:
        raise RuntimeError("Unexpected plugin in the disposable application")
    ssl = native_library_fixture("modify")
    blocked = offline_guard()
    with ssl:
        import pyrogram
        import telethon

    sys.path[:0] = [str(root), str(root / "plugins")]
    import _pagermaid_native

    binary = Path(_pagermaid_native.__file__).resolve()
    if binary.parent != root or not any(
        binary.name.endswith(ext) for ext in EXTENSION_SUFFIXES
    ):
        raise RuntimeError(f"Expected the compiled release extension, got {binary}")

    with client_constructors(pyrogram, telethon) as calls:
        from pagermaid import modules
        from pagermaid.common.reload import load_all
        from pagermaid.services import bot as owner
        from pagermaid_compat.transport import get_client

        owner.me = pyrogram.types.User(id=101, first_name="Surface", is_self=True)
        if set(modules.plugin_list) != stems:
            raise ValueError("Application discovery did not see both synthetic plugins")
        await load_all()
        plugins = {d: sys.modules[f"plugins.surface_{d}"] for d in plans}
        modern, legacy = plugins["pyro"], plugins["modify"]
        bridge = get_client(owner)
        if not (
            modern.bot is owner
            and isinstance(owner, pyrogram.Client)
            and legacy.bot is bridge
            and bridge._primary is owner
            and isinstance(bridge, telethon.TelegramClient)
            and modern.sqlite is legacy.sqlite
            and modern.scheduler is legacy.scheduler
            and modern.read_context is legacy.read_context
            and modern.resolve("pagermaid") is not legacy.resolve("pagermaid")
        ):
            raise AssertionError(
                "Plugin bindings do not share one primary client and application state"
            )
        observed = {}
        origins = {}
        for dialect, plugin in plugins.items():
            if plugin.__pagermaid_dialect__ != dialect:
                raise AssertionError(
                    f"{plugin.__name__} bound to {plugin.__pagermaid_dialect__}"
                )
            handler_types = (modern.CommandHandler, plugin.CommandHandler)
            observed[dialect] = {
                group: inventory(
                    plan, {}, importer=plugin.resolve, handler_types=handler_types
                )
                for group, plan in plans[dialect].items()
            }
            origins[dialect] = {}
            for name, error in observed[dialect]["declared"]["modules"].items():
                if error is None:
                    module = plugin.resolve(name)
                    origins[dialect][name] = module.__name__
                    path = getattr(module, "__file__", None)
                    if path and not Path(path).resolve().is_relative_to(root):
                        raise AssertionError(
                            f"{dialect} {name} came from outside the application: {path}"
                        )
        if calls["pyro"] != [owner] or any(
            client is not bridge for client in calls["modify"]
        ):
            raise AssertionError("An independent SDK client was constructed")
        roles = role_checks(plugins)
        if blocked or list(root.rglob("*.session*")):
            raise AssertionError(f"Unexpected external I/O or session: {blocked}")
        shared_auth = getattr(type(bridge), "_primary_auth", None)
        primary_owned = [
            name
            for name in (
                "sign_in",
                "sign_up",
                "send_code_request",
                "qr_login",
                "log_out",
            )
            if shared_auth is not None
            and getattr(type(bridge), name, None) is shared_auth
        ]
        transport_roles = {}
        for name in (
            "start",
            "disconnect",
            "set_proxy",
            "sign_in",
            "sign_up",
            "send_code_request",
            "qr_login",
            "log_out",
        ):
            provider = next(
                (cls for cls in type(bridge).__mro__ if name in vars(cls)), None
            )
            if provider is not None:
                transport_roles[name] = {
                    "provider": f"{provider.__module__}.{provider.__qualname__}",
                    "same_sdk_descriptor": inspect.getattr_static(type(bridge), name)
                    is inspect.getattr_static(telethon.TelegramClient, name),
                    "literal_behavior": unconditional_result(getattr(bridge, name)),
                }
        policies = {d: {} for d in plans}
        for name in (*primary_owned, "set_proxy", "disconnect"):
            if action := unconditional_result(getattr(bridge, name, None)):
                policies["modify"][f"pagermaid.services:bot.{name}"] = action
        for dialect, plugin in plugins.items():
            telemetry = plugin.resolve("pagermaid.modules.mixpanel")
            for name in (
                "read_sponsored",
                "click_sponsored",
                "log_sponsored_clicked_one",
                "log_sponsored_clicked",
                "add_log_sponsored_clicked_task",
            ):
                function = getattr(telemetry, name, None)
                if function is not None and (action := unconditional_result(function)):
                    policies[dialect][f"pagermaid.modules.mixpanel:{name}"] = action
        return {
            "observed": observed,
            "origins": origins,
            "role_checks": roles,
            "managed_transport": transport_roles,
            "primary_owned": primary_owned,
            "consolidation": policies,
            "runtime": {
                "pid": os.getpid(),
                "extension": binary.name,
                "primary_clients": 1,
                "modify_view_of_primary": True,
                "shared_services": True,
            },
        }


if __name__ == "__main__":
    with patch("socket.has_ipv6", False):
        data = asyncio.run(observe(json.load(sys.stdin)))
    Path("surface-result.json").write_text(json.dumps(data), encoding="utf-8")
