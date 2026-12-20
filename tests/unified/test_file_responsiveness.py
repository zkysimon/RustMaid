"""Slow disk work cannot monopolize the Telegram loop or lock the rotating log."""

import asyncio
import importlib.util
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def load(filename):
    spec = importlib.util.spec_from_file_location("under_test", ROOT / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class FileResponsivenessTests(unittest.IsolatedAsyncioTestCase):
    async def test_cancelled_backup_keeps_ownership_until_its_writer_finishes(self):
        finish = load("pagermaid/common/_file_worker.py").finish_file_operation
        opened, release, completed = (threading.Event() for _ in range(3))

        def write():
            opened.set()
            if not release.wait(3):
                raise TimeoutError("test did not release the worker")
            completed.set()

        task = asyncio.create_task(finish(write))
        try:
            self.assertTrue(await asyncio.to_thread(opened.wait, 2))
            task.cancel()
            await asyncio.sleep(0.02)
            self.assertFalse(task.done())
            self.assertFalse(completed.is_set())
        finally:
            release.set()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(task, 2)
        self.assertTrue(completed.is_set())

    def test_backup_restore_cannot_replace_a_running_instances_lock_or_history(self):
        import io
        import tarfile
        from tests.unified.service_fixtures import service_instance

        with service_instance():
            from pagermaid.common._backup_recovery import recover_download, write_backup
            from pagermaid.utils._session_manager import _exclusive

            data = Path("data")
            journal = data / "watchdog-restarts.jsonl"
            journal.write_text("local history", encoding="utf-8")
            lock = data / ".pagermaid-session.lock"
            with _exclusive(data):
                write_backup("fresh.tar.gz")
                with tarfile.open("fresh.tar.gz") as archive:
                    self.assertNotIn(lock.as_posix(), archive.getnames())
                    self.assertNotIn(journal.as_posix(), archive.getnames())
                with tarfile.open("older.tar.gz", "w:gz") as archive:
                    for name in (lock.as_posix(), journal.as_posix(), "data/setting.txt"):
                        raw = b"from backup"
                        info = tarfile.TarInfo(name)
                        info.size = len(raw)
                        archive.addfile(info, io.BytesIO(raw))
                recover_download("older.tar.gz")
                self.assertEqual(journal.read_text(encoding="utf-8"), "local history")
                self.assertEqual((data / "setting.txt").read_bytes(), b"from backup")
                with self.assertRaisesRegex(RuntimeError, "Another PagerMaid"):
                    with _exclusive(data):
                        pass

    def test_tail_is_a_snapshot_and_permits_rotation_during_streaming(self):
        log_lines = load("pagermaid/web/api/_log_lines.py").log_lines
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "pagermaid.log.txt")
            # Mix line endings and split a CRLF over the backwards scan boundary.
            wire = ("一\r" + "old\r\n" + "x" * 65532 + "\n" + "二\r\n" + "三").encode()
            file.write_bytes(wire)
            expected = file.read_text(encoding="utf-8").splitlines(keepends=True)
            for count in (1, 2, 3, 4, 100, 0, -1, -5, -(10**40)):
                self.assertEqual(list(log_lines(file, count)), expected[-count:])
            reader = log_lines(file, 2)
            self.assertEqual(next(reader), expected[-2])
            file.rename(file.with_suffix(".1"))
            file.write_text("different generation\n", encoding="utf-8")
            self.assertEqual(list(reader), expected[-1:])
