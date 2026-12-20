"""Worker for compare.py. Its cwd must be the disposable deployment."""

import asyncio
import importlib
import inspect
import json
import os
import subprocess
import sys
import traceback
from contextlib import ExitStack
from http.cookies import SimpleCookie
from pathlib import Path
from unittest.mock import patch

BUILTINS = {
    "account",
    "avoid",
    "backup",
    "clock",
    "help",
    "message",
    "mixpanel",
    "plugin",
    "prune",
    "reload",
    "sentry",
    "status",
    "sudo",
    "system",
    "update",
}


def plugin_api(backend):
    exports = {
        "pagermaid.listener": ["listener"],
        "pagermaid.services": ["get"],
        "pagermaid.inject": ["inject"],
        "pagermaid.hook": [
            "Hook.on_startup",
            "Hook.on_shutdown",
            "Hook.command_preprocessor",
            "Hook.command_postprocessor",
            "Hook.process_error",
            "Hook.load_success",
            "Hook.reload_preprocessor",
        ],
        "pagermaid.enums.command": [
            "CommandHandler",
            "CommandHandler.func",
            "CommandHandler.handler",
            "CommandHandler.get_handler",
            "CommandHandler.set_handler",
            "CommandHandler.sub_command",
        ],
        "pagermaid.group_manager": ["Permission", "enforce_permission"],
        "pagermaid.utils": [
            "lang",
            "alias_command",
            "Sub",
            "Sub.get_subs",
            "Sub.add_id",
            "Sub.del_id",
            "Sub.clear_subs",
            "Sub.check_id",
            "pip_install",
            "execute",
            "safe_remove",
            "package_install_command",
            "package_install_shell_command",
            "install_package",
            "SessionFileManager.get_session_file_path",
            "SessionFileManager.get_session_file_stem",
        ],
        "pagermaid.utils.bot_utils": [
            "log",
            "edit_delete",
            "upload_attachment",
            "attach_report",
            "attach_log",
        ],
        "pagermaid.utils.listener": [
            "get_permission_name",
            "sudo_filter",
            "from_self",
            "from_msg_get_sudo_uid",
            "check_manage_subs",
            "format_exc",
        ],
        "pagermaid.dependence": [
            "get_sudo_list",
            "status_sudo",
            "add_delete_message_job",
        ],
        "pagermaid.common.reload": ["load_all", "reload_all"],
        "pyromod.utils": ["patch", "patchable"],
        "pagermaid.enums": [
            "Message.delay_delete",
            "Message.safe_delete",
            "Client.get_dialogs_list",
        ],
    }
    if backend == "pyro":
        exports["pagermaid.listener"].append("raw_listener")
        exports["pyromod"] = ["require_mod_version"]
        exports["pyromod.utils.conversation"] = [
            "Conversation",
            "Conversation.get_response",
            "Conversation.ask",
            "Conversation.cancel",
        ]
        exports["pyrogram"] = [
            "Client.listen",
            "Client.ask",
            "Client.cancel_listener",
            "Client.cancel_all_listener",
            "Client.conversation",
            "Client.get_dialogs_list",
            "Client.read_chat_history",
        ]
        exports["pyrogram.types"] = [
            "Message.obtain_message",
            "Message.obtain_user",
            "Message.safe_delete",
            "Message.delay_delete",
            "Message.edit_text",
            "Chat.ask",
            "Chat.listen",
            "Chat.cancel_listener",
        ]
        exports["pagermaid.enums"].extend(
            [
                "Client.listen",
                "Client.ask",
                "Client.conversation",
                "Message.obtain_message",
            ]
        )
    else:
        exports["telethon"] = ["TelegramClient.get_dialogs_list"]
        exports["telethon.tl.patched"] = [
            "Message.obtain_message",
            "Message.delay_delete",
            "Message.safe_delete",
            "Message.edit",
        ]
    result = {}
    for module_name, names in exports.items():
        module = importlib.import_module(module_name)
        for name in names:
            obj = module
            for component in name.split("."):
                obj = getattr(obj, component)
            sig = inspect.signature(obj)
            # Annotation spelling/import location can change while the callable
            # remains compatible. Service injection is exercised by sample_plugin.
            params = [
                p.replace(annotation=inspect.Parameter.empty)
                for p in sig.parameters.values()
            ]
            result[f"{module_name}.{name}"] = {
                "signature": str(
                    sig.replace(
                        parameters=params, return_annotation=inspect.Signature.empty
                    )
                ),
                "async": inspect.iscoroutinefunction(obj),
            }
    return result


def openapi_operations(document):
    def resolve(value, seen=()):
        if isinstance(value, list):
            return [resolve(item, seen) for item in value]
        if not isinstance(value, dict):
            return value
        ref = value.get("$ref")
        if isinstance(ref, str) and ref.startswith("#/") and ref not in seen:
            target = document
            for key in ref[2:].split("/"):
                target = target[key]
            return resolve(
                {**target, **{k: v for k, v in value.items() if k != "$ref"}},
                (*seen, ref),
            )
        return {key: resolve(item, seen) for key, item in value.items()}

    operations = {}
    for path, methods in document["paths"].items():
        for method, operation in methods.items():
            if method not in {
                "get",
                "post",
                "put",
                "delete",
                "patch",
                "head",
                "options",
                "trace",
            }:
                continue
            key = f"{method.upper()} {path}"
            operations[key] = {
                field: resolve(operation[field])
                for field in ("parameters", "requestBody", "responses", "security")
                if field in operation
            }
    return operations


async def web_contract():
    import httpx2

    from pagermaid.web import web

    web.init_web()
    operations = openapi_operations(web.app.openapi())
    alias = "/pagermaid/api/command_alias"
    login = "/pagermaid/api/login"
    transport = httpx2.ASGITransport(app=web.app)
    result = {}
    async with httpx2.AsyncClient(
        transport=transport, base_url="http://probe.test"
    ) as session:
        root = await session.get("/", follow_redirects=False)
        result["root"] = [root.status_code, root.headers.get("location")]
        for path in ("/login", "/admin"):
            page = await session.get(path)
            page.raise_for_status()
            content_type = page.headers.get("content-type", "").partition(";")[0]
            if content_type != "text/html" or "<html" not in page.text.lower():
                raise AssertionError(f"Expected an HTML page at {path}")
            result[path] = [page.status_code, content_type]
        anonymous = await session.get(alias)
        if anonymous.status_code < 400:
            raise AssertionError(
                "Protected alias endpoint accepted an anonymous request"
            )
        result["anonymous"] = [anonymous.status_code, anonymous.json()]
        denied = await session.post(login, json={"password": "incorrect-test-password"})
        if denied.json().get("status") == 0 or session.cookies.get("token_ck"):
            raise AssertionError("Unexpected success for incorrect local password")
        result["incorrect_login"] = [denied.status_code, denied.json()]

        authorized = await session.post(
            login, json={"password": os.environ["WEB_SECRET_KEY"]}
        )
        authorized.raise_for_status()
        payload = authorized.json()
        issued = payload["data"].pop("token", None)
        if (
            not issued
            or payload["status"] != 0
            or authorized.cookies.get("token_ck") != issued
        ):
            raise AssertionError("Login did not issue the expected token and cookie")
        cookie = SimpleCookie(authorized.headers["set-cookie"])["token_ck"]
        result["login"] = {
            "status": authorized.status_code,
            "body": payload,
            "cookie": {
                k: cookie[k] for k in ("path", "secure", "httponly", "samesite")
            },
            "has_expiry": bool(cookie["expires"] or cookie["max-age"]),
        }

        via_cookie = await session.get(alias)
        session.cookies.clear()
        via_header = await session.get(alias, headers={"token": issued})
        for channel, response in (("cookie", via_cookie), ("header", via_header)):
            response.raise_for_status()
            data = response.json()
            if (
                data["status"] != 0
                or {"command": "compat_echo", "alias": "compat_alias"}
                not in data["data"]["items"]
            ):
                raise AssertionError(f"Authenticated alias read failed using {channel}")
            result[channel] = [response.status_code, data]
    return operations, result


async def collect(backend, registered):
    from dispatch import Registrations, dispatch_cases

    from pagermaid import modules, services, version
    from pagermaid.common.reload import load_all
    from pagermaid.config import Config
    from pagermaid.static import all_permissions, help_messages

    if bool(version.pgm_pyrogram) != (backend == "pyro") or bool(
        version.pgm_telethon
    ) != (backend == "modify"):
        raise ValueError(f"Tree does not identify as {backend}")
    if (
        Config.ALLOW_ANALYTIC
        or Config.ERROR_REPORT
        or Config.WEB_ENABLE
        or Config.STRING_SESSION
    ):
        raise AssertionError("Offline fixture configuration was not applied")
    if (
        Config.API_ID != int(os.environ["API_ID"])
        or Config.API_HASH != os.environ["API_HASH"]
    ):
        raise AssertionError("Local test application credentials were not loaded")

    if backend == "pyro":
        from pyrogram import Client
        from pyrogram.types import User

        services.bot.me = User(
            client=services.bot, id=101, first_name="Probe", is_self=True
        )
    else:
        from telethon import TelegramClient as Client
        from telethon.tl.types import User

        services.bot.me = User(id=101, first_name="Probe", is_self=True)
    if not isinstance(services.bot, Client):
        raise TypeError("Expected the native Telegram SDK client")
    services.bot.PARENT_DIR = Path.cwd()
    services.sqlite["compat_calls"] = 0

    registry = Registrations(backend, services.bot, registered)
    with ExitStack() as stack:
        registry.watch(stack)
        await load_all()
        await asyncio.sleep(0)  # SDKs may queue registration on the current loop

    names = set(modules.module_list)
    missing = BUILTINS - names
    unloaded = {
        name for name in names if f"pagermaid.modules.{name}" not in sys.modules
    }
    if missing or unloaded:
        raise AssertionError(
            f"Missing built-ins: {sorted(missing)}; failed imports: {sorted(unloaded)}"
        )
    plugin = sys.modules.get("plugins.compat_example")
    if plugin is None or "compat_example" not in modules.plugin_list:
        raise AssertionError("Normal plugin discovery failed to load compat_example")
    if Path(plugin.__file__).resolve() != Path("plugins/compat_example.py").resolve():
        raise AssertionError("Plugin loaded from outside the fixture")
    lifecycle = list(plugin.trace)
    if lifecycle != [["loaded"], ["started"]]:
        raise AssertionError(f"Plugin did not finish its normal startup: {lifecycle}")
    native = await registry.native_contract()
    dispatch = await dispatch_cases(registry, plugin)
    operations, http = await web_contract()
    return {
        "modules": sorted(names),
        "plugins": sorted(modules.plugin_list),
        "api": plugin_api(backend),
        "listeners": registry.listeners,
        "native_handlers": native,
        "help": help_messages,
        "permissions": sorted(p.name for p in all_permissions),
        "startup": lifecycle,
        "dispatch": dispatch,
        "web_operations": operations,
        "web_responses": http,
    }


async def main(backend):
    here = Path(__file__).resolve().parent
    sample = Path("plugins/compat_example.py")
    if (
        not sample.is_file()
        or sample.read_bytes() != (here / "sample_plugin.py").read_bytes()
    ):
        raise RuntimeError("Use compare.py to create the isolated working directory")
    blocked = []
    network = {
        "socket.connect",
        "socket.bind",
        "socket.sendto",
        "socket.sendmsg",
        "socket.getaddrinfo",
        "socket.gethostbyname",
        "socket.gethostbyaddr",
    }

    def offline(event, args):
        if event in network or event in {
            "os.system",
            "os.exec",
            "os.posix_spawn",
            "subprocess.Popen",
        }:
            blocked.append(event)
            raise RuntimeError(f"Offline probe blocked {event}")

    # Upstream Sentry reads the Git commit at import time. Supply metadata for
    # our disposable release tree; no repository, remote or shell is needed.
    real_run = subprocess.run

    def fixture_run(args, *positional, **kwargs):
        if args == "git rev-parse HEAD" or args == ["git", "rev-parse", "HEAD"]:
            value = "0" * 40 + "\n"
            output = (
                value
                if kwargs.get("text") or kwargs.get("encoding")
                else value.encode()
            )
            return subprocess.CompletedProcess(args, 0, stdout=output)
        return real_run(args, *positional, **kwargs)

    sys.path.insert(0, str(here))
    from system_libraries import native_library_fixture

    with ExitStack() as fixtures:
        fixtures.enter_context(native_library_fixture(backend))
        sys.addaudithook(offline)
        sys.path[:0] = [str(Path.cwd()), str(Path.cwd() / "plugins"), str(here)]
        fixtures.enter_context(patch.object(subprocess, "run", fixture_run))
        # urllib3 probes IPv6 with a real bind during import if IPv6 is available.
        fixtures.enter_context(patch("socket.has_ipv6", False))
        try:
            import sentry_sdk
        except ImportError:
            pass  # The real loader will report a missing Sentry dependency.
        else:
            # Even init() with no DSN can launch host/integration discovery.
            fixtures.enter_context(patch.object(sentry_sdk, "init", return_value=None))

        from legacy_api import inventory, sdk_method_plan

        registered = {}
        try:
            result = await collect(backend, registered)
        except (Exception, SystemExit):  # noqa: BLE001 -- record arbitrary application failures
            # Still resolve old symbols when a broken import/handler prevents
            # a behavior check from completing. The command exits nonzero.
            result = {"probe_failure": traceback.format_exc()}
        plan = json.loads(Path("comparison.json").read_text(encoding="utf-8"))
        result["legacy_api"] = inventory(plan, registered)
        if "sdk_roots" in plan:
            result["sdk_surface"] = inventory(
                sdk_method_plan(plan["sdk_roots"]), registered
            )
    if blocked:
        result["probe_failure"] = (
            result.get("probe_failure", "") + f"Offline fixture blocked: {blocked}"
        )
    Path("snapshot.json").write_text(
        json.dumps(result, ensure_ascii=False), encoding="utf-8"
    )


if __name__ == "__main__":
    asyncio.run(main(sys.argv[1]))
