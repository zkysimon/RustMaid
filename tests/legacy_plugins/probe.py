"""Offline child of check.py. Imports only the digest-checked samples from the catalog and archive."""

import asyncio
import hashlib
import importlib
import inspect
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, call, patch

ABSENT = object()
HYPERLINK_SHA256 = "3af8ded48ab34701ffd050e23564ddd8fbfa9c78d21731a7244848400967160d"
GAME_SHA256 = {
    "pyro": "619c7038040791c882d7637da909ebc3ad7cb8ff04e12192f60090ffd1391287",
    "modify": "bd80eff30dcfe0121e9293fcd4dc4b3e28bcb2c783105e7f21ad2f58f7727851",
}


def resolve(key):
    module_name, _, name = key.partition(":")
    target = module_name if not name else f"{module_name}.{name}"
    try:
        module = importlib.import_module(module_name)
        if not name:
            return module
        if hasattr(module, name):
            return getattr(module, name)
        if hasattr(module, "__path__"):
            return importlib.import_module(target)
    except ModuleNotFoundError as exc:
        # A transitive dependency failure is a broken probe, not an absent export.
        if exc.name != target and not target.startswith(f"{exc.name}."):
            raise
    return ABSENT


def describe(obj):
    if obj is ABSENT:
        return None
    if inspect.ismodule(obj):
        return {"module": obj.__name__}
    result = {"type": f"{type(obj).__module__}.{type(obj).__qualname__}"}
    if inspect.isclass(obj):
        result["class"] = obj.__qualname__
        if obj.__module__.split(".")[0] in {"pyrogram", "telethon", "httpx2"}:
            result["native_module"] = obj.__module__
    if callable(obj):
        result["async"] = inspect.iscoroutinefunction(obj)
        try:
            sig = inspect.signature(obj)
        except (TypeError, ValueError):
            return result
        params = [p.replace(annotation=p.empty) for p in sig.parameters.values()]
        result["signature"] = str(
            sig.replace(parameters=params, return_annotation=sig.empty)
        )
    return result


async def shares_dispatch_lock(command, bot, pyro):
    from pagermaid.static import read_context

    lock = resolve("pagermaid.listener:_lock")
    if lock is ABSENT:
        return None
    key = (42, 1)
    observed = []

    def record_edit(text):
        observed.append((text, read_context.get(key), lock.locked()))

    message = SimpleNamespace(
        chat=SimpleNamespace(id=key[0]),
        chat_id=key[0],
        id=key[1],
        is_group=True,
        via_bot_id=None,
        forward=None,
        matches=[],
        pattern_match=None,
        edit=AsyncMock(side_effect=record_edit),
        continue_propagation=Mock(),
    )
    with patch.object(lock, "acquire", wraps=lock.acquire) as acquire:
        raw = command.get_handler()
        if pyro:
            await raw(bot, message)
        else:
            await raw(message)
    return (
        acquire.await_count > 0
        and key not in read_context
        and observed == [("Please specify a command.", True, False)]
    )


async def run(backend, request):
    targets = request["targets"]
    samples = {"1A2B": GAME_SHA256[backend]}
    if backend == "modify":
        samples["hyperlink"] = HYPERLINK_SHA256
    if not Path.cwd().name.startswith("pagermaid-legacy-"):
        raise ValueError("Use check.py to stage an isolated deployment")
    for name, digest in samples.items():
        if (
            hashlib.sha256(Path("plugins", name + ".py").read_bytes()).hexdigest()
            != digest
        ):
            raise ValueError(f"The source of {name} differs from the reviewed callback")
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "compat"))
    from system_libraries import native_library_fixture

    library = native_library_fixture(backend)
    sys.path.insert(0, str(Path.cwd()))
    blocked = []

    def offline(event, args):
        if event in {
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
            "subprocess.Popen",
        }:
            blocked.append(event)
            raise RuntimeError(f"Unexpected external I/O: {event}")

    sys.addaudithook(offline)
    pyro = backend == "pyro"
    sys.modules["telethon" if pyro else "pyrogram"] = None
    with library:
        sdk = importlib.import_module("pyrogram" if pyro else "telethon")
    native = sdk.Client if pyro else sdk.TelegramClient

    # Let pyromod patch the real class. Supply only registration bookkeeping in
    # place of the SDK constructor, which would otherwise initialize session storage.
    def inert_init(self, *args, **kwargs):
        if pyro:
            self.dispatcher = SimpleNamespace(add_handler=Mock())
        else:
            self._event_builders = []

    native.__init__ = inert_init
    from pagermaid import modules, services, version
    from pagermaid.enums import Client, Message

    message_type = sdk.types.Message if pyro else sdk.tl.patched.Message
    if not issubclass(Client, native) or not issubclass(Message, message_type):
        raise TypeError("Plugin enum types must subclass the native SDK types")
    if bool(version.pgm_pyrogram) != pyro or not isinstance(services.bot, native):
        raise AssertionError("Wrong native SDK for the deployment")
    if sorted(modules.plugin_list) != sorted(samples):
        raise AssertionError(f"Unexpected plugins in fixture: {modules.plugin_list}")
    extension = importlib.import_module("plugins.1A2B")
    msg = SimpleNamespace(chat_id=42, chat=SimpleNamespace(id=42), edit=AsyncMock())
    handler = extension.play_game_1a2b.handler
    for msg.arguments in ("start", "start", "stop"):
        if pyro:
            await handler(services.bot, msg)
        else:
            await handler(msg)
    replies = [entry.args[0] for entry in msg.edit.await_args_list]
    if (
        replies != ["Game started.", "Game already started.", "Game stopped."]
        or extension.games
    ):
        raise AssertionError(f"Unexpected 1A2B result: {replies}")
    result = {"sdk_version": sdk.__version__, "1A2B": replies}
    if not pyro:
        from pagermaid.config import Config

        archived = importlib.import_module("plugins.hyperlink")
        msg.arguments = "urn:example:legacy"
        msg.edit.reset_mock()
        await archived.hyperlink.handler(msg)
        expected = [
            call("正在生成 . . ."),
            call("[" + "\u3164" * 7 + "](urn:example:legacy)", link_preview=False),
        ]
        if msg.edit.await_args_list != expected:
            raise AssertionError(
                f"Unexpected archived hyperlink result: {msg.edit.await_args_list}"
            )
        result["hyperlink"] = [item.args[0] for item in expected]
        config = resolve("pagermaid:config")
        try:
            result["config_mapping"] = config["git_source"] == Config.GIT_SOURCE
        except (TypeError, KeyError):
            result["config_mapping"] = False
    result["dispatch_lock"] = await shares_dispatch_lock(
        extension.play_game_1a2b, services.bot, pyro
    )
    result["exports"] = {key: describe(resolve(key)) for key in targets}
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from decorator_audit import prepare_contract

    result["decorator_api"] = prepare_contract(
        backend,
        extension.play_game_1a2b,
        result["exports"],
        resolve,
        request["decorator_origins"],
    )
    if blocked or list(Path("data").glob("*.session*")):
        raise AssertionError(f"Unexpected external I/O or session file: {blocked}")
    digest = hashlib.sha256()
    for package in ("pagermaid", "pyromod"):
        for path in sorted(Path(package).rglob("*.py"), key=lambda p: p.as_posix()):
            digest.update(
                path.as_posix().encode()
                + b"\0"
                + hashlib.sha256(path.read_bytes()).digest()
            )
    result["python_tree_sha256"] = digest.hexdigest()
    return result


if __name__ == "__main__":
    result = asyncio.run(run(sys.argv[1], json.load(sys.stdin)))
    Path("report.json").write_text(json.dumps(result), encoding="utf-8")
