"""Application backup and restart-safe recovery, before any service owns a DB."""

import hashlib
import json
import os
import shutil
import stat
import tarfile
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import UUID, uuid4
from zipfile import ZIP_STORED, ZipFile

from . import _backup_redis, _backup_sqlite
from ._backup_archive import (
    _destinations,
    _discard,
    _durable_replace,
    _install,
    _sync_directory,
    _unpack,
    write_archive,
)

# Outside both archive roots and the historical config.yml exception. A data
# file (in particular data/redis.json) cannot authorize a startup operation.
_PENDING = ".pagermaid-recovery.pending"
_DONE = ".pagermaid-recovery.done"
_PREPARING = ".pagermaid-recovery.preparing"
_LOCK = ".pagermaid-recovery.lock"


def write_backup(output_filename):
    with TemporaryDirectory() as workspace:
        scratch = Path(workspace)
        extra = []
        if _backup_redis.configured():
            snapshot = scratch / "redis.json"
            _backup_redis.export_snapshot(snapshot)
            extra.append((snapshot, _backup_redis.SNAPSHOT.as_posix()))
        write_archive(
            output_filename,
            ["data", "plugins"],
            omit_media=True,
            member_filter=_backup_sqlite.backup_filter(
                scratch, extra, omit_redis=bool(extra)
            ),
            extra_files=extra,
        )


def _ordinary(path):
    try:
        entry = path.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISREG(entry.st_mode) or path.resolve() != path:
        raise ValueError(f"Expected an ordinary recovery file: {path}")
    return True


@contextmanager
def _locked(root):
    # A persistent, empty inode avoids unlink/reopen races between two starts.
    lock = root / _LOCK
    _ordinary(lock)
    with lock.open("a+b") as handle:
        if os.name == "nt":
            import msvcrt

            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


@dataclass
class _Prepared:
    staged: Path
    links: dict
    sidecars: list
    redis_values: dict | None

    def install(self, root, *, transaction=None, client=None):
        def finish_redis():
            _backup_redis.restore_strings(client, self.redis_values)

        _install(
            self.staged,
            self.links,
            root,
            remove=self.sidecars,
            transaction=transaction,
            after_install=finish_redis if self.redis_values else None,
        )


@contextmanager
def _workspace(root, transaction):
    if transaction is None:
        with TemporaryDirectory() as temporary:
            yield Path(temporary).resolve()
        return

    # Replay can be killed between two files. Only this locally minted UUID's
    # private extraction directory and its exact target siblings belong to it.
    work = root / f".pagermaid-recovery.{transaction}.work"

    def readonly_file(func, path, error):
        if (
            os.name == "nt"
            and func in (os.remove, os.unlink)
            and isinstance(error[1], PermissionError)
        ):
            _discard(Path(path))
        else:
            raise error[1]

    if work.resolve() != work or work.is_symlink():
        raise ValueError("Invalid recovery workspace")
    if work.exists():
        shutil.rmtree(work, onerror=readonly_file)
    work.mkdir(mode=0o700)
    try:
        yield work
    finally:
        shutil.rmtree(work, onerror=readonly_file)


@contextmanager
def _prepare(stream, root, *, consume_redis, transaction=None):
    with _workspace(root, transaction) as staged:
        with tarfile.open(fileobj=stream, mode="r:gz") as archive:
            links = _unpack(
                archive, staged, {"data", "plugins"}, root_files={"config.yml"}
            )
        # Never replace this process's lock inode or import a different
        # installation's plugin-quarantine decisions from an archive.
        for relative in _backup_sqlite.LIVE_FILES:
            links.pop(relative, None)
            _discard(staged / relative)
        snapshot = _backup_redis.SNAPSHOT
        values = None
        if consume_redis:
            if snapshot in links:
                raise ValueError("Expected a regular Redis snapshot")
            path = staged / snapshot
            if path.exists():
                values = _backup_redis.read_snapshot(path)
                _discard(path)
        remove = _backup_sqlite.prepare_databases(staged, links, root)
        if any(not (staged / target).exists() for target in links.values()):
            raise ValueError("A link refers to transient backup state")
        _destinations(staged, links, root, remove)
        yield _Prepared(staged, links, remove, values)


def _digest(stream, copy_to=None):
    checksum = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        checksum.update(block)
        if copy_to is not None:
            copy_to.write(block)
    return checksum.hexdigest()


def _clean_inactive(root):
    # Neither an interrupted publication nor an already retired transaction
    # authorizes a restore. The lock owns these two protocol filenames.
    for name in (_PREPARING, _DONE):
        path = root / name
        if _ordinary(path):
            path.unlink()
            _sync_directory(root)


def _queue(stream, root, manifest):
    # The private envelope contains the target authorized by this installation.
    # It is never accepted as a downloaded backup. Keep the gzip stream intact.
    temporary = root / _PREPARING
    fd = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "wb") as pending:
            with ZipFile(pending, "w", compression=ZIP_STORED) as wrapper:
                wrapper.writestr("intent.json", json.dumps(manifest))
                stream.seek(0)
                with wrapper.open("backup.tar.gz", "w", force_zip64=True) as output:
                    if _digest(stream, output) != manifest["sha256"]:
                        raise ValueError("Download changed during validation")
            pending.flush()
            os.fsync(pending.fileno())
        _durable_replace(temporary, root / _PENDING)
        _sync_directory(root)
    finally:
        temporary.unlink(missing_ok=True)


def _finish(root):
    # Writing through the retirement rename also prevents an acknowledged
    # Windows restore from becoming pending again after an unclean shutdown.
    _durable_replace(root / _PENDING, root / _DONE)
    _sync_directory(root)
    (root / _DONE).unlink()
    _sync_directory(root)


def _intent(wrapper):
    if sorted(wrapper.namelist()) != ["backup.tar.gz", "intent.json"]:
        raise ValueError("Invalid pending recovery")
    manifest = json.loads(wrapper.read("intent.json"))
    if (
        manifest["format"] != 1
        or UUID(hex=manifest["transaction"]).hex != manifest["transaction"]
    ):
        raise ValueError("Unknown recovery format or invalid transaction ID")
    return manifest


def recover_download(archive, dirs="."):
    """Validate an explicit command, then apply it or queue its next-start replay."""
    root = Path(dirs).resolve()
    with _locked(root), Path(archive).open("rb") as stream:
        checksum = _digest(stream)
        stream.seek(0)
        if _ordinary(root / _PENDING):
            with ZipFile(root / _PENDING) as wrapper:
                if _intent(wrapper)["sha256"] == checksum:
                    return  # The same authorized operation is already due at restart.
            raise RuntimeError("Another recovery is pending")
        _clean_inactive(root)
        with _prepare(
            stream, root, consume_redis=_backup_redis.configured()
        ) as prepared:
            values = prepared.redis_values
            client = None
            if values:
                client = _backup_redis.live_client()
                client.ping()  # Fail before publishing an intent if the service is offline.
            if not prepared.sidecars and not values:
                try:
                    prepared.install(root)
                    return
                except PermissionError as error:
                    if getattr(error, "winerror", None) not in (5, 32, 33):
                        raise
                    # The direct install has rolled back. Retry without open handles.
            manifest = {
                "format": 1,
                "transaction": uuid4().hex,
                "sha256": checksum,
                "consume_redis": values is not None,
                "redis": _backup_redis.binding(client) if client is not None else None,
            }
            _queue(stream, root, manifest)
            # Never replace a live DB, even on hosts that allow renaming an
            # open inode. The old connection could still write its WAL or SHM.
            if not prepared.sidecars and values:
                try:
                    prepared.install(
                        root, transaction=manifest["transaction"], client=client
                    )
                except PermissionError as error:
                    if getattr(error, "winerror", None) not in (5, 32, 33):
                        raise
                else:
                    _finish(root)


def replay_pending(dirs="."):
    """Finish only a locally queued command, or stop startup so it can retry."""
    root = Path(dirs).resolve()
    if not any(_ordinary(root / name) for name in (_PENDING, _DONE, _PREPARING)):
        return
    with _locked(root):
        _clean_inactive(root)
        if not _ordinary(root / _PENDING):
            return
        with ExitStack() as stack:
            wrapper = stack.enter_context(ZipFile(root / _PENDING))
            manifest = _intent(wrapper)
            stream = stack.enter_context(wrapper.open("backup.tar.gz"))
            if _digest(stream) != manifest["sha256"]:
                raise ValueError("Pending archive differs from the authorized download")
            stream.seek(0)
            prepared = stack.enter_context(
                _prepare(
                    stream,
                    root,
                    consume_redis=manifest["consume_redis"],
                    transaction=manifest["transaction"],
                )
            )
            client = None
            if prepared.redis_values:
                client = _backup_redis.replay_client(manifest["redis"])
                stack.callback(client.close)
                client.ping()
            prepared.install(root, transaction=manifest["transaction"], client=client)
        _finish(root)
