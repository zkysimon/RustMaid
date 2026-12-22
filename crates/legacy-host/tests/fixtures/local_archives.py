"""Runs only in the temporary instance created by the local archive worker test."""
from contextlib import closing
from inspect import isfunction, signature
from pathlib import Path
import sqlite3
import tarfile

import httpx
from pagermaid import pgm_pyrogram
from pagermaid.modules import backup
from pagermaid.update import v1402, v1514

dialect = "pyro" if pgm_pyrogram else "modify"
assert v1514.httpx2 is httpx
for callback, shape in (
    (backup.make_tar_gz, "(output_filename, source_dirs)"),
    (backup.un_tar_gz, "(filename, dirs)"),
    (v1402.rename, "(old, need_backup=True)"),
):
    assert isfunction(callback) and str(signature(callback)) == shape

source = Path(dialect) / "assets"
source.mkdir(parents=True)
(source / "photo.jpg").write_bytes(b"asset")
(source / "empty").mkdir()
note = source.parent / "note.txt"
note.write_bytes(b"note")
db_path = source / "settings.store"
output = source.parent / "archive.tar.gz"
dest = source.parent / "restored"
with closing(sqlite3.connect(db_path)) as db:
    db.execute("PRAGMA journal_mode=WAL")
    db.execute("PRAGMA wal_autocheckpoint=0")
    db.execute("CREATE TABLE fixture (n INTEGER)")
    db.execute("INSERT INTO fixture VALUES (7)")
    db.commit()
    db.execute("BEGIN IMMEDIATE")
    db.execute("INSERT INTO fixture VALUES (99)")
    assert backup.make_tar_gz(output_filename=output, source_dirs=iter((source, note))) is None
    with tarfile.open(output, "r:gz") as archive:
        assert set(archive.getnames()) == {"assets", "assets/empty", "assets/photo.jpg", "assets/settings.store", "note.txt"}
        assert archive.extractfile("assets/photo.jpg").read() == b"asset"
    assert backup.un_tar_gz(filename=output, dirs=dest) is True
    assert (dest / "note.txt").read_bytes() == b"note"
    with closing(sqlite3.connect(dest / "assets/settings.store")) as restored:
        assert restored.execute("SELECT n FROM fixture").fetchall() == [(7,)]
    db.rollback()
    assert db.execute("SELECT n FROM fixture").fetchall() == [(7,)]
with closing(sqlite3.connect(dest / "assets/settings.store")) as busy:
    busy.execute("PRAGMA journal_mode=WAL")
    busy.execute("BEGIN IMMEDIATE")
    busy.execute("INSERT INTO fixture VALUES (55)")
    assert backup.un_tar_gz(output, dest) is False
    busy.rollback()
    assert busy.execute("SELECT n FROM fixture").fetchall() == [(7,)]
previous = output.read_bytes()
try:
    backup.make_tar_gz(output, [source, source.parent / "missing"])
except FileNotFoundError:
    pass
else:
    raise AssertionError("missing input was archived")
assert output.read_bytes() == previous
assert backup.un_tar_gz(note, dest) is False
assert (dest / "note.txt").read_bytes() == b"note"

old = Path(f"{dialect}.legacy")
old.write_bytes(b"incoming")
target = Path("data") / old
target.write_bytes(b"prior")
assert v1402.rename(old=old) is None
assert v1402.rename(old) is None
assert target.read_bytes() == b"incoming" and not old.exists()
assert [p.read_bytes() for p in target.parent.glob(f"{dialect}.*.legacy")] == [b"prior"]
(source.parent / "verified").write_text(dialect, encoding="utf-8")
