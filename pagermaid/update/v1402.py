"""Move pre-1.4.2 files from the working directory into data/ on startup."""

import os
import shutil
import sqlite3
from contextlib import closing
from datetime import datetime
from errno import EXDEV
from pathlib import Path
from tempfile import NamedTemporaryFile

data = Path("data")
data.mkdir(exist_ok=True)


def _backup(path):
    stamp = datetime.now().strftime("%Y-%m-%d-%H-%M-%S")
    base = f"{path.stem}.{stamp}"
    backup = path.with_name(f"{base}{path.suffix}")
    index = 0
    while True:
        try:
            fd = os.open(backup, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            output = os.fdopen(fd, "wb")
        except FileExistsError:
            index += 1
            backup = path.with_name(f"{base}.{index}{path.suffix}")
            continue
        try:
            with output, path.open("rb") as source:
                shutil.copyfileobj(source, output)
            shutil.copystat(path, backup)
        except BaseException:
            backup.unlink(missing_ok=True)
            raise
        return


def _recover_journal(path):
    # A crash can leave committed records in WAL or a hot rollback journal.
    # Let SQLite recover and close the database before copying/moving its main file.
    wal = path.with_name(path.name + "-wal")
    shm = path.with_name(path.name + "-shm")
    journal = path.with_name(path.name + "-journal")
    if not any(item.exists() for item in (wal, shm, journal)):
        return
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=rw", uri=True)) as conn:
        conn.execute("BEGIN EXCLUSIVE")
        conn.execute("SELECT name FROM sqlite_master LIMIT 1").fetchone()
        conn.commit()
        busy, _, _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
        if busy:
            raise sqlite3.OperationalError(f"Session is in use: {path}")
    if wal.exists() or shm.exists():
        raise sqlite3.OperationalError(f"Session is in use: {path}")


def rename(old: Path, need_backup: bool = True):
    if not old.exists():
        return
    dest = data / old.name
    if old.suffix == ".session":
        _recover_journal(old)
        _recover_journal(dest)
    if need_backup and dest.exists():
        _backup(dest)
    try:
        old.replace(dest)
    except FileNotFoundError:
        if dest.exists() and not old.exists():
            return
        raise
    except OSError as error:
        if error.errno != EXDEV:
            raise
        # A Docker data volume can be on a different filesystem from the old file.
        with NamedTemporaryFile(dir=data, delete=False) as pending:
            temp = Path(pending.name)
        try:
            shutil.copy2(old, temp)
            temp.replace(dest)
            old.unlink()
        finally:
            temp.unlink(missing_ok=True)


session = Path("pagermaid.session")
config = Path("config.yml")
docker = Path("install.lock")
log = Path("pagermaid.log.txt")

rename(session)
rename(config)
rename(docker, need_backup=False)
log.unlink(missing_ok=True)
