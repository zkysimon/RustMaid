"""Offline child of catalog_check.py. One plugin discovery, registry and SDK owner."""

import asyncio
import hashlib
import inspect
import json
import os
import platform
import sys
import traceback
from contextlib import contextmanager
from importlib import metadata
from importlib.machinery import EXTENSION_SUFFIXES
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [
    str(HERE),
    str(HERE.parent / "legacy_plugins"),
    str(HERE.parent / "compat"),
]
from decorator_audit import parameters
from probe import ABSENT, describe, resolve
from system_libraries import native_library_fixture


def offline_guard():
    blocked = []
    events = {
        "socket.connect",
        "socket.bind",
        "socket.sendto",
        "socket.sendmsg",
        "socket.getaddrinfo",
        "socket.gethostbyname",
        "socket.gethostbyaddr",
        "os.system",
        "os.exec",
        "os.posix_spawn",
        "os.spawn",
        "subprocess.Popen",
    }

    def guard(event, args):
        if event in events or (
            event in {"sqlite3.connect", "open"}
            and ".session" in str(args[0]).lower().split(os.sep)[-1]
        ):
            blocked.append(event)
            raise RuntimeError(f"Offline catalog probe blocked {event}")

    sys.addaudithook(guard)
    return blocked


@contextmanager
def client_constructors(pyrogram, telethon):
    """Observe real constructors without replacing them or changing their signatures."""
    calls = {"pyro": [], "modify": []}
    watched = {
        pyrogram.Client.__init__.__code__: calls["pyro"],
        telethon.TelegramClient.__init__.__code__: calls["modify"],
    }

    def trace(frame, event, arg):
        if event == "call" and frame.f_code in watched:
            watched[frame.f_code].append(frame.f_locals["self"])

    previous = sys.getprofile()
    sys.setprofile(trace)
    try:
        yield calls
    finally:
        sys.setprofile(previous)


@contextmanager
def record_gaps(gaps, label):
    try:
        yield
    except Exception as exc:  # noqa: BLE001 - preserve independent acceptance results
        last = traceback.extract_tb(exc.__traceback__)[-1]
        gaps.append(
            f"{label}: {type(exc).__name__} in {Path(last.filename).name}:{last.lineno}: {exc}"
        )


def export_values(dialect, targets, gaps):
    values = {}
    results = {}
    for key, stem in targets.items():
        module = sys.modules.get("plugins." + stem)
        obj = getattr(module, "value", ABSENT)
        binding = getattr(module, "__pagermaid_dialect__", None)
        if obj is not ABSENT and binding != dialect:
            gaps.append(
                f"{stem} imported {key} with {binding!r} bindings; expected {dialect}"
            )
        values[key] = obj
        results[key] = {"plugin": stem, "dialect": binding, "shape": describe(obj)}
        if key.partition(":")[0].split(".")[0] in {"pyrogram", "telethon"}:
            results[key]["native_identity"] = obj is not ABSENT and obj is resolve(key)
    return values, results


def contract(values, sample, command, dialect):
    """Bind against the listener and registered CommandHandler actually received by the plugin."""
    methods = {"listener": sample.listener, "sub_command": command.sub_command}
    if dialect == "pyro":
        methods["raw_listener"] = values["pagermaid.listener:raw_listener"]
    aliases = {}
    for key, value in values.items():
        for name, method in methods.items():
            if value is method:
                aliases[key.replace(":", ".")] = name
    api = {
        "aliases": aliases,
        "signatures": {name: parameters(fn) for name, fn in methods.items()},
        "alias_signatures": {},
        "known_callables": sorted(aliases),
        "literal_option_reads": {},
        "removed_keys": [],
    }
    if dialect == "modify":
        from telethon import events

        module = inspect.getmodule(sample.listener)
        api["removed_keys"] = sorted(module._LISTENER_OPTIONS)
        api["native_builder_parameters"] = {
            builder.__name__: parameters(builder)
            for builder in (events.NewMessage, events.MessageEdited)
        }
    return api


def same_application(values, owner, bridge, constructors, gaps):
    from pyrogram import Client as PyroClient
    from pyrogram.types import Message as PyroMessage
    from telethon import TelegramClient
    from telethon.tl.patched import Message as ModifyMessage

    from pagermaid import services
    from pagermaid.static import read_context

    pyro, modify = values["pyro"], values["modify"]

    def check(ok, message):
        if not ok:
            gaps.append(message)

    check(
        constructors["pyro"] == [owner],
        "Expected exactly one Pyrogram Client constructor for the owner",
    )
    check(
        all(obj is bridge for obj in constructors["modify"]),
        "An independent Telethon client was created",
    )
    check(
        isinstance(owner, PyroClient) and isinstance(bridge, TelegramClient),
        "Wrong native SDK clients",
    )
    for api, bot, client, message in (
        (pyro, owner, PyroClient, PyroMessage),
        (modify, bridge, TelegramClient, ModifyMessage),
    ):
        check(
            api["pagermaid:bot"] is api["pagermaid.services:bot"] is bot,
            "Root and services bot differ",
        )
        for key, native in (
            ("pagermaid.enums:Client", client),
            ("pagermaid.enums:Message", message),
        ):
            obj = api[key]
            check(
                inspect.isclass(obj) and issubclass(obj, native),
                f"{key} does not inherit {native}",
            )
        check(
            api["pagermaid.enums:Message"] is api["pagermaid.utils:Message"],
            "Legacy Message aliases differ",
        )
        check(
            api["pagermaid.static:read_context"] is read_context,
            "Different active-message maps",
        )
        for key in ("client", "scheduler", "sqlite"):
            check(
                api["pagermaid.services:" + key] is getattr(services, key),
                "Separate services." + key,
            )
    check(
        pyro["pagermaid.listener:_lock"] is modify["pagermaid.listener:_lock"],
        "Separate dispatch locks",
    )
    check(
        pyro["pagermaid.listener:listener"]
        is not modify["pagermaid.listener:listener"],
        "Listeners share one dialect",
    )
    check(
        modify["pagermaid:user_id"] == owner.me.id,
        "Legacy user_id does not identify the primary account",
    )
    cfg = modify["pagermaid:config"]
    check(
        cfg["git_source"] == modify["pagermaid.config:Config"].GIT_SOURCE,
        "Archived config[key] lookup failed",
    )
    check(
        modify["pagermaid:redis"] is None,
        "Disabled Redis export did not resolve to None",
    )


async def describe_modify_views(values, observations, bridge):
    """Keep concrete origins in the report; compare their verified public SDK types too."""
    from telethon import TelegramClient

    from pagermaid.enums.command import CommandHandler

    for key in ("pagermaid:bot", "pagermaid.services:bot"):
        obj = values[key]
        if (
            obj is bridge
            and isinstance(obj, TelegramClient)
            and inspect.iscoroutinefunction(type(obj).__call__)
        ):
            observations[key]["compatibility"] = (
                "Same Telethon view of the primary client"
            )
            observations[key]["comparable_shape"] = {
                **observations[key]["shape"],
                "type": f"{TelegramClient.__module__}.{TelegramClient.__qualname__}",
            }
    key = "pagermaid.modules.prune:self_prune"
    handler = values[key]
    if (
        type(handler) is values["pagermaid.enums.command:CommandHandler"]
        and isinstance(handler, CommandHandler)
        and inspect.iscoroutinefunction(handler.func())
        and inspect.iscoroutinefunction(handler.handler)
    ):
        # The published dme plugin aliases self_prune and awaits .handler(message).
        # An invalid count takes the input-error branch before any deletion.
        message = SimpleNamespace(parameter=["invalid"], edit=AsyncMock())
        await handler.handler(message)
        message.edit.assert_awaited_once_with(
            values["pagermaid.utils:lang"]("arg_error")
        )
        observations[key]["compatibility"] = (
            "Plugin's CommandHandler; dme's .handler(message) call returned the input error"
        )
        observations[key]["comparable_shape"] = {
            **observations[key]["shape"],
            "type": f"{CommandHandler.__module__}.{CommandHandler.__qualname__}",
        }
    key = "pagermaid:version"
    version = values[key]
    if (
        inspect.ismodule(version)
        and version.__name__ == "pagermaid_compat.modify.version"
        and (
            version.pgm_version,
            version.pgm_version_code,
            version.pgm_telethon,
            version.pgm_pyrogram,
        )
        == ("1.5.14", 1514, True, False)
    ):
        observations[key]["compatibility"] = (
            "Modify version module has the four original public values"
        )
        observations[key]["comparable_shape"] = {"module": "pagermaid.version"}


async def run(plan):
    root = Path.cwd()
    if root != Path(os.environ.get("TMPDIR", "")) or not root.name.startswith(
        "pagermaid-unified-catalog-"
    ):
        raise RuntimeError("Use catalog_check.py to create the disposable installation")
    expected = {stem for targets in plan.values() for stem in targets.values()} | {
        "get_status",
        "hyperlink",
    }
    if {p.stem for p in Path("plugins").glob("*.py")} != expected:
        raise ValueError("Unexpected plugin files in isolated installation")
    library = native_library_fixture("modify")
    blocked = offline_guard()
    with library:
        import pyrogram
        import telethon

    for sdk in (pyrogram, telethon):
        installed = metadata.distribution(sdk.__name__).locate_file(
            sdk.__name__ + "/__init__.py"
        )
        if not installed.samefile(sdk.__file__):
            raise RuntimeError(f"Expected installed {sdk.__name__}, got {sdk.__file__}")

    sys.path[:0] = [str(root), str(root / "plugins")]
    import _pagermaid_native

    extension = Path(_pagermaid_native.__file__).resolve()
    if extension.parent != root or not any(
        extension.name.endswith(suffix) for suffix in EXTENSION_SUFFIXES
    ):
        raise RuntimeError(f"Expected the staged production extension, got {extension}")
    with client_constructors(pyrogram, telethon) as constructors:
        from pagermaid import modules
        from pagermaid.common.reload import load_all
        from pagermaid.services import bot as owner
        from pagermaid_compat.transport import get_client

        if set(modules.plugin_list) != expected:
            raise AssertionError("Production plugin discovery missed the fixture")
        from offline import OWNER

        owner.me = pyrogram.types.User(
            id=OWNER, first_name="Offline", is_self=True, is_premium=True
        )
        await load_all()
        bridge = get_client(owner)

        gaps, values, dialects, callbacks = [], {}, {}, {}
        if rejected := expected - set(modules.plugin_list):
            gaps.append(f"Production loader rejected {sorted(rejected)}")
        for package in ("pagermaid", "pagermaid_compat", "pyromod"):
            if (
                not Path(sys.modules[package].__file__)
                .resolve()
                .is_relative_to(root / package)
            ):
                gaps.append(f"Unexpected runtime package origin for {package}")
        sample_info = {
            "pyro": ("get_status", "get_emoji_status"),
            "modify": ("hyperlink", "hyperlink"),
        }
        for dialect, targets in plan.items():
            values[dialect], observations = export_values(dialect, targets, gaps)
            modname, funcname = sample_info[dialect]
            sample = sys.modules.get("plugins." + modname)
            api = None
            if getattr(sample, "__pagermaid_dialect__", None) != dialect:
                gaps.append(
                    f"{modname}: unmodified callback was not loaded with {dialect} bindings"
                )
            with record_gaps(gaps, f"{dialect} decorator API"):
                api = contract(
                    values[dialect], sample, getattr(sample, funcname), dialect
                )
            if dialect == "modify":
                with record_gaps(gaps, "Modify public type checks"):
                    await describe_modify_views(values[dialect], observations, bridge)
            dialects[dialect] = {
                "sdk_version": pyrogram.__version__
                if dialect == "pyro"
                else telethon.__version__,
                "imports": observations,
                "contract": api,
            }

        with record_gaps(gaps, "Reviewed callbacks"):
            sys.path.insert(0, str(HERE / "catalog"))
            from callbacks import exercise

            callbacks = await exercise(owner, bridge)

        with record_gaps(gaps, "Shared application state"):
            same_application(values, owner, bridge, constructors, gaps)

        if blocked or list(root.rglob("*.session*")):
            gaps.append(f"Unexpected external I/O or session file: {blocked}")
        runtime = {
            "pid": os.getpid(),
            "python": sys.version,
            "plugin_directory": "plugins",
            "discovered": len(expected),
            "loaded": len(set(modules.plugin_list) & expected),
            "pyrogram_clients": len(constructors["pyro"]),
            "telethon_native_constructors": len(constructors["modify"]),
            "extension": extension.name,
            "extension_sha256": hashlib.sha256(extension.read_bytes()).hexdigest(),
            "blocked_events": blocked,
        }
        return {
            "gaps": gaps,
            "runtime": runtime,
            "dialects": dialects,
            "callbacks": callbacks,
        }


if __name__ == "__main__":
    # On Windows a WMI timeout makes platform.uname() fall back to the local ver
    # command. Cache the real answer before installing either I/O guard.
    if sys.platform == "win32":
        platform.uname()
    with patch("socket.has_ipv6", False):
        request = json.load(sys.stdin)
        if sys.argv[1:]:
            if (
                len(sys.argv) != 3
                or sys.argv[1] != "--original"
                or sys.argv[2] not in {"pyro", "modify"}
            ):
                raise ValueError(
                    "Use catalog_check.py to invoke a pinned reference control"
                )
            from probe import run as original_probe

            result = asyncio.run(original_probe(sys.argv[2], request))
        else:
            result = asyncio.run(run(request))
    Path("catalog-result.json").write_text(json.dumps(result), encoding="utf-8")
