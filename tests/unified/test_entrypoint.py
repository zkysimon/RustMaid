"""Start the unified release twice with local HTTP, two plugin APIs and one test account."""

import asyncio
import atexit
import importlib
import json
import os
import runpy
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest.mock import AsyncMock, patch

ROOT = Path(__file__).resolve().parents[2]


def install_network_fixture():
    sys.path.insert(0, str(Path.cwd()))

    def local_only(event, args):
        if event in {"socket.connect", "socket.bind"}:
            address = args[1]
            if isinstance(address, tuple) and address[0] not in {"127.0.0.1", "::1"}:
                raise AssertionError(f"Unexpected network access during test: {event}")
        if event == "socket.getaddrinfo" and args[0] not in {
            "127.0.0.1",
            "::1",
            "localhost",
            None,
        }:
            raise AssertionError("Unexpected external DNS lookup")

    sys.addaudithook(local_only)
    from pagermaid import _runtime_backend, modules
    from pagermaid.services import bot
    from pagermaid.version import pgm_version
    from pagermaid.web import _client, web
    from pyrogram.types import User

    user = User(client=bot, id=123, first_name="Offline", is_self=True, is_bot=False)
    import httpx2

    original_start = web.start
    checks = []

    async def visit():
        try:
            listener = web.web_server.servers[0].sockets[0]
            port = listener.getsockname()[1]
            async with httpx2.AsyncClient(
                base_url=f"http://127.0.0.1:{port}", trust_env=False
            ) as http:
                page = await http.get("/login")
                assert page.status_code == 200 and "PagerMaid" in page.text
                api = "/pagermaid/api"
                denied = await http.get(api + "/status")
                assert denied.status_code == 400
                login = await http.post(
                    api + "/login", json={"password": os.environ["WEB_SECRET_KEY"]}
                )
                assert login.status_code == 200 and login.json()["status"] == 0
                status = await http.get(api + "/status")
                assert (
                    status.status_code == 200
                    and status.json()["version"] == pgm_version
                )
                checks.append(
                    "login page, access control, login cookie, authenticated status"
                )
        finally:
            web.stop()

    async def start():
        await original_start()
        requests.append(asyncio.create_task(visit()))

    requests = []
    from pagermaid_compat import connection_health

    async def offline_connection(primary, stop, settings, restart):
        await stop.wait()

    patches = ExitStack()
    patches.enter_context(patch.object(connection_health, "monitor", offline_connection))
    patches.enter_context(patch.object(web, "start", start))
    patches.enter_context(
        patch.object(_client, "connect", AsyncMock(return_value=True))
    )
    patches.enter_context(
        patch.object(_client, "fetch_user", AsyncMock(return_value=user))
    )
    patches.enter_context(
        patch.object(_runtime_backend, "current_user", AsyncMock(return_value=user))
    )

    def finish():
        missing = [
            name
            for name in modules.module_list
            if "pagermaid.modules." + name not in sys.modules
        ]
        assert not missing, f"Standalone release failed to load built-ins: {missing}"
        # A lookup of an invalid peer username must not erase the logged-in account.
        from pagermaid.modules import sentry

        peer_error = sentry.UsernameInvalid()
        with patch.object(sentry.SessionFileManager, "safe_remove_session") as remove:
            sentry.sentry_before_send(
                {}, {"exc_info": (type(peer_error), peer_error, None)}
            )
            remove.assert_not_called()
        for task in requests:
            task.result()
        assert len(checks) == 1, "HTTP checks did not finish"
        print("PASS", checks[0], "and application shutdown")
        patches.close()

    return finish


def probe_web(import_entrypoint=False):
    finish = install_network_fixture()
    if import_entrypoint:
        importlib.import_module("pagermaid.__main__")
    else:
        runpy.run_module("pagermaid", run_name="__main__")
    finish()


def install_launcher_fixture():
    finish = install_network_fixture()

    def record():
        finish()
        Path("data/native-launch.ok").write_text(str(os.getpid()), encoding="ascii")

    atexit.register(record)


def run_python(release, env, *args):
    return subprocess.run(
        [sys.executable, "-B", *args],
        cwd=release,
        env=env,
        check=False,
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=45,
    )


class ReleaseTests(unittest.TestCase):
    def test_one_release_restarts_with_both_plugin_types(self):
        project = "PagerMaid"
        with tempfile.TemporaryDirectory() as folder:
            checkout = ROOT / "build" / project
            self.assertTrue(checkout.is_dir(), "Run python build.py first")
            release = Path(folder) / project
            # Copy only project files, even when the developer has used the release.
            files = json.loads((checkout / ".pagermaid-build.json").read_text("utf-8"))[
                "files"
            ]
            for name in (*files, ".pagermaid-build.json"):
                target = release / name
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(checkout / name, target)
            system = {
                "PATH",
                "PATHEXT",
                "SYSTEMROOT",
                "WINDIR",
                "COMSPEC",
                "SYSTEMDRIVE",
                "NUMBER_OF_PROCESSORS",
                "PROCESSOR_ARCHITECTURE",
                "LANG",
                "LC_ALL",
            }
            env = {k: v for k, v in os.environ.items() if k.upper() in system}
            # Even a broken launcher that skips the test transport can only
            # reach this reserved, non-listening loopback socket.
            sink = socket.socket()
            self.addCleanup(sink.close)
            sink.bind(("127.0.0.1", 0))
            env.update(
                PYTHONUTF8="1",
                PYTHONDONTWRITEBYTECODE="1",
                PYTHONPATH="",
                HOME=str(release),
                USERPROFILE=str(release),
                TEMP=str(release),
                TMP=str(release),
                PGM_PROXY_ADDRESS="127.0.0.1",
                PGM_PROXY_PORT=str(sink.getsockname()[1]),
                API_ID="12345",
                API_HASH="00" * 16,
                STRING_SESSION="",
                PAGERMAID_PYTHON=sys.executable,
                WEB_LOGIN="true",
                WEB_ENABLE="true",
                WEB_HOST="127.0.0.1",
                WEB_PORT="0",
                WEB_SECRET_KEY=secrets.token_urlsafe(32),
                PGM_ALLOW_ANALYTIC="false",
                PGM_ERROR_REPORT="false",
                PGM_LANGUAGE="en",
            )
            launcher = (
                release / "bin" / ("pagermaid.exe" if os.name == "nt" else "pagermaid")
            )
            self.assertTrue(
                launcher.is_file(), "The native PagerMaid entrypoint is missing"
            )
            first = subprocess.run(
                [str(launcher)],
                cwd=release,
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                encoding="utf-8",
                errors="replace",
                timeout=45,
                check=False,
            )
            self.assertEqual(first.returncode, 1, first.stdout + first.stderr)
            self.assertEqual(
                (release / "data/config.yml").read_bytes(),
                (release / "config.gen.yml").read_bytes(),
            )
            # Use the old on-disk layout with an installed and a disabled plugin.
            (release / "data/config.yml").replace(release / "config.yml")
            plugins = release / "plugins"
            plugins.mkdir(exist_ok=True)
            for dialect, sdk in (
                ("pyro", "from pyrogram import Client"),
                ("modify", "from telethon import TelegramClient as Client"),
            ):
                (plugins / (dialect + "_fixture.py")).write_text(
                    sdk + "\nfrom pathlib import Path\n"
                    "from pagermaid.hook import Hook\n"
                    "@Hook.on_startup()\n"
                    "async def record(client: Client):\n"
                    "    assert isinstance(client, Client)\n"
                    f"    with Path('data/{dialect}-starts.txt').open('a', encoding='utf-8') as out:\n"
                    "        print(client.me.id, file=out)\n",
                    encoding="utf-8",
                )
            (plugins / "disabled.py.disabled").write_text(
                "from pathlib import Path\nPath('data/disabled-ran').touch()\n",
                encoding="utf-8",
            )
            # Configure the test transport before the native launcher's normal
            # entry point runs. An error in sitecustomize must terminate this
            # disposable process instead of allowing an actual login attempt.
            shim = Path(folder) / "startup-fixture"
            shim.mkdir()
            (shim / "sitecustomize.py").write_text(
                "import importlib.util, os, traceback\n"
                "try:\n"
                "    spec = importlib.util.spec_from_file_location('entry_probe', os.environ['ENTRY_PROBE'])\n"
                "    module = importlib.util.module_from_spec(spec)\n"
                "    spec.loader.exec_module(module)\n"
                "    module.install_launcher_fixture()\n"
                "except BaseException:\n"
                "    traceback.print_exc()\n"
                "    os._exit(86)\n",
                encoding="utf-8",
            )
            launched = subprocess.run(
                [str(launcher)],
                cwd=release,
                env=dict(
                    env, PYTHONPATH=str(shim), ENTRY_PROBE=str(Path(__file__).resolve())
                ),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                encoding="utf-8",
                errors="replace",
                check=False,
                timeout=45,
            )
            self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
            self.assertTrue(
                (release / "data/native-launch.ok").is_file(),
                launched.stdout + launched.stderr,
            )
            self.assertIn("and application shutdown", launched.stdout)
            # The original Python import convention must also start the same app.
            probe = run_python(
                release, env, str(Path(__file__).resolve()), "--probe-import"
            )
            self.assertEqual(probe.returncode, 0, probe.stdout + probe.stderr)
            self.assertIn("and application shutdown", probe.stdout)
            self.assertFalse((release / "config.yml").exists())
            self.assertTrue((release / "data/config.yml").is_file())
            self.assertFalse((release / "data/disabled-ran").exists())
            for dialect in ("pyro", "modify"):
                self.assertEqual(
                    (release / f"data/{dialect}-starts.txt")
                    .read_text("utf-8")
                    .splitlines(),
                    ["123", "123"],
                )


if __name__ == "__main__":
    if sys.argv[1:] in (["--probe"], ["--probe-import"]):
        probe_web(import_entrypoint=sys.argv[1] == "--probe-import")
    else:
        unittest.main()
