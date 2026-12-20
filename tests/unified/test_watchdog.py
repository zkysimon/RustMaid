"""Exercise actual process replacement against a disposable, offline account fixture."""

# The synthetic login, callback and shutdown intentionally block their event loop.
# ruff: noqa: ASYNC251

import asyncio
import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from pagermaid_compat import watchdog

ROOT = Path(__file__).resolve().parents[2]
PLUGIN = "示例_stall"
SECRET = "synthetic-message.Do-Not-Record!"
ARGS = ["space & data", 'quote"inside', "ends in slash\\"]
TIMEOUT = 0.5


def _lock_account(root):
    """Hold the one-login lock until process termination, including at hard freeze."""
    file = (root / "account.lock").open("a+b")
    if os.name == "nt":
        import msvcrt

        file.seek(0)
        msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl

        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    # Simulate an SDK transport or session lock without PEP 446 protections.
    # A safe replacement still releases it before the next login.
    os.set_inheritable(file.fileno(), True)
    return file


def _hold_gil():
    # PyDLL deliberately retains the GIL across a blocking foreign call.
    if os.name == "nt":
        ctypes.PyDLL("kernel32").Sleep(ctypes.c_uint32(8000))
    else:
        ctypes.PyDLL(None).sleep(ctypes.c_uint(8))


def _put(root, name, value=""):
    pending = root / (name + ".pending")
    pending.write_text(value, encoding="utf-8")
    pending.replace(root / name)


async def _wait(root, name):
    # Also bound the lifetime of a Windows successor after the original exited.
    deadline = time.monotonic() + 12
    while not (root / name).exists():
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Missing fixture input {name}")
        await asyncio.sleep(0.02)
    return (root / name).read_text(encoding="utf-8")


def _executor_activity():
    # Busy worker threads must neither prove loop progress nor overwrite the
    # identity of a callback that is executing on the loop.
    while True:
        watchdog.pulse()
        watchdog.set_active_plugin("")
        time.sleep(TIMEOUT / 8)


async def _shutdown_fixture(root, mode):
    if mode != "shutdown-clean":
        watchdog.arm(0.12, root)
    started = asyncio.Event()

    async def outstanding():
        try:
            started.set()
            await asyncio.sleep(60)
        finally:
            # asyncio.run() has received the main coroutine result. It is now
            # cancelling and draining remaining tasks, outside the service body.
            _put(root, "cleanup-entered")
            if mode == "shutdown-hung":
                _hold_gil()
            elif mode == "shutdown-zero":
                time.sleep(0.65)
            else:
                await asyncio.sleep(0.02)

    task = asyncio.create_task(outstanding())
    await started.wait()
    watchdog.begin_shutdown(0.35)
    if mode == "shutdown-zero":
        watchdog.begin_shutdown(0)
        watchdog.begin_shutdown(0.05)  # Zero disables it throughout this shutdown.
    else:
        # A repeated finally cannot extend the first deadline.
        watchdog.begin_shutdown(60)
    watchdog.disarm()  # App cleanup independently disarms the restart watchdog.
    watchdog.arm(0.01, root)  # A late authorization cannot rearm it during shutdown.
    assert not watchdog.snapshot()["armed"] and not watchdog.restart(SECRET)
    return task


async def _service(root, mode):
    assert sys.argv[1:] == ARGS
    assert sys.executable == os.environ["PAGERMAID_PYTHON"]
    if os.environ.get("CHECK_FLAGS"):
        assert sys._xoptions["watchdog_fixture"] == "space value"
    plugin = root / "plugins" / (PLUGIN + ".py")
    quarantined = watchdog.blocked_plugin(PLUGIN, plugin)
    rows = watchdog.restart_history(root)
    with (root / "boots.jsonl").open("a", encoding="utf-8") as file:
        print(json.dumps([os.getpid(), time.monotonic()]), file=file)
    if mode.startswith("shutdown-"):
        return await _shutdown_fixture(root, mode)
    if mode == "healthy":
        # A console waiting on stdin and deliberate disable are legitimate.
        time.sleep(2 * TIMEOUT)
        watchdog.arm(0, root)
        time.sleep(2 * TIMEOUT)
        assert not watchdog.snapshot()["armed"]
        watchdog.arm(TIMEOUT, root)
        start = watchdog.snapshot()["last_progress"]
        await asyncio.sleep(3 * TIMEOUT)
        assert watchdog.snapshot()["last_progress"] > start
        if os.name != "nt":

            def stop(signum, frame):
                watchdog.disarm()
                _put(root, "stop")

            signal.signal(signal.SIGTERM, stop)
        _put(root, "ready")
        await _wait(root, "stop")
        watchdog.disarm()
        assert not watchdog.restart("telegram_dispatch_workers_stalled")
        time.sleep(2 * TIMEOUT)
        assert not watchdog.snapshot()["armed"] and not watchdog.restart_history(root)
        _put(root, "done", "clean shutdown")
        return

    if mode == "sdk" and len(rows) < 2:
        watchdog.arm(0, root)
        assert not watchdog.snapshot()["armed"]
        sys.argv[1:] = [SECRET]  # A later plugin mutation is not the launch command.
        watchdog.restart("telegram_dispatch_workers_stalled" if rows else SECRET)
        await asyncio.sleep(8)
        raise AssertionError("explicit recovery did not replace the process")
    if mode in ("sleep", "gil", "busy") and not rows:
        watchdog.arm(TIMEOUT, root)
        watchdog.set_active_plugin("plugins." + PLUGIN)
        assert watchdog.snapshot()["plugin"] == PLUGIN
        # Real plugins can change the CWD. The saved deployment root and argv
        # must still select our isolated package, including every quoted argument.
        os.chdir(root / "changed cwd")
        if mode == "gil":
            _hold_gil()
        elif mode == "busy":
            for _ in range(80):
                watchdog.set_active_plugin(PLUGIN)
                time.sleep(TIMEOUT / 5)
                watchdog.set_active_plugin("")
        else:
            threading.Thread(target=_executor_activity, daemon=True).start()
            time.sleep(8)
        raise AssertionError("stalled process returned to its old callback")

    if mode == "sdk":
        assert not quarantined and len(rows) == 2
        assert [row["backoff_seconds"] for row in rows] == [0, 2]
        assert [row["reason"] for row in rows] == [
            "sdk_stalled",
            "telegram_dispatch_workers_stalled",
        ]
        assert not any(row["plugin"] for row in rows)
    elif mode == "busy":
        assert len(rows) == 1 and rows[0]["reason"] == "event_loop_stalled"
        assert not quarantined and not rows[0]["plugin"]
    else:
        assert quarantined and len(rows) == 1
        assert rows[0]["reason"] == "event_loop_stalled" and rows[0]["plugin"] == PLUGIN
        assert rows[0]["stalled_ms"] >= TIMEOUT * 1000
        assert not watchdog.blocked_plugin(PLUGIN, root / "core" / plugin.name)
        with patch.object(time, "time", return_value=rows[0]["time"] + 901):
            assert not watchdog.blocked_plugin(PLUGIN, plugin)
        # Same-size fix, including when a filesystem's mtime resolution is low.
        plugin.write_text("a = 2\n", encoding="utf-8")
        assert not watchdog.blocked_plugin(PLUGIN, plugin)
    await watchdog.start(TIMEOUT, cwd=root)
    assert watchdog.snapshot()["last_restart"] == rows[-1]
    _put(root, "ready")
    work = await _wait(root, "job")
    _put(root, "done", work.upper())
    watchdog.disarm()


def run_fixture():
    root = Path.cwd()
    # Accidental test setup changes must never open a real account.
    mode = (root / "synthetic-mode").read_text(encoding="utf-8")
    try:
        with _lock_account(root):
            asyncio.run(_service(root, mode))
            if mode.startswith("shutdown-"):
                watchdog.finish_shutdown()
                if mode == "shutdown-hung":
                    raise AssertionError("the stuck outer runner returned")
                time.sleep(0.6)  # Cancellation really stopped the native timer.
                _put(root, "done", "normal runner return")
        print("fixture exited", flush=True)
    except BaseException:
        import traceback

        _put(root, "failed", traceback.format_exc())
        raise


class RecoveryTests(unittest.TestCase):
    def _wait_for(self, root, target):
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            if (root / "failed").exists():
                self.fail((root / "failed").read_text(encoding="utf-8"))
            if (root / target).exists():
                return
            time.sleep(0.03)
        self.fail(f"Timed out waiting for synthetic service marker {target}")

    def _case(self, mode, *, launcher=None, suspend=False):
        with tempfile.TemporaryDirectory(prefix="PagerMaid watchdog & ") as folder:
            root = Path(folder).resolve()
            (root / "plugins").mkdir()
            (root / "plugins" / (PLUGIN + ".py")).write_text(
                "a = 1\n", encoding="utf-8"
            )
            (root / "changed cwd").mkdir()
            (root / "core").mkdir()
            (root / "core" / (PLUGIN + ".py")).write_text("a = 1\n", encoding="utf-8")
            package = root / "pagermaid"
            package.mkdir()
            (package / "__init__.py").touch()
            (package / "__main__.py").write_text(
                "from tests.unified.test_watchdog import run_fixture\nrun_fixture()\n",
                encoding="utf-8",
            )
            _put(root, "synthetic-mode", mode)
            env = {
                k: v
                for k, v in os.environ.items()
                if k.upper()
                in {
                    "PATH",
                    "PATHEXT",
                    "SYSTEMROOT",
                    "WINDIR",
                    "LANG",
                    "LC_ALL",
                    "TMPDIR",
                    "TEMP",
                    "TMP",
                }
            }
            native_dir = Path(watchdog._native.__file__).resolve().parent
            env.update(
                PYTHONPATH=os.pathsep.join(map(str, (root, native_dir, ROOT))),
                PYTHONDONTWRITEBYTECODE="1",
                PYTHONUTF8="1",
                PAGERMAID_PYTHON=sys.executable,
                STRING_SESSION=SECRET,
                HOME=folder,
                USERPROFILE=folder,
            )
            if launcher:
                (root / "bin").mkdir()
                command = [str(shutil.copy2(launcher, root / "bin"))]
            else:
                env["CHECK_FLAGS"] = "1"
                command = [
                    sys.executable,
                    "-B",
                    "-X",
                    "watchdog_fixture=space value",
                    "-m",
                    "pagermaid",
                ]
            process = subprocess.Popen(
                [*command, *ARGS],
                cwd=root,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            try:
                if mode.startswith("shutdown-"):
                    self._wait_for(root, "cleanup-entered")
                    output, _ = process.communicate(timeout=4)
                    self.assertEqual(process.returncode, 0, output)
                    self.assertFalse((root / "failed").exists(), output)
                    self.assertEqual(
                        len((root / "boots.jsonl").read_bytes().splitlines()), 1
                    )
                    self.assertEqual(watchdog.restart_history(root), [])
                    journal = root / "data" / "watchdog-restarts.jsonl"
                    if mode == "shutdown-clean":
                        self.assertFalse(
                            journal.exists()
                        )  # Standalone stop before auth.
                    else:
                        self.assertEqual(journal.stat().st_size, 0)
                    if mode == "shutdown-hung":
                        self.assertFalse((root / "done").exists())
                        self.assertNotIn(b"fixture exited", output)
                    else:
                        self.assertEqual(
                            (root / "done").read_text(), "normal runner return"
                        )
                        self.assertIn(b"fixture exited", output)
                    return
                self._wait_for(root, "ready")
                if suspend:
                    process.send_signal(signal.SIGSTOP)
                    try:
                        time.sleep(3 * TIMEOUT)
                    finally:
                        process.send_signal(signal.SIGCONT)
                    time.sleep(2 * TIMEOUT)
                if mode == "healthy":
                    if os.name == "nt":
                        _put(root, "stop")
                    else:
                        process.send_signal(signal.SIGTERM)
                else:
                    _put(root, "job", "next request")
                self._wait_for(root, "done")
                # The pipe also waits for the last Windows successor to release
                # its state and inherited streams before the fixture is removed.
                output, _ = process.communicate(timeout=10)
                self.assertEqual(process.returncode, 0, output)
                self.assertIn(b"fixture exited", output)
            finally:
                if process.poll() is None:
                    process.kill()  # Only the synthetic subprocess created above.
                    process.wait(timeout=5)
                process.stdout.close()
            self.assertEqual(
                (root / "done").read_text(encoding="utf-8"),
                "clean shutdown" if mode == "healthy" else "NEXT REQUEST",
            )
            starts = [
                json.loads(line)
                for line in (root / "boots.jsonl").read_text().splitlines()
            ]
            expected = 1 if mode == "healthy" else 3 if mode == "sdk" else 2
            self.assertEqual(len(starts), expected)
            if expected > 1:
                pids = {pid for pid, _ in starts}
                self.assertEqual(len(pids), expected if os.name == "nt" else 1)
            if mode == "sdk":
                self.assertGreaterEqual(starts[2][1] - starts[1][1], 1.99)
            journal = (root / "data" / "watchdog-restarts.jsonl").read_bytes()
            self.assertLessEqual(len(journal), watchdog._SLOT_SIZE * watchdog._SLOTS)
            self.assertNotIn(SECRET.encode(), journal)
            self.assertNotIn(SECRET.encode(), output)

    def test_shutdown_deadline_exits_gil_held_runner_drain_without_handover(self):
        self._case("shutdown-hung")

    def test_shutdown_deadline_is_cancelled_after_clean_runner_return(self):
        self._case("shutdown-clean")

    def test_zero_disables_forced_exit_during_deliberate_cleanup(self):
        self._case("shutdown-zero")

    def test_history_ignores_torn_record_when_the_ring_wraps(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            (root / "data").mkdir()
            slots = [b" " * watchdog._SLOT_SIZE for _ in range(watchdog._SLOTS)]
            for seq, commit in ((16, 16), (17, 17), (18, 2)):
                record = json.dumps(
                    {
                        "seq": seq,
                        "time": 1,
                        "reason": "sdk_stalled",
                        "timeout_ms": 0,
                        "stalled_ms": 0,
                        "backoff_seconds": 0,
                        "plugin": "",
                        "sha256": "",
                        "commit": commit,
                    }
                ).encode()
                slots[(seq - 1) % len(slots)] = (
                    record.ljust(watchdog._SLOT_SIZE - 1) + b"\n"
                )
            (root / "data" / "watchdog-restarts.jsonl").write_bytes(b"".join(slots))
            self.assertEqual(
                [row["seq"] for row in watchdog.restart_history(root)], [16, 17]
            )

    def test_hard_freeze_with_the_gil_held(self):
        self._case("gil")

    def test_sleeping_event_loop(self):
        self._case("sleep")

    def test_starved_timer_cannot_blame_the_most_recent_short_callback(self):
        self._case("busy")

    def test_native_launcher_recovers(self):
        name = "pagermaid.exe" if os.name == "nt" else "pagermaid"
        path = Path(
            os.getenv("PAGERMAID_TEST_LAUNCHER", ROOT / "build/PagerMaid/bin" / name)
        )
        if not path.is_file():
            self.skipTest("a native launcher for this platform has not been built")
        self._case("sleep", launcher=path)

    def test_disabled_watchdog_explicit_restarts_and_persistent_backoff(self):
        self._case("sdk")

    def test_login_healthy_idle_and_user_shutdown(self):
        self._case("healthy")

    @unittest.skipIf(
        os.name == "nt", "POSIX stop/continue simulates machine suspension"
    )
    def test_resume_allows_the_loop_to_run_again(self):
        self._case("healthy", suspend=True)
