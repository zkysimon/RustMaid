"""Take online SQLite snapshots and normalize legacy backups in private staging."""

import shutil
import sqlite3
import time
from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory

from ._backup_archive import _discard

_MANAGED = {
    Path("data/data.sqlite"),
    Path("data/pagermaid.session"),
    Path("data/pagermaid_telethon.session"),
    Path("data/pagermaid_pyrogram.session"),
}
# These belong to the live process, not to the Telegram account being restored.
LIVE_FILES = {Path("data/.pagermaid-session.lock"), Path("data/watchdog-restarts.jsonl")}
_SIDECARS = ("-wal", "-shm", "-journal")
_HEADER = b"SQLite format 3\0"
# Python 3.10 does not export these stable SQLite primary result codes.
_BUSY_RESULTS = (getattr(sqlite3, "SQLITE_BUSY", 5), getattr(sqlite3, "SQLITE_LOCKED", 6))


def _database(path, relative):
    with path.open("rb") as stream:
        header = stream.read(len(_HEADER))
    if relative in _MANAGED and header != _HEADER:
        raise ValueError(f"Invalid PagerMaid SQLite database: {relative}")
    return header == _HEADER


def _sidecar_of(path):
    for suffix in _SIDECARS:
        if path.name.endswith(suffix):
            return (
                path.with_name(path.name[: -len(suffix)])
                if path.name != suffix
                else None
            )
    return None


def _snapshot(source, destination):
    # Use SQLite's reader, including committed WAL pages. Never load pickles,
    # extensions, triggers or SQL statements supplied by a plugin or archive.
    uri = source.resolve().as_uri() + "?mode=ro"
    last_progress = time.monotonic()

    def progress(status, remaining, total):
        nonlocal last_progress
        if status in _BUSY_RESULTS:
            if time.monotonic() - last_progress >= 5:
                raise sqlite3.OperationalError(f"Database is busy: {source.name}")
        else:
            last_progress = time.monotonic()

    with (
        closing(sqlite3.connect(uri, uri=True)) as reader,
        closing(sqlite3.connect(destination)) as ready,
    ):
        reader.execute("PRAGMA trusted_schema=OFF")
        reader.execute("PRAGMA query_only=ON")
        ready.execute("PRAGMA trusted_schema=OFF")
        reader.backup(ready, pages=256, progress=progress)
        ready.execute("PRAGMA journal_mode=DELETE")
        if ready.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
            raise ValueError(f"Invalid SQLite snapshot: {source.name}")
    shutil.copystat(source, destination)


def backup_filter(workspace, extra_files, *, omit_redis):
    databases = set()

    def select(member):
        path = Path(member.name)
        if path in LIVE_FILES:
            return None
        if omit_redis and path == Path("data/redis.json"):
            return None
        main = _sidecar_of(path)
        if main in databases:
            return None
        if member.isreg() and _database(path, path):
            copy = workspace / str(len(databases))
            _snapshot(path, copy)
            extra_files.append((copy, member.name))
            databases.add(path)
            return None
        return member

    # tarfile visits siblings in sorted order, main file before its WAL/journal.
    return select


def prepare_databases(staged, links, root):
    """Produce standalone main files and the exact live sidecars to retire."""
    entries = {path.relative_to(staged) for path in staged.rglob("*")}
    files = {name for name in entries if (staged / name).is_file()}
    databases = {name for name in files if _database(staged / name, name)}
    for name in entries | links.keys():
        main = _sidecar_of(name)
        if name in _MANAGED and name not in files:
            raise ValueError("Expected a regular PagerMaid database")
        if main is None:
            continue
        if main in databases:
            if name not in files:
                raise ValueError("Expected an archived regular SQLite sidecar")
            continue
        live = root / main
        if main in _MANAGED or (
            main not in files
            and live.is_file()
            and (live.resolve() != live or _database(live, main))
        ):
            raise ValueError("Archived SQLite sidecar has no matching database")

    remove = []
    with TemporaryDirectory(dir=staged) as temporary:
        for index, name in enumerate(sorted(databases)):
            path = staged / name
            # SHM contains transient lock/index state. SQLite reconstructs it
            # from WAL in the private directory. A hot journal requiring writes
            # fails closed on the read-only connection.
            _discard(path.with_name(path.name + "-shm"))
            copy = Path(temporary) / str(index)
            _snapshot(path, copy)
            _discard(path)
            copy.replace(path)
            for suffix in _SIDECARS:
                sidecar = path.with_name(path.name + suffix)
                _discard(sidecar)
                remove.append(sidecar.relative_to(staged))
    return remove
