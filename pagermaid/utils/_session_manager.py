"""Local session file discovery and conversion for the single Pyrogram client."""

import asyncio
import ipaddress
import os
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path
from tempfile import TemporaryDirectory

from pydantic import BaseModel, ConfigDict, Field

from pagermaid.common._backup_archive import _sync_directory
from pagermaid.common._backup_sqlite import _snapshot
from pagermaid.config import DATA_PATH

from ._path import safe_remove

_TEST_DC = {1: "149.154.175.10", 2: "149.154.167.40", 3: "149.154.175.117"}
_PROD_DC = {
    1: "149.154.175.53",
    2: "149.154.167.51",
    3: "149.154.175.100",
    4: "149.154.167.91",
    5: "91.108.56.130",
    121: "95.213.217.195",
    203: "91.105.192.100",
}
_TEST_IPV6 = {
    1: "2001:b28:f23d:f001::e",
    2: "2001:67c:4e8:f002::e",
    3: "2001:b28:f23d:f003::e",
}


class TDSession(BaseModel):
    model_config = ConfigDict(hide_input_in_errors=True)
    dc_id: int = 0
    api_id: int = 0
    test_mode: bool = False
    auth_key: bytes = Field(default=b"", repr=False)
    date: int = 0
    user_id: int = 0
    is_bot: bool = False
    server_address_str: str = ""
    port: int = 443

    @property
    def server_address(self):
        if self.server_address_str:
            return self.server_address_str
        return ipaddress.ip_address(
            (_TEST_DC if self.test_mode else _PROD_DC)[self.dc_id]
        )


class _ImportedSession(TDSession):
    # Telethon omits these fields. Readers must explicitly supply each value,
    # including None until the primary client can verify it.
    test_mode: bool | None
    user_id: int | None
    is_bot: bool | None


@contextmanager
def _open_readonly(file):
    uri = Path(file).resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as conn:
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA trusted_schema=OFF")
        conn.execute("PRAGMA query_only=ON")
        conn.execute("BEGIN")
        yield conn


def _one(conn, query):
    rows = conn.execute(query).fetchmany(2)
    if len(rows) != 1:
        raise ValueError("Expected exactly one session and schema version")
    return rows[0]


def _layout(conn):
    columns = [row["name"] for row in conn.execute("PRAGMA table_info(version)")]
    if columns == ["number"]:
        profile, maximum = "pyro", 7
    elif columns == ["version"]:
        profile, maximum = "modify", 8
    else:
        raise ValueError("Unrecognized or ambiguous SQLite session schema")
    version = _one(conn, "SELECT * FROM version")[0]
    if type(version) is not int or not 1 <= version <= maximum:
        raise ValueError("Unsupported SQLite session version")
    return profile, version


def _auth_fields(dc_id, auth_key):
    if type(dc_id) is not int or not 1 <= dc_id <= 255:
        raise ValueError("Invalid session data center")
    if not isinstance(auth_key, bytes) or len(auth_key) != 256 or not any(auth_key):
        raise ValueError("Missing or invalid session authorization")


def _endpoint(address, port):
    if not isinstance(address, str) or type(port) is not int or not 1 <= port <= 65535:
        raise ValueError("Invalid session endpoint")
    try:
        return str(ipaddress.ip_address(address))
    except ValueError:
        raise ValueError("Invalid session endpoint") from None


def telethon_record(dc_id, address, port, auth_key, user_id=None):
    _auth_fields(dc_id, auth_key)
    address = _endpoint(address, port)
    # Both environments use 80 and 443. For a custom or unfamiliar endpoint
    # the connected client asks help.getConfig, which reports the actual mode.
    test_mode = None
    for mode, addresses in (
        (True, _TEST_DC),
        (True, _TEST_IPV6),
        (False, _PROD_DC),
        (False, {2: "2001:67c:4e8:f002::a"}),
    ):
        if address in addresses.values() and dc_id != 121:
            if address != addresses.get(dc_id):
                raise ValueError("Session data center disagrees with its endpoint")
            test_mode = mode
            break
    if user_id is not None and (type(user_id) is not int or user_id <= 0):
        raise ValueError("Invalid cached session account ID")
    return _ImportedSession(
        dc_id=dc_id,
        server_address_str=""
        if test_mode is not None
        and address == (_TEST_DC if test_mode else _PROD_DC).get(dc_id)
        else address,
        port=port,
        test_mode=test_mode,
        auth_key=auth_key,
        user_id=user_id,
        is_bot=None,
    )


def _pyro_record(conn, version, imported):
    row = _one(conn, "SELECT * FROM sessions")
    _auth_fields(row["dc_id"], row["auth_key"])
    user_id, is_bot = row["user_id"], row["is_bot"]
    if not (imported and user_id is None) and (
        type(user_id) is not int or user_id <= 0
    ):
        raise ValueError("Missing or invalid Pyrogram account ID")
    for flag in (row["test_mode"], is_bot):
        if flag not in (0, 1) and not (imported and flag is None):
            raise ValueError("Invalid Pyrogram session flags")
    api_id = row["api_id"] if version >= 3 else None
    if api_id is not None and (
        type(api_id) is not int or not 0 <= api_id <= 0x7FFFFFFF
    ):
        raise ValueError("Invalid Pyrogram API ID")
    if type(row["date"]) is not int:
        raise ValueError("Invalid Pyrogram session date")
    if version >= 7:
        port = row["port"]
        address = _endpoint(row["server_address"], port)
    else:
        addresses = _TEST_DC if row["test_mode"] else _PROD_DC
        if row["dc_id"] not in addresses:
            raise ValueError("No endpoint for this historical session data center")
        address, port = "", (80 if row["test_mode"] else 443)
    record_type = _ImportedSession if imported else TDSession
    return record_type(
        dc_id=row["dc_id"],
        api_id=api_id or 0,
        test_mode=row["test_mode"],
        auth_key=row["auth_key"],
        date=row["date"],
        user_id=user_id,
        is_bot=is_bot,
        server_address_str=address,
        port=port,
    )


def _modify_record(conn):
    row = _one(conn, "SELECT dc_id, server_address, port, auth_key FROM sessions")
    # Telethon saves its own account ID as the access_hash for entity zero.
    # Ordinary cached users cannot identify the owner of the authorization.
    marker = conn.execute("SELECT hash FROM entities WHERE id = 0").fetchall()
    if len(marker) > 1:
        raise ValueError("Ambiguous Telethon account ID")
    return telethon_record(*row, user_id=marker[0][0] if marker else None)


@dataclass
class _LocalSession:
    path: Path
    profile: str
    version: int
    record: TDSession
    imported: bool = False


def _read(file):
    try:
        with _open_readonly(file) as conn:
            profile, version = _layout(conn)
            if profile == "modify":
                return _LocalSession(Path(file), profile, version, _modify_record(conn))
            imported = bool(
                conn.execute(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='pagermaid_session_origin'"
                ).fetchone()
            )
            if (
                imported
                and _one(conn, "SELECT profile FROM pagermaid_session_origin")[0]
                != "modify"
            ):
                raise ValueError("Invalid session origin")
            # Verify the SDK's peer and update tables exist before it opens the
            # live file read/write. Historical v3/v4 files predate update_state.
            conn.execute(
                "SELECT id, access_hash, type, phone_number, last_update_on FROM peers LIMIT 0"
            )
            if version >= 4:
                conn.execute("SELECT id, username FROM usernames LIMIT 0")
            if version >= 5:
                conn.execute("SELECT id, pts, qts, date, seq FROM update_state LIMIT 0")
            return _LocalSession(
                Path(file),
                profile,
                version,
                _pyro_record(conn, version, imported),
                imported,
            )
    except (sqlite3.DatabaseError, IndexError, KeyError):
        raise ValueError("Invalid SQLite session file") from None


@contextmanager
def _exclusive(directory):
    # Keep this inode between starts. Closing the descriptor releases the
    # process lock, including after a crash. The file contains no session data.
    path = directory / ".pagermaid-session.lock"
    with path.open("a+b") as handle:
        try:
            if os.name == "nt":
                import msvcrt

                # Lock beyond EOF so a backup can still read the empty file.
                handle.seek(1 << 30)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            raise RuntimeError(
                "Another PagerMaid client is using this session directory"
            ) from error
        yield


def _local_sdk(function, *args):
    # The SDK exposes its local SQLite serializers as coroutines. The factory
    # is synchronous and may be imported on a caller's already-running loop.
    with ThreadPoolExecutor(max_workers=1) as worker:
        return worker.submit(lambda: asyncio.run(function(*args))).result()


async def _set_record(storage, record):
    await storage.dc_id(record.dc_id)
    await storage.server_address(str(record.server_address))
    await storage.port(record.port)
    await storage.api_id(record.api_id)
    await storage.test_mode(record.test_mode)
    await storage.auth_key(record.auth_key)
    await storage.date(record.date)
    await storage.is_bot(record.is_bot)
    await storage.user_id(record.user_id)


def _copy_telethon_cache(source, destination, record):
    from telethon import types, utils

    with _open_readonly(source) as reader, destination:
        # Read the caches in the same snapshot as their authorization.
        current = _modify_record(reader)
        if (current.auth_key, current.dc_id, current.server_address, current.port) != (
            record.auth_key,
            record.dc_id,
            record.server_address,
            record.port,
        ):
            raise ValueError("The source authorization changed during migration")
        destination.execute(
            "CREATE TABLE pagermaid_session_origin (profile TEXT PRIMARY KEY)"
        )
        destination.execute("INSERT INTO pagermaid_session_origin VALUES ('modify')")
        # Older Telethon schemas had no timestamp on cached entities.
        columns = {
            item["name"] for item in reader.execute("PRAGMA table_info(entities)")
        }
        date = "date" if "date" in columns else "NULL"
        rows = reader.execute(
            f"SELECT id, hash, username, phone, {date} FROM entities WHERE id != 0"
        )
        peer_types = {
            types.PeerUser: "user",
            types.PeerChat: "group",
            types.PeerChannel: "channel",
        }
        for peer_id, access_hash, username, phone, updated in rows:
            _, peer = utils.resolve_id(peer_id)
            kind = peer_types[peer]
            destination.execute(
                "INSERT INTO peers(id, access_hash, type, phone_number, last_update_on) VALUES (?, ?, ?, ?, ?)",
                (peer_id, access_hash, kind, phone, updated or 0),
            )
            if username:
                destination.execute(
                    "INSERT INTO usernames(id, username) VALUES (?, ?)",
                    (peer_id, username),
                )
        if reader.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='update_state'"
        ).fetchone():
            # Telethon indexes a channel state by its positive channel ID.
            # Pyrogram uses Telegram's marked peer ID for a channel state.
            for channel_id, pts, qts, date, seq in reader.execute(
                "SELECT id, pts, qts, date, seq FROM update_state"
            ):
                peer_id = (
                    utils.get_peer_id(types.PeerChannel(channel_id))
                    if channel_id > 0
                    else channel_id
                )
                destination.execute(
                    "INSERT INTO update_state(id, pts, qts, date, seq) VALUES (?, ?, ?, ?, ?)",
                    (peer_id, pts, qts, date, seq),
                )


async def _prepare_file(staged, record, source):
    from pyrogram.storage import SQLiteStorage

    if record is None:
        _snapshot(source, staged)
        staged.chmod(0o600)
    storage = SQLiteStorage(staged.stem, staged.parent, do_vacuum=False)
    try:
        await storage.open()
        if record is not None:
            await _set_record(storage, record)
            if source is not None:
                _copy_telethon_cache(source, storage.conn, record)
    finally:
        with suppress(RuntimeError):
            await storage.close()


def _publish_file(target, *, record=None, source=None, expected_key=None):
    if target.exists() or target.is_symlink():
        raise FileExistsError("Session destination already exists")
    with TemporaryDirectory(dir=target.parent) as scratch:
        staged = Path(scratch) / "converted.session"
        _local_sdk(_prepare_file, staged, record, source)
        result = _read(staged)
        if expected_key is not None and result.record.auth_key != expected_key:
            raise ValueError("The source authorization changed during migration")
        staged.chmod(0o600)
        # Same filesystem, complete SQLite image, exclusive publication.
        if os.name == "nt":
            os.rename(staged, target)
        else:
            os.link(staged, target)
        _sync_directory(target.parent)


class SessionConvert:
    """Historical local conversion API, using the native SDK or the v7 SQLite helper."""

    PYROGRAM_VERSION = 3
    TELETHON_VERSION = 7

    def __init__(self, session: TDSession):
        self.session = session
        self._telethon_source = None

    @staticmethod
    def _is(file, profile):
        if not Path(file).is_file():
            return False
        try:
            with _open_readonly(file) as conn:
                return _layout(conn)[0] == profile
        except (ValueError, sqlite3.DatabaseError):
            return False

    @staticmethod
    def is_telethon_file(file: "Path") -> bool:
        return SessionConvert._is(file, "modify")

    @staticmethod
    def is_pyrogram_file(file: "Path") -> bool:
        return SessionConvert._is(file, "pyro")

    @classmethod
    def from_pyrogram_file(cls, file) -> "SessionConvert":
        source = _read(file)
        if source.profile != "pyro":
            raise ValueError("Expected a Pyrogram session")
        return cls(source.record)

    @classmethod
    def from_telethon_file(cls, file) -> "SessionConvert":
        source = _read(file)
        if source.profile != "modify":
            raise ValueError("Expected a Telethon session")
        converter = cls(source.record)
        converter._telethon_source = source.path
        return converter

    def telethon_file(self, file):
        # Keep the historical explicit export available without ever connecting
        # a second Telegram client. Telethon upgrades this v7 database on open.
        schema = """
            CREATE TABLE version (version INTEGER PRIMARY KEY);
            CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, server_address TEXT,
                                   port INTEGER, auth_key BLOB, takeout_id INTEGER);
            CREATE TABLE entities (id INTEGER PRIMARY KEY, hash INTEGER NOT NULL,
                                   username TEXT, phone INTEGER, name TEXT, date INTEGER);
            CREATE TABLE sent_files (md5_digest BLOB, file_size INTEGER, type INTEGER,
                id INTEGER, hash INTEGER, PRIMARY KEY(md5_digest, file_size, type));
            CREATE TABLE update_state (id INTEGER PRIMARY KEY, pts INTEGER, qts INTEGER, date INTEGER, seq INTEGER);
        """
        s = self.session
        with closing(sqlite3.connect(file)) as conn, conn:
            conn.executescript("BEGIN IMMEDIATE;\n" + schema)
            conn.execute("INSERT INTO version VALUES (7)")
            conn.execute(
                "INSERT INTO sessions VALUES (?, ?, ?, ?, NULL)",
                (s.dc_id, str(s.server_address), s.port, s.auth_key),
            )
            if s.user_id:
                conn.execute(
                    "INSERT INTO entities(id, hash) VALUES (0, ?)", (s.user_id,)
                )
        return file

    def pyrogram_file(self, file, **kwargs):
        record = self.session.model_copy(
            update={
                name: kwargs[name]
                for name in ("api_id", "user_id", "is_bot")
                if name in kwargs
            }
        )
        _publish_file(Path(file), record=record, source=self._telethon_source)
        return True


class SessionFileManager:
    SESSION_PATH = DATA_PATH / "pagermaid.session"
    SESSION_TELETHON_PATH = DATA_PATH / "pagermaid_telethon.session"
    SESSION_PYROGRAM_PATH = DATA_PATH / "pagermaid_pyrogram.session"
    REAL_SESSION_PATH = None
    _in_memory = False

    @classmethod
    def select_pyrogram(cls, api_id):
        """Return the active path, validated record, and evidence of Modify origin."""
        preferred = cls.SESSION_PYROGRAM_PATH
        upgraded = preferred.with_name("pagermaid_unified.session")
        files = []
        for path in dict.fromkeys(
            (upgraded, preferred, cls.SESSION_PATH, cls.SESSION_TELETHON_PATH)
        ):
            if not path.exists():
                if path.is_symlink() or any(
                    Path(str(path) + suffix).exists() for suffix in ("-wal", "-journal")
                ):
                    raise ValueError(
                        "Session file is missing but its link or journal exists"
                    )
                continue
            if not path.is_file():
                raise ValueError("Expected a regular SQLite session file")
            files.append(_read(path))

        if not files:
            return cls.SESSION_PATH, None, False

        records = [item.record for item in files]
        if (
            len({(record.auth_key, record.dc_id) for record in records}) > 1
            or len(
                {record.test_mode for record in records if record.test_mode is not None}
            )
            > 1
        ):
            raise ValueError(
                "Multiple different Telegram authorizations in the session directory"
            )
        # The historical converter wrote Telegram's service-account ID into
        # its named output. With the matching Telethon authorization present,
        # leave that file untouched and import the real identity and caches.
        historical = None
        if any(item.profile == "modify" for item in files):
            historical = next(
                (
                    item
                    for item in files
                    if item.path == preferred
                    and item.profile == "pyro"
                    and item.record.user_id == 777000
                ),
                None,
            )
        candidates = [item for item in files if item is not historical]
        owner_ids = {
            item.record.user_id
            for item in candidates
            if item.record.user_id is not None
        }
        if len(owner_ids) > 1:
            raise ValueError("Conflicting account IDs in the session directory")
        native = next((item for item in candidates if item.profile == "pyro"), None)
        active = native or candidates[0]
        record = active.record
        generic = next(
            (item for item in candidates if item.path == cls.SESSION_PATH), None
        )
        origin = (
            active.imported
            or active.profile == "modify"
            or historical is not None
            or bool(generic and generic.profile == "modify")
        )
        if native and active.version == 7:
            return active.path, record, origin

        # The original and its committed WAL pages stay intact. Only a
        # complete SDK-created or SDK-upgraded database becomes visible.
        target = preferred if not preferred.exists() else upgraded
        if target.exists():
            raise ValueError("No unoccupied destination for the converted session")
        if native:
            _publish_file(target, source=active.path, expected_key=record.auth_key)
        else:
            record.api_id = api_id
            _publish_file(target, record=record, source=active.path)
        return target, record, origin

    @staticmethod
    def get_session_file_path() -> "Path":
        return SessionFileManager.get_session_file_path_pyrogram()

    @staticmethod
    def get_session_file_stem() -> str:
        return SessionFileManager.get_session_file_path().stem

    @staticmethod
    def get_session_file_path_pyrogram() -> "Path":
        manager = SessionFileManager
        if manager._in_memory:
            return manager.SESSION_PATH
        if manager.REAL_SESSION_PATH is None:
            from pagermaid.config import Config

            if Config.STRING_SESSION:
                return manager.SESSION_PATH
            with _exclusive(manager.SESSION_PATH.parent):
                manager.REAL_SESSION_PATH, _, _ = manager.select_pyrogram(Config.API_ID)
        return manager.REAL_SESSION_PATH or manager.SESSION_PATH

    @staticmethod
    def get_session_file_path_telethon() -> "Path":
        """Locate a historical file for offline tools without creating another session."""
        for path in (
            SessionFileManager.SESSION_TELETHON_PATH,
            SessionFileManager.SESSION_PATH,
        ):
            if SessionConvert.is_telethon_file(path):
                return path
        raise ValueError("No local Telethon session file")

    @staticmethod
    def safe_remove_session():
        path = SessionFileManager.REAL_SESSION_PATH
        if path is not None and not SessionFileManager._in_memory:
            safe_remove(path)
