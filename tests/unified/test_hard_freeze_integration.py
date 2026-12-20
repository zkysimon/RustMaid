"""A blocking installed plugin freezes the real application; the next boot must answer."""

import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def install_fixture():
    # Called only from the disposable release's sitecustomize.py.
    import asyncio
    import threading

    cwd = Path.cwd()
    assert (cwd / "test-only-freeze-fixture").is_file()
    attempts = cwd / "data/test-attempts"
    if attempts.exists() and len(attempts.read_bytes()) >= 2:
        raise RuntimeError("Stopping a repeated synthetic restart")
    with attempts.open("ab") as file:
        file.write(b".")

    def offline(event, args):
        # WinLoop implements its wakeup socket pair over loopback.
        if event == "socket.connect":
            address = args[1]
            if isinstance(address, tuple) and address[0] in {"127.0.0.1", "::1"}:
                return
        if event == "socket.getaddrinfo" and args[0] in (
            "localhost",
            "127.0.0.1",
            "::1",
        ):
            return
        if event in {
            "socket.connect",
            "socket.sendto",
            "socket.sendmsg",
            "socket.getaddrinfo",
        }:
            raise AssertionError(f"Unexpected external network operation: {event}")

    sys.addaudithook(offline)
    sys.path[:0] = [str(cwd), str(HERE)]
    from offline import DATE, OWNER, PEER, Telegram
    from pagermaid import _runtime_backend as backend
    from pagermaid.services import bot, sqlite
    from pagermaid.web import web
    from pagermaid_compat import watchdog
    from pyrogram import raw

    # Prevent a faulty test implementation leaving an unattended process.
    limit = threading.Timer(40, os._exit, args=(86,))
    limit.daemon = True
    limit.start()
    server = Telegram()
    bot.invoke = server.invoke
    bot.workers = 1
    bot.skip_updates = True
    original_run = backend.run

    async def login(primary):
        await primary.storage.open()
        await primary.storage.dc_id(2)
        await primary.storage.api_id(12345)
        await primary.storage.test_mode(False)
        await primary.storage.user_id(OWNER)
        await primary.storage.auth_key(bytes(range(256)))
        await primary.storage.is_bot(False)
        await primary.storage.save()
        primary.is_connected = True
        await primary.dispatcher.start()

    async def close(primary):
        await primary.dispatcher.stop()
        await primary.storage.close()
        primary.is_connected = False

    backend.close = close

    async def send(text):
        update = server.message(42, text, OWNER, raw.types.PeerUser(user_id=PEER))
        await bot.handle_updates(server.envelope([update], DATE))

    async def input_stream():
        from pagermaid import modules

        history = watchdog.restart_history(cwd)
        with Path("data/test-boots.jsonl").open("a", encoding="utf-8") as out:
            print(json.dumps([os.getpid(), modules.plugin_list.copy()]), file=out)
        if not history:
            assert "blocking_plugin" in modules.plugin_list
            sqlite["watchdog-test-state"] = "preserved"
            await send(",freeze_fixture")
            # This event-loop timer cannot recover a truly blocked callback.
            await asyncio.sleep(20)
            raise AssertionError("Expected recovery from the plugin's hard freeze")
        assert len(history) == 1 and history[0]["plugin"] == "blocking_plugin", (
            history,
            Path("data/test-entered").read_text("utf-8")
            if Path("data/test-entered").is_file()
            else "handler never entered",
        )
        assert (
            "blocking_plugin" not in modules.plugin_list
            and "survivor" in modules.plugin_list
        )
        assert (
            Path("data/test-entered").is_file()
            and sqlite["watchdog-test-state"] == "preserved"
        )
        from pagermaid_compat.health import snapshot

        assert "blocking_plugin" in snapshot()["watchdog"]["quarantined"]
        await send("-after_fixture")

        async def reply():
            while not server.sent:
                await asyncio.sleep(0.01)
            return server.sent[0].message

        text = await asyncio.wait_for(reply(), 3)
        assert text == "after restart: preserved", text
        Path("data/test-done.json").write_text(
            json.dumps(
                {
                    "reply": text,
                    "reason": history[0]["reason"],
                    "culprit": history[0]["plugin"],
                }
            ),
            encoding="utf-8",
        )

    def launch(primary, main):
        namespace = main.cr_frame.f_globals
        normal_idle = namespace["idle"]

        async def idle(stop):
            async def exercise():
                try:
                    await input_stream()
                finally:
                    web.stop()

            sending = asyncio.create_task(exercise())
            await normal_idle(stop)
            await sending

        namespace["start_client"] = login
        namespace["idle"] = idle
        return original_run(primary, main)

    backend.run = launch


class HardFreezeIntegration(unittest.TestCase):
    def test_real_plugin_is_quarantined_and_next_command_replies(self):
        import yaml

        built = ROOT / "build/PagerMaid"
        manifest = json.loads((built / ".pagermaid-build.json").read_text("utf-8"))
        with tempfile.TemporaryDirectory(prefix="pagermaid-freeze-e2e-") as scratch:
            root = Path(scratch) / "instance"
            for name in (*manifest["files"], ".pagermaid-build.json"):
                target = root / name
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(built / name, target)
            plugins = root / "plugins"
            plugins.mkdir()
            (plugins / "blocking_plugin.py").write_text(
                "import time\nfrom pathlib import Path\nfrom pagermaid.listener import listener\n"
                "@listener(command='freeze_fixture')\nasync def freeze(message):\n"
                "    from pagermaid_compat import watchdog\n"
                "    Path('data/test-entered').write_text(watchdog.snapshot()['plugin'], encoding='utf-8')\n"
                "    time.sleep(18)\n",
                encoding="utf-8",
            )
            (plugins / "survivor.py").write_text(
                "from telethon import TelegramClient\nfrom pagermaid.listener import listener\n"
                "from pagermaid.services import sqlite\n@listener(command='after_fixture')\n"
                "async def respond(context):\n"
                "    await context.edit('after restart: '+sqlite['watchdog-test-state'])\n",
                encoding="utf-8",
            )
            data = root / "data"
            data.mkdir()
            config = yaml.safe_load((root / "config.gen.yml").read_text("utf-8"))
            config["health"] = {"watchdog_timeout": 3, "probe_interval": 0}
            (data / "config.yml").write_text(yaml.safe_dump(config), encoding="utf-8")
            (root / "test-only-freeze-fixture").touch()
            shim = Path(scratch) / "fixture"
            shim.mkdir()
            (shim / "sitecustomize.py").write_text(
                "import importlib.util,os,traceback\ntry:\n"
                "    s=importlib.util.spec_from_file_location('freeze_test',os.environ['PM_TEST_DRIVER'])\n"
                "    m=importlib.util.module_from_spec(s);s.loader.exec_module(m);m.install_fixture()\n"
                "except BaseException:\n    traceback.print_exc();os._exit(87)\n",
                encoding="utf-8",
            )
            system = {
                "PATH",
                "PATHEXT",
                "SYSTEMROOT",
                "WINDIR",
                "COMSPEC",
                "SYSTEMDRIVE",
                "TEMP",
                "TMP",
                "NUMBER_OF_PROCESSORS",
                "PROCESSOR_ARCHITECTURE",
                "LANG",
                "LC_ALL",
            }
            env = {k: v for k, v in os.environ.items() if k.upper() in system}
            with socket.socket() as sink:
                sink.bind(("127.0.0.1", 0))
                env.update(
                    PYTHONPATH=str(shim),
                    PYTHONUTF8="1",
                    PYTHONDONTWRITEBYTECODE="1",
                    PM_TEST_DRIVER=str(Path(__file__).resolve()),
                    PAGERMAID_PYTHON=sys.executable,
                    HOME=str(root),
                    USERPROFILE=str(root),
                    API_ID="12345",
                    API_HASH="00" * 16,
                    WEB_ENABLE="false",
                    WEB_LOGIN="false",
                    PGM_LANGUAGE="en",
                    PGM_LOG="false",
                    PGM_ERROR_REPORT="false",
                    PGM_ALLOW_ANALYTIC="false",
                    PGM_PROXY_ADDRESS="127.0.0.1",
                    PGM_PROXY_PORT=str(sink.getsockname()[1]),
                )
                launcher = (
                    root / "bin" / ("pagermaid.exe" if os.name == "nt" else "pagermaid")
                )
                with subprocess.Popen(
                    [str(launcher)],
                    cwd=root,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                ) as child:
                    try:
                        output, _ = child.communicate(timeout=50)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        raise
            self.assertTrue(
                (data / "test-done.json").is_file(),
                output.decode("utf-8", "replace")[-4000:],
            )
            self.assertEqual(
                json.loads((data / "test-done.json").read_text("utf-8")),
                {
                    "reply": "after restart: preserved",
                    "reason": "event_loop_stalled",
                    "culprit": "blocking_plugin",
                },
            )
            boots = [
                json.loads(row)
                for row in (data / "test-boots.jsonl").read_text("utf-8").splitlines()
            ]
            self.assertEqual(len(boots), 2)
            self.assertIn("blocking_plugin", boots[0][1])
            self.assertNotIn("blocking_plugin", boots[1][1])
            self.assertEqual(len(list(data.glob("*.session"))), 1)
            print(
                "Hard freeze in installed plugin -> automatic handover -> healthy plugin replied; two boots, one account store."
            )
