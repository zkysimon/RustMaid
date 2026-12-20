"""Exercise backup, recovery and startup migrations against disposable installations."""

import errno
import importlib
import json
import os
import pickle
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import unittest
from contextlib import closing, redirect_stdout
from io import BytesIO, StringIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, call, patch

from pyrogram.types import Document

from tests.commands.offline import CommandEnvironment, event

from .service_fixtures import PRODUCT, service_instance


def write_tar(filename, files):
    """Write a historical tar.gz independently of the application backup code."""
    with tarfile.open(filename, "w:gz") as archive:
        for name, contents in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(contents)
            archive.addfile(member, BytesIO(contents))


def reply_with_archive(source):
    document = Document(
        file_id="test", file_unique_id="fixture", file_name="legacy.tar.gz"
    )

    def download(*, file_name):
        return shutil.copyfile(source, file_name)

    reply = event(document=document, download=AsyncMock(side_effect=download))
    return event(reply_to_message=reply)


def startup(action):
    """Run a trusted startup fixture with the product as its only local import root."""
    probe = Path(__file__).resolve().with_name("recovery_probe.py")
    return subprocess.run(
        [sys.executable, "-I", "-B", "-X", "utf8", str(probe), str(PRODUCT), action],
        check=False,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=45,
    )


class MigrationTests(unittest.TestCase):
    def test_root_files_migrate_and_previous_configurations_remain_distinct(self):
        with service_instance(first_run=True):
            config = Path("config.yml")
            target = Path("data/config.yml")
            target.write_bytes(b"first")
            config.write_bytes(b"second")
            Path("data/install.lock").write_bytes(b"old")
            Path("install.lock").write_bytes(b"new")
            Path("pagermaid.log.txt").touch()
            migration = importlib.import_module("pagermaid.update.v1402")
            config.write_bytes(b"third")
            migration.rename(config)
            migration.rename(config)
            self.assertEqual(target.read_bytes(), b"third")
            self.assertEqual(
                sorted(p.read_bytes() for p in target.parent.glob("config.*.yml")),
                [b"first", b"second"],
            )
            self.assertEqual(Path("data/install.lock").read_bytes(), b"new")
            self.assertFalse(list(target.parent.glob("install.*.lock")))
            self.assertFalse(config.exists())
            self.assertFalse(Path("pagermaid.log.txt").exists())

    def test_cross_volume_migration_can_retry_after_interrupted_copy(self):
        with service_instance(first_run=True):
            migration = importlib.import_module("pagermaid.update.v1402")
            old, target = Path("config.yml"), Path("data/config.yml")
            old.write_bytes(b"incoming")
            target.write_bytes(b"existing")
            replace = Path.replace

            def cross_volume(source, destination):
                if source == old:
                    raise OSError(errno.EXDEV, "fixture volumes")
                return replace(source, destination)

            with patch.object(Path, "replace", cross_volume):
                with (
                    patch.object(
                        shutil, "copy2", side_effect=OSError("copy interrupted")
                    ),
                    self.assertRaises(OSError),
                ):
                    migration.rename(old)
                self.assertEqual(
                    (old.read_bytes(), target.read_bytes()), (b"incoming", b"existing")
                )
                migration.rename(old)
            self.assertFalse(old.exists())
            self.assertEqual(target.read_bytes(), b"incoming")
            backups = list(target.parent.glob("config.*.yml"))
            self.assertTrue(backups)
            self.assertTrue(all(p.read_bytes() == b"existing" for p in backups))


class BackupCommandTests(unittest.IsolatedAsyncioTestCase):
    async def test_backup_publishes_complete_archive_and_leaves_source_media_intact(
        self,
    ):
        with service_instance(), CommandEnvironment(PRODUCT, "pyro") as env:
            backup = env.commands["backup"]
            Path("data/photos").mkdir()
            files = {
                "data/local.jpg": b"personal media",
                "data/setting.txt": b"setting",
                "data/photos/cover.jpg": b"nested media",
                "plugins/theme.css": b".theme {}",
            }
            for name, contents in files.items():
                Path(name).write_bytes(contents)

            # Inspect the published file at the point where it would be sent.
            def upload(filename, chat_id, caption):
                with tarfile.open(filename, "r:gz") as archive:
                    self.assertNotIn("data/local.jpg", archive.getnames())
                    for name in (
                        "data/setting.txt",
                        "data/photos/cover.jpg",
                        "plugins/theme.css",
                    ):
                        self.assertEqual(archive.extractfile(name).read(), files[name])
                return True

            env.bot.upload_attachment.side_effect = upload
            message = event()
            await backup.backup(message)
            env.bot.upload_attachment.assert_awaited_once_with(
                backup.pgm_backup_zip_name, -71, None
            )
            self.assertEqual(
                message.edit.await_args_list,
                [call("backup_process"), call("backup_success_channel")],
            )
            self.assertEqual({name: Path(name).read_bytes() for name in files}, files)
            published = Path(backup.pgm_backup_zip_name)
            previous = published.read_bytes()
            with self.assertRaises(FileNotFoundError):
                backup.make_tar_gz(published, ["plugins", "missing"])
            self.assertEqual(published.read_bytes(), previous)

    async def test_recovery_from_replied_document_overlays_only_archived_files(self):
        with service_instance(), CommandEnvironment(PRODUCT, "pyro") as env:
            backup = env.commands["backup"]
            Path("data/setting").write_bytes(b"current")
            Path("data/unrelated").write_bytes(b"keep")
            source = Path("archive.tar.gz")
            write_tar(source, {"data/setting": b"saved", "plugins/theme.css": b"theme"})
            message = reply_with_archive(source)
            with self.assertRaises(SystemExit) as stop:
                await backup.recovery(message)
            self.assertEqual(stop.exception.code, 0)
            download = message.reply_to_message.download
            download.assert_awaited_once()
            self.assertFalse(Path(download.await_args.kwargs["file_name"]).exists())
            self.assertEqual(
                message.edit.await_args_list,
                [
                    call("recovery_down"),
                    call("recovery_process"),
                    call("recovery_success apt_reboot"),
                ],
            )
            self.assertEqual(Path("data/setting").read_bytes(), b"saved")
            self.assertEqual(Path("plugins/theme.css").read_bytes(), b"theme")
            self.assertEqual(Path("data/unrelated").read_bytes(), b"keep")
            self.assertFalse(Path(".pagermaid-recovery.pending").exists())

            write_tar(
                source, {"data/setting": b"wrong", "notes.txt": b"outside backup roots"}
            )
            invalid = reply_with_archive(source)
            with redirect_stdout(StringIO()):
                await backup.recovery(invalid)
            invalid.edit.assert_awaited_with("recovery_file_error")
            self.assertEqual(Path("data/setting").read_bytes(), b"saved")

    def test_direct_tar_helpers_restore_arbitrary_assets_without_queuing_a_command(
        self,
    ):
        with service_instance(), CommandEnvironment(PRODUCT, "pyro") as env:
            backup = env.commands["backup"]
            metadata = Path("data/redis.json")
            metadata.write_bytes(b'{"theme":"blue"}')
            # POSIX deployments may include timestamps in the original filenames.
            note = Path("notes.txt" if os.name == "nt" else "2026-01-01T12:34:56.txt")
            note.write_bytes(b"outside the command backup directories")
            with closing(sqlite3.connect("data/data.sqlite")) as db, db:
                db.execute("CREATE TABLE state (value)")
                db.execute("INSERT INTO state VALUES (5)")
            backup.make_tar_gz("assets.tar.gz", [Path("data"), note])
            dest = Path("restored")
            self.assertTrue(backup.un_tar_gz("assets.tar.gz", dest))
            self.assertEqual((dest / note).read_bytes(), note.read_bytes())
            self.assertEqual((dest / metadata).read_bytes(), metadata.read_bytes())
            with closing(sqlite3.connect(dest / "data/data.sqlite")) as db:
                self.assertEqual(db.execute("SELECT * FROM state").fetchall(), [(5,)])
            self.assertFalse(list(dest.glob(".pagermaid-recovery.*")))


class FileRecoveryTests(unittest.TestCase):
    def test_legacy_archived_hard_link_restores_independent_file_contents(self):
        with service_instance():
            from pagermaid.common._backup_archive import restore_archive

            css = Path("data/theme.css")
            css.write_bytes(b".theme {}")
            with tarfile.open("theme.tar.gz", "w:gz") as tar:
                tar.add(css, arcname=css.as_posix())
                hardlink = tarfile.TarInfo("plugins/second.css")
                hardlink.type = tarfile.LNKTYPE
                hardlink.linkname = css.as_posix()
                tar.addfile(hardlink)
            dest = Path("restored")
            restore_archive("theme.tar.gz", dest, allowed_roots={"data", "plugins"})
            (dest / css).write_bytes(b"updated")
            self.assertEqual((dest / "plugins/second.css").read_bytes(), b".theme {}")

    def test_relative_plugin_symlink_restore_honors_host_support(self):
        with service_instance():
            from pagermaid.common._backup_archive import restore_archive

            asset = Path("data/theme.css")
            asset.write_bytes(b".theme {}")
            with tarfile.open("theme.tar.gz", "w:gz") as tar:
                tar.add(asset, arcname=asset.as_posix())
                tar.add("plugins", arcname="plugins")
                link = tarfile.TarInfo("plugins/theme.css")
                link.type = tarfile.SYMTYPE
                link.linkname = "../data/theme.css"
                tar.addfile(link)
            dest = Path("restored")
            (dest / asset.parent).mkdir(parents=True)
            (dest / asset).write_bytes(b"current")
            try:
                Path("link-probe").symlink_to(asset)
            except (OSError, NotImplementedError) as unsupported:
                # Some Windows accounts lack symlink privileges. The ordinary
                # asset and the rest of the tree must roll back on those hosts.
                with self.assertRaises(type(unsupported)) as restore_error:
                    restore_archive(
                        "theme.tar.gz", dest, allowed_roots={"data", "plugins"}
                    )
                self.assertEqual(
                    getattr(restore_error.exception, "errno", None),
                    getattr(unsupported, "errno", None),
                )
                self.assertEqual((dest / asset).read_bytes(), b"current")
                self.assertFalse((dest / "plugins").exists())
                return
            restore_archive("theme.tar.gz", dest, allowed_roots={"data", "plugins"})
            self.assertTrue((dest / "plugins/theme.css").is_symlink())
            (dest / asset).write_bytes(b"updated")
            self.assertEqual((dest / "plugins/theme.css").read_bytes(), b"updated")

    def test_backup_snapshots_committed_sqlite_rows_and_preserves_opaque_assets(self):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery

            asset = Path("plugins/preferences.store")
            opaque = {
                "plugins/list.sqlite": b"ordinary asset",
                "plugins/list.sqlite-wal": b"companion",
            }
            for name, contents in opaque.items():
                Path(name).write_bytes(contents)
            with closing(sqlite3.connect(asset)) as db:
                db.execute("PRAGMA journal_mode=WAL")
                db.execute("PRAGMA wal_autocheckpoint=0")
                db.execute("CREATE TABLE entries (value)")
                db.execute("INSERT INTO entries VALUES ('committed')")
                db.commit()
                db.execute("INSERT INTO entries VALUES ('pending')")
                recovery.write_backup("snapshot.tar.gz")
                db.rollback()
            with tarfile.open("snapshot.tar.gz", "r:gz") as archive:
                self.assertEqual(
                    [n for n in archive.getnames() if "preferences.store" in n],
                    [asset.as_posix()],
                )
                for name, contents in opaque.items():
                    self.assertEqual(archive.extractfile(name).read(), contents)
                Path("standalone.sqlite").write_bytes(
                    archive.extractfile(asset.as_posix()).read()
                )
            with closing(sqlite3.connect("standalone.sqlite")) as db:
                self.assertEqual(
                    db.execute("SELECT * FROM entries").fetchall(), [("committed",)]
                )
            asset.unlink()
            Path("plugins/list.sqlite").unlink()
            recovery.recover_download("snapshot.tar.gz")
            self.assertFalse(asset.exists())
            recovery.replay_pending()
            with closing(sqlite3.connect(asset)) as db:
                self.assertEqual(
                    db.execute("SELECT * FROM entries").fetchall(), [("committed",)]
                )
            self.assertEqual(
                Path("plugins/list.sqlite").read_bytes(), opaque["plugins/list.sqlite"]
            )

    def test_restore_over_separate_mounts_rolls_back_partial_publication(self):
        with service_instance() as directory:
            from pagermaid.common._backup_archive import restore_archive

            incoming = {
                "data/config.txt": b"saved setting",
                "data/nested/extra": b"extra",
                "plugins/catalog.txt": b"saved catalog",
                "plugins/theme/main.css": b"style",
            }
            live = {
                "data/config.txt": b"live setting",
                "plugins/catalog.txt": b"live catalog",
                "data/keep": b"unrelated",
            }
            archive = directory / "backup.tar.gz"
            write_tar(archive, incoming)
            real_replace = os.replace

            def restore(fail):
                dest = directory / ("rollback" if fail else "success")
                for name, contents in live.items():
                    path = dest / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(contents)
                published = []
                failed = False

                def separate_mounts(source, target):
                    nonlocal failed
                    # data, plugins and the unpack directory can be on three devices.
                    self.assertEqual(source.parent, target.parent)
                    self.assertIn(
                        target.relative_to(dest).parts[0], {"data", "plugins"}
                    )
                    if fail and len(published) == len(incoming) - 1 and not failed:
                        failed = True
                        raise OSError(errno.ENOSPC, "fixture full disk")
                    real_replace(source, target)
                    published.append(target)

                with patch.object(os, "replace", separate_mounts):
                    if fail:
                        with self.assertRaises(OSError) as error:
                            restore_archive(
                                archive, dest, allowed_roots={"data", "plugins"}
                            )
                        self.assertEqual(error.exception.errno, errno.ENOSPC)
                        self.assertTrue(failed)
                    else:
                        restore_archive(
                            archive, dest, allowed_roots={"data", "plugins"}
                        )
                files = {
                    p.relative_to(dest).as_posix(): p.read_bytes()
                    for p in dest.rglob("*")
                    if p.is_file()
                }
                self.assertEqual(files, live if fail else {**live, **incoming})
                if fail:
                    self.assertFalse((dest / "data/nested").exists())
                    self.assertFalse((dest / "plugins/theme").exists())

            for fail in (False, True):
                with self.subTest(failure=fail):
                    restore(fail)

    def test_invalid_managed_state_never_installs_files_or_contacts_redis(self):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery
            from pagermaid.config import config

            config["redis"] = {}
            live = Path("data/setting")
            live.write_bytes(b"current")
            with patch.object(
                recovery._backup_redis, "live_client", side_effect=AssertionError
            ) as connect:
                for name, contents in (
                    ("data/data.sqlite", b"not a database"),
                    ("data/data.sqlite-wal", b"orphan"),
                    ("data/redis.json", b'{"key":3}'),
                    ("data/redis.json", b'{"key":"a","key":"b"}'),
                ):
                    with self.subTest(name=name, contents=contents):
                        write_tar(
                            "archive.tar.gz", {"data/setting": b"saved", name: contents}
                        )
                        with self.assertRaises(ValueError):
                            recovery.recover_download("archive.tar.gz")
                        self.assertEqual(live.read_bytes(), b"current")
                        self.assertFalse(Path(".pagermaid-recovery.pending").exists())
                connect.assert_not_called()

    def test_failed_pending_publication_cannot_apply_a_restore_on_startup(self):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery

            with closing(sqlite3.connect("saved.sqlite")) as db:
                db.execute("CREATE TABLE state (value)")
            write_tar(
                "archive.tar.gz",
                {"data/data.sqlite": Path("saved.sqlite").read_bytes()},
            )
            with (
                patch.object(
                    recovery, "_durable_replace", side_effect=OSError("full disk")
                ),
                self.assertRaises(OSError),
            ):
                recovery.recover_download("archive.tar.gz")
            recovery.replay_pending()
            self.assertFalse(Path("data/data.sqlite").exists())
            self.assertFalse(Path(".pagermaid-recovery.pending").exists())
            self.assertFalse(Path(".pagermaid-recovery.preparing").exists())

    def test_open_database_replays_legacy_wal_before_startup_and_survives_interruption(
        self,
    ):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery

            database = Path("data/data.sqlite")
            key = "sample.preferences"
            source = Path("historical")
            (source / "data").mkdir(parents=True)
            (source / "plugins").mkdir()
            (source / "plugins/catalog.txt").write_bytes(b"saved catalog")
            (source / "config.yml").write_bytes(
                Path("config.gen.yml").read_bytes() + b"\nfixture_setting: restored\n"
            )
            archive = Path("legacy.tar.gz")
            with closing(sqlite3.connect(source / database)) as saved:
                saved.execute("PRAGMA journal_mode=WAL")
                saved.execute("PRAGMA wal_autocheckpoint=0")
                # Historical SqliteDict format. Only locally generated fixture values are serialized.
                saved.execute("CREATE TABLE unnamed (key TEXT PRIMARY KEY, value BLOB)")
                saved.execute(
                    "INSERT INTO unnamed VALUES (?, ?)",
                    (key, pickle.dumps({"theme": "blue"}, 4)),
                )
                saved.commit()
                with tarfile.open(archive, "w:gz") as tar:
                    for name in ("data", "plugins", "config.yml"):
                        tar.add(source / name, arcname=name)
                    self.assertIn("data/data.sqlite-wal", tar.getnames())

            catalog = Path("plugins/catalog.txt")
            catalog.write_bytes(b"current catalog")
            unrelated = Path("data/.pagermaid-restore-unrelated.old")
            unrelated.write_bytes(b"keep")
            with closing(sqlite3.connect(database)) as live:
                live.execute("PRAGMA journal_mode=WAL")
                live.execute("CREATE TABLE current (value)")
                live.execute("INSERT INTO current VALUES (9)")
                live.commit()
                recovery.recover_download(archive)
                recovery.recover_download(archive)
                self.assertEqual(
                    live.execute("SELECT * FROM current").fetchall(), [(9,)]
                )
                self.assertEqual(catalog.read_bytes(), b"current catalog")
                self.assertTrue(Path(".pagermaid-recovery.pending").is_file())
                live_files = {
                    p: p.read_bytes() for p in database.parent.glob("data.sqlite*")
                }
            self.assertIn(Path("data/data.sqlite-wal"), live_files)
            # Recreate the old uncheckpointed image left by a process exit.
            for path, data in live_files.items():
                path.write_bytes(data)
            archive.unlink()
            interrupted = startup("interrupt")
            self.assertEqual(
                interrupted.returncode, 73, interrupted.stdout + interrupted.stderr
            )
            self.assertTrue(Path(".pagermaid-recovery.pending").is_file())
            self.assertTrue(list(Path.cwd().glob(".pagermaid-recovery.*.work")))

            restarted = startup("restart")
            self.assertEqual(
                restarted.returncode, 0, restarted.stdout + restarted.stderr
            )
            self.assertEqual(catalog.read_bytes(), b"saved catalog")
            self.assertEqual(unrelated.read_bytes(), b"keep")
            self.assertEqual(list(Path().rglob(".pagermaid-restore-*")), [unrelated])
            self.assertFalse(Path(".pagermaid-recovery.pending").exists())
            self.assertFalse(list(Path().glob(".pagermaid-recovery.*.work")))
            self.assertFalse(list(database.parent.glob("data.sqlite-*")))
            with closing(sqlite3.connect(database)) as reopened:
                row = reopened.execute(
                    "SELECT value FROM unnamed WHERE key = ?", (key,)
                ).fetchone()
                self.assertEqual(pickle.loads(row[0]), {"theme": "green"})


class RedisRecoveryTests(unittest.TestCase):
    def test_plugins_can_share_process_state_with_redis_unconfigured(self):
        with (
            service_instance(),
            patch.dict(os.environ, {"REDIS_URL": "redis://unused.invalid/5"}),
        ):
            from pagermaid._legacy_storage import get_legacy_storage

            cache = get_legacy_storage("persistent_vars")
            cache["fixture"] = {"theme": "blue"}
            self.assertIs(get_legacy_storage("persistent_vars"), cache)
            self.assertIsNone(get_legacy_storage("redis"))
            self.assertFalse(get_legacy_storage("redis_status")())
            self.assertFalse(Path("data/data.sqlite").exists())

    def test_configured_redis_with_missing_driver_reports_unavailable(self):
        with service_instance():
            from pagermaid._legacy_storage import get_legacy_storage
            from pagermaid.config import config

            config["redis"] = {}
            with (
                patch.dict(sys.modules, {"redis": None}),
                self.assertLogs(
                    "pagermaid._legacy_storage", level="WARNING"
                ) as messages,
            ):
                self.assertIsNone(get_legacy_storage("redis"))
                self.assertFalse(get_legacy_storage("redis_status")())
            self.assertEqual(len(messages.records), 1)
            self.assertIn("requirements-legacy-redis.txt", messages.output[0])

    def test_redis_snapshot_uses_local_configuration_and_string_keys(self):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery
            from pagermaid.config import config

            live = Path("data/redis.json")
            live.write_bytes(b'{"old":"inert"}')
            client = Mock()
            client.scan_iter.return_value = [b"theme", b"list", b""]
            client.mget.return_value = ["caf\u00e9".encode(), None, b""]
            with patch.object(
                recovery._backup_redis, "live_client", return_value=client
            ) as connect:
                # An archive's YAML cannot select or enable an external service.
                write_tar(
                    "legacy.tar.gz",
                    {
                        "config.yml": b"redis: {}\n",
                        "data/redis.json": b'{"new":"file"}',
                    },
                )
                recovery.recover_download("legacy.tar.gz")
                self.assertEqual(live.read_bytes(), b'{"new":"file"}')
                connect.assert_not_called()

                config["redis"] = {}
                write_tar("ordinary.tar.gz", {"plugins/label": b"restore me"})
                recovery.recover_download("ordinary.tar.gz")
                self.assertEqual(live.read_bytes(), b'{"new":"file"}')
                connect.assert_not_called()

                recovery.write_backup("snapshot.tar.gz")
                client.mget.assert_called_once_with([b"theme", b"list", b""])
                with tarfile.open("snapshot.tar.gz", "r:gz") as tar:
                    self.assertEqual(tar.getnames().count("data/redis.json"), 1)
                    self.assertEqual(
                        json.load(tar.extractfile("data/redis.json")),
                        {"theme": "caf\u00e9", "": ""},
                    )
                self.assertEqual(live.read_bytes(), b'{"new":"file"}')
                previous = Path("snapshot.tar.gz").read_bytes()
                client.mget.return_value = [b"\xff", None, b""]
                with self.assertRaises(UnicodeDecodeError):
                    recovery.write_backup("snapshot.tar.gz")
                self.assertEqual(Path("snapshot.tar.gz").read_bytes(), previous)

    def test_lost_acknowledgement_rolls_files_back_and_replays_the_original_binding(
        self,
    ):
        with service_instance():
            from pagermaid.common import _backup_recovery as recovery
            from pagermaid.config import config

            binding = {
                "host": "offline.invalid",
                "port": 6379,
                "db": 14,
                "password": "",
            }
            config["redis"] = binding
            server = {"other": "keep", "theme": "live"}
            client = Mock()
            client.connection_pool = SimpleNamespace(connection_kwargs=binding.copy())
            acknowledgements = iter((False, True))

            def mset(values):
                server.update(values)
                if not next(acknowledgements):
                    raise ConnectionError("fixture lost acknowledgement")
                return True

            client.mset.side_effect = mset
            current_config = Path("data/config.yml").read_bytes()
            saved_config = b"redis: {host: another.invalid, db: 9}\n"
            live = Path("data/keep.txt")
            live.write_bytes(b"current")
            write_tar(
                "incoming.tar.gz",
                {
                    "data/config.yml": saved_config,
                    "data/keep.txt": b"saved",
                    "data/redis.json": b'{"theme":"new"}',
                },
            )
            write_tar("different.tar.gz", {"data/keep.txt": b"unexpected"})
            with (
                patch.object(
                    recovery._backup_redis, "live_client", return_value=client
                ),
                patch.object(
                    recovery._backup_redis, "replay_client", return_value=client
                ) as reconnect,
            ):
                with self.assertRaisesRegex(ConnectionError, "lost acknowledgement"):
                    recovery.recover_download("incoming.tar.gz")
                self.assertEqual(server, {"other": "keep", "theme": "new"})
                self.assertEqual(
                    (live.read_bytes(), Path("data/config.yml").read_bytes()),
                    (b"current", current_config),
                )
                self.assertTrue(Path(".pagermaid-recovery.pending").is_file())
                with self.assertRaisesRegex(RuntimeError, "Another recovery"):
                    recovery.recover_download("different.tar.gz")
                recovery.recover_download("incoming.tar.gz")
                Path("incoming.tar.gz").unlink()
                recovery.replay_pending()
                reconnect.assert_called_once_with(binding)
                self.assertEqual(
                    client.mset.call_args_list, [call({"theme": "new"})] * 2
                )
                self.assertEqual(
                    (live.read_bytes(), Path("data/config.yml").read_bytes()),
                    (b"saved", saved_config),
                )
                self.assertFalse(Path("data/redis.json").exists())
                self.assertFalse(Path(".pagermaid-recovery.pending").exists())
                server["theme"] = "later"
                recovery.replay_pending()
                self.assertEqual(server["theme"], "later")
