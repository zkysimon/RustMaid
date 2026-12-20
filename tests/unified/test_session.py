"""Offline SDK tests for the canonical application's single authorization."""

import base64
import importlib
import inspect
import socket
import sqlite3
import struct
import sys
import unittest
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, patch

from pyrogram import Client, raw
from pyrogram.session import Session
from pyrogram.storage import SQLiteStorage, Storage
from telethon import types, utils
from telethon.crypto import AuthKey
from telethon.sessions import SQLiteSession, StringSession

ROOT = Path(__file__).resolve().parents[2]
KEY = bytes(range(256))
USER = (1 << 32) + 46
API = 12345
TEST_DC = "149.154.167.40"
PROD_DC = "149.154.167.51"


def package(name):
    module = ModuleType(name)
    module.__path__ = [str(ROOT.joinpath(*name.split(".")))]
    sys.modules[name] = module
    return module


def telethon_string(address=TEST_DC, port=443):
    session = StringSession()
    session.set_dc(2, address, port)
    session.auth_key = AuthKey(data=KEY)
    return session.save()


def telethon_file(path, *, self_marker=True):
    with closing(SQLiteSession(str(path))) as session:
        session.set_dc(2, TEST_DC, 443)
        session.auth_key = AuthKey(data=KEY)
        peers = [types.User(71, access_hash=19, username="fixture")]
        if self_marker:
            # Telethon's own _save_states_and_entities convention.
            peers.append(types.InputPeerUser(0, USER))
        session.process_entities(types.contacts.ResolvedPeer(None, [], peers))
        state = types.updates.State(
            5, 4, datetime.fromisoformat("2000-01-02T00:00:00+00:00"), 3, 2
        )
        session.set_update_state(0, state)
        session.set_update_state(17, state)
        session.save()


async def pyrogram_fixture(path=None, *, key=KEY, test=True):
    storage = SQLiteStorage(
        path.stem if path else "fixture",
        path.parent if path else Path("."),
        in_memory=path is None,
        do_vacuum=False,
    )
    await storage.open()
    try:
        await storage.dc_id(2)
        await storage.api_id(API)
        await storage.server_address(TEST_DC if test else PROD_DC)
        await storage.port(80 if test else 443)
        await storage.test_mode(test)
        await storage.auth_key(key)
        await storage.date(123)
        await storage.user_id(USER)
        await storage.is_bot(False)
        await storage.update_peers([(71, 19, "user", None)])
        await storage.update_usernames([(71, ["fixture"])])
        storage.conn.commit()
        return await storage.export_session_string()
    finally:
        await storage.close()


def self_response(user, is_bot=False):
    return raw.types.users.UserFull(
        full_user=raw.types.UserFull(
            id=user,
            settings=raw.types.PeerSettings(),
            notify_settings=raw.types.PeerNotifySettings(),
            common_chats_count=0,
        ),
        users=[raw.types.User(id=user, first_name="Fixture", is_self=True, bot=is_bot)],
        chats=[],
    )


@contextmanager
def offline_transport(user=USER, *, is_bot=False):
    connect = socket.socket.connect

    def local_only(sock, address):
        # asyncio's Windows event loop creates a loopback socket pair.
        if isinstance(address, tuple) and address[0] not in ("127.0.0.1", "::1"):
            raise AssertionError("Unexpected external connection")
        return connect(sock, address)

    async def reply(query):
        if isinstance(query, raw.functions.users.GetFullUser) and isinstance(
            query.id, raw.types.InputUserSelf
        ):
            return self_response(user, is_bot)
        raise AssertionError(f"Unexpected Telegram RPC {type(query).__name__}")

    with ExitStack() as stack:
        stack.enter_context(patch.object(socket.socket, "connect", new=local_only))
        stack.enter_context(
            patch(
                "pyrogram.client.Auth.create",
                new=AsyncMock(side_effect=AssertionError("new authorization")),
            )
        )
        stack.enter_context(
            patch.object(
                Client, "authorize", new=AsyncMock(side_effect=AssertionError("login"))
            )
        )
        stack.enter_context(
            patch(
                "telethon.client.telegrambaseclient.TelegramBaseClient.__init__",
                side_effect=AssertionError("second Telegram client"),
            )
        )
        start = stack.enter_context(patch.object(Session, "start", new=AsyncMock()))
        stack.enter_context(patch.object(Session, "stop", new=AsyncMock()))
        lookup = stack.enter_context(
            patch.object(Client, "invoke", new=AsyncMock(side_effect=reply))
        )
        yield start, lookup


class UnifiedSessionTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(TemporaryDirectory()))
        self.data = self.root / "data"
        self.data.mkdir()
        self.stack.enter_context(patch.dict(sys.modules))
        for name in tuple(sys.modules):
            if (
                name == "pagermaid"
                or name.startswith("pagermaid.")
                or name == "pagermaid_compat.session"
            ):
                del sys.modules[name]
        package("pagermaid")
        package("pagermaid.utils")
        package("pagermaid.services")
        # The listener extension imports the scheduler and plugin database.
        # These session tests exercise the real client factory and SDK only.
        package("pyromod")
        sys.modules["pyromod.listen"] = ModuleType("pyromod.listen")
        config = ModuleType("pagermaid.config")
        config.DATA_PATH = self.data
        config.config = {}
        self.config = config.Config = SimpleNamespace(
            API_ID=API,
            API_HASH="offline",
            STRING_SESSION=None,
            PROXY=None,
            IPV6=False,
            DEBUG=False,
        )
        sys.modules[config.__name__] = config
        self.raw = config.config
        self.manager = importlib.import_module(
            "pagermaid.utils._session_manager"
        ).SessionFileManager
        sys.modules["pagermaid.utils"].SessionFileManager = self.manager
        self.compat = importlib.import_module("pagermaid_compat.session")

    def client(self):
        # Exercise the canonical Client(**client_session(...), ...) factory.
        sys.modules.pop("pagermaid.services._bot", None)
        client = importlib.import_module("pagermaid.services._bot").bot
        self.addAsyncCleanup(client.storage.close)
        self.addCleanup(client.executor.shutdown)
        return client

    def test_legacy_public_session_api(self):
        module = importlib.import_module("pagermaid.utils._session_manager")
        parameters = inspect.signature(module.TDSession).parameters
        defaults = {
            "dc_id": 0,
            "api_id": 0,
            "test_mode": False,
            "auth_key": b"",
            "date": 0,
            "user_id": 0,
            "is_bot": False,
            "server_address_str": "",
            "port": 443,
        }
        self.assertEqual(list(parameters), list(defaults))
        for name, default in defaults.items():
            parameter = parameters[name]
            self.assertEqual(parameter.kind, inspect.Parameter.KEYWORD_ONLY)
            self.assertEqual(parameter.default, default)
            self.assertIs(parameter.annotation, type(default))
        self.assertEqual(module.TDSession().user_id, 0)
        self.assertEqual(
            tuple(inspect.signature(module.SessionConvert).parameters), ("session",)
        )

        instance = self.manager()
        for name, returns in (
            ("get_session_file_path", "Path"),
            ("get_session_file_path_pyrogram", "Path"),
            ("get_session_file_path_telethon", "Path"),
            ("get_session_file_stem", str),
            ("safe_remove_session", inspect.Signature.empty),
        ):
            with self.subTest(method=name):
                descriptor = inspect.getattr_static(self.manager, name)
                self.assertIs(type(descriptor), staticmethod)
                self.assertIs(getattr(instance, name), descriptor.__func__)
                self.assertIs(getattr(self.manager, name), descriptor.__func__)
                self.assertEqual(
                    inspect.signature(descriptor.__func__),
                    inspect.Signature(return_annotation=returns),
                )
        self.assertEqual(instance.get_session_file_path(), self.manager.SESSION_PATH)
        self.assertEqual(
            instance.get_session_file_stem(), self.manager.SESSION_PATH.stem
        )

    def test_converter_keeps_unknown_owner_and_source_cache(self):
        module = importlib.import_module("pagermaid.utils._session_manager")
        source = self.manager.SESSION_TELETHON_PATH
        telethon_file(source, self_marker=False)
        original = source.read_bytes()
        self.assertEqual(self.manager.get_session_file_path_telethon(), source)
        converter = module.SessionConvert.from_telethon_file(source)
        self.assertIsNone(converter.session.user_id)
        target = self.manager.SESSION_PYROGRAM_PATH
        converter.pyrogram_file(target, api_id=API)
        with closing(sqlite3.connect(target)) as db:
            self.assertEqual(
                db.execute("SELECT user_id, is_bot FROM sessions").fetchone(),
                (None, None),
            )
            self.assertEqual(
                db.execute("SELECT access_hash FROM peers WHERE id=71").fetchone(),
                (19,),
            )
        self.assertEqual(source.read_bytes(), original)

    async def test_current_pyrogram_file_is_used_in_place(self):
        source = self.manager.SESSION_PATH
        await pyrogram_fixture(source)
        with offline_transport() as (start, get_me):
            client = self.client()
            self.assertEqual(self.manager.REAL_SESSION_PATH, source)
            self.assertTrue(await client.connect())
            self.assertTrue(client.test_mode)
            self.assertEqual(await client.storage.api_id(), API)
            self.assertEqual(await client.storage.user_id(), USER)
            self.assertEqual(await client.storage.date(), 123)
            self.assertEqual((await client.storage.get_peer_by_id(71)).access_hash, 19)
            self.assertEqual(client.session.auth_key, KEY)
            get_me.assert_not_awaited()
            start.assert_awaited_once()
            await client.disconnect()
        self.assertEqual(list(self.data.glob("*.session")), [source])

    async def test_old_pyrogram_database_upgrades_a_private_copy(self):
        source = self.manager.SESSION_PYROGRAM_PATH
        await pyrogram_fixture(source)
        with closing(sqlite3.connect(source)) as db, db:
            db.execute("ALTER TABLE sessions DROP COLUMN port")
            db.execute("ALTER TABLE sessions DROP COLUMN server_address")
            db.execute("UPDATE version SET number=6")
        original = source.read_bytes()
        with offline_transport():
            client = self.client()
            self.assertNotEqual(self.manager.REAL_SESSION_PATH, source)
            self.assertTrue(await client.connect())
            self.assertEqual(client.session.auth_key, KEY)
            self.assertEqual(
                (await client.storage.server_address(), await client.storage.port()),
                (TEST_DC, 80),
            )
            self.assertEqual(
                (await client.storage.get_peer_by_username("fixture")).access_hash, 19
            )
            self.assertEqual(
                (await client.storage.version(), await client.storage.date()), (7, 123)
            )
            await client.disconnect()
        self.assertEqual(source.read_bytes(), original)

    async def test_telethon_database_preserves_identity_state_and_originals(self):
        source = self.manager.SESSION_PATH
        telethon_file(source)
        config = self.data / "config.yml"
        config.write_bytes(b"# original settings\n")
        aux = self.data / "data.sqlite"
        with closing(sqlite3.connect(aux)) as db, db:
            db.execute("CREATE TABLE fixture(value)")
        before = {path: path.read_bytes() for path in (source, aux, config)}
        with offline_transport() as (start, get_me):
            client = self.client()
            target = self.manager.SESSION_PYROGRAM_PATH
            self.assertEqual(self.manager.REAL_SESSION_PATH, target)
            with closing(sqlite3.connect(target)) as db:
                self.assertEqual(
                    db.execute("SELECT user_id, is_bot FROM sessions").fetchone(),
                    (USER, None),
                )
            self.assertTrue(await client.connect())
            self.assertEqual(client.session.auth_key, KEY)
            self.assertEqual(
                (await client.storage.server_address(), await client.storage.port()),
                (TEST_DC, 443),
            )
            self.assertTrue(await client.storage.test_mode())
            self.assertEqual((await client.storage.get_peer_by_id(71)).access_hash, 19)
            self.assertEqual((await client.storage.get_update_states(0))[0].pts, 5)
            self.assertEqual(
                (
                    await client.storage.get_update_states(
                        utils.get_peer_id(types.PeerChannel(17))
                    )
                )[0].seq,
                3,
            )
            self.assertEqual(self.compat.legacy_default(), "modify")
            start.assert_awaited_once()
            get_me.assert_awaited_once()
            await client.disconnect()
        for path, content in before.items():
            self.assertEqual(path.read_bytes(), content)
        # A restart can select the migration even when only the unified file is restored.
        source.rename(self.root / "archived.session")
        with offline_transport():
            client = self.client()
            self.assertEqual(self.manager.REAL_SESSION_PATH, target)
            self.assertEqual(self.compat.legacy_default(), "modify")
            self.assertTrue(await client.connect())
            await client.disconnect()

    async def test_historical_converter_owner_is_replaced_before_plugins_start(self):
        telethon_file(self.manager.SESSION_PATH)
        original = self.manager.SESSION_PATH.read_bytes()
        native = self.manager.SESSION_PYROGRAM_PATH
        await pyrogram_fixture(native)
        with closing(sqlite3.connect(native)) as db, db:
            db.execute("UPDATE sessions SET user_id=777000")
        stale = native.read_bytes()
        with offline_transport():
            for _ in range(2):
                client = self.client()
                self.assertNotEqual(self.manager.REAL_SESSION_PATH, native)
                self.assertTrue(await client.connect())
                self.assertEqual(await client.storage.user_id(), USER)
                self.assertEqual(self.compat.legacy_default(), "modify")
                await client.disconnect()
        self.assertEqual(self.manager.SESSION_PATH.read_bytes(), original)
        self.assertEqual(native.read_bytes(), stale)

    async def test_telethon_without_cached_self_never_persists_a_placeholder(self):
        source = self.manager.SESSION_TELETHON_PATH
        telethon_file(source, self_marker=False)
        before = source.read_bytes()
        client = self.client()
        target = self.manager.REAL_SESSION_PATH

        def identity():
            with closing(sqlite3.connect(target)) as db:
                return db.execute("SELECT user_id, is_bot FROM sessions").fetchone()

        self.assertEqual(identity(), (None, None))
        with offline_transport(is_bot=True) as (start, get_me):
            get_me.side_effect = [
                OSError("fixture interruption"),
                self_response(USER, is_bot=True),
            ]
            with self.assertRaises(OSError):
                await client.connect()
            self.assertFalse(client.is_connected)
            self.assertEqual(identity(), (None, None))
            self.assertTrue(await client.connect())
            self.assertEqual(identity(), (USER, 1))
            self.assertEqual(start.await_count, 2)
            await client.disconnect()
        self.assertEqual(source.read_bytes(), before)

    async def test_telethon_strings_keep_endpoint_and_resolve_self_on_the_primary_client(
        self,
    ):
        for address, port, test in (
            (TEST_DC, 443, True),
            (PROD_DC, 80, False),
            ("2001:67c:4e8:f002::e", 443, True),
        ):
            with self.subTest(endpoint=address), offline_transport() as (start, get_me):
                self.config.STRING_SESSION = telethon_string(address, port)
                self.config.IPV6 = ":" in address
                self.assertFalse(
                    hasattr(StringSession(self.config.STRING_SESSION), "user_id")
                )
                client = self.client()
                self.assertIsNone(self.manager.REAL_SESSION_PATH)
                self.assertTrue(await client.connect())
                self.assertEqual(client.session.auth_key, KEY)
                self.assertEqual(
                    (
                        client.session.server_address,
                        client.session.port,
                        client.session.test_mode,
                    ),
                    (address, port, test),
                )
                self.assertEqual(await client.storage.user_id(), USER)
                self.assertEqual(self.compat.legacy_default(), "modify")
                exported = await client.export_session_string()
                check = SQLiteStorage(
                    "check", self.data, session_string=exported, in_memory=True
                )
                await check.open()
                try:
                    self.assertEqual(
                        (await check.user_id(), await check.test_mode()), (USER, test)
                    )
                    self.assertEqual(await check.auth_key(), KEY)
                finally:
                    await check.close()
                start.assert_awaited_once()
                get_me.assert_awaited_once()
                await client.disconnect()
        self.assertFalse(list(self.data.glob("*.session")))

    async def test_custom_telethon_endpoint_confirms_network_on_existing_connection(
        self,
    ):
        self.config.STRING_SESSION = telethon_string("192.0.2.44", 8443)
        client = self.client()
        with offline_transport() as (start, lookup):
            lookup.side_effect = [
                SimpleNamespace(this_dc=2, test_mode=True),
                self_response(USER),
            ]
            self.assertTrue(await client.connect())
            self.assertIsInstance(
                lookup.await_args_list[0].args[0], raw.functions.help.GetConfig
            )
            self.assertTrue(await client.storage.test_mode())
            self.assertEqual(
                (
                    client.session.server_address,
                    client.session.port,
                    client.session.test_mode,
                ),
                ("192.0.2.44", 8443, True),
            )
            start.assert_awaited_once()
            await client.disconnect()

    async def test_pyrogram_current_and_both_historical_strings(self):
        current = await pyrogram_fixture()
        # The SDK only exports the modern format. Its public historical formats
        # create synthetic fixtures for its own backwards-compatible reader.
        for fmt, user in (
            (None, USER),
            (Storage.OLD_SESSION_STRING_FORMAT, 46),
            (Storage.OLD_SESSION_STRING_FORMAT_64, USER),
        ):
            with self.subTest(format=fmt), offline_transport() as (_, get_me):
                if fmt:
                    self.config.STRING_SESSION = (
                        base64.urlsafe_b64encode(
                            struct.pack(fmt, 2, True, KEY, user, False)
                        )
                        .decode()
                        .rstrip("=")
                    )
                else:
                    self.config.STRING_SESSION = current
                client = self.client()
                self.assertTrue(await client.connect())
                self.assertEqual(await client.storage.user_id(), user)
                self.assertEqual(await client.storage.api_id(), API)
                self.assertEqual(
                    (
                        await client.storage.server_address(),
                        await client.storage.port(),
                    ),
                    (TEST_DC, 80),
                )
                self.assertEqual(await client.storage.auth_key(), KEY)
                self.assertEqual(self.compat.legacy_default(), "pyro")
                get_me.assert_not_awaited()
                await client.disconnect()
        self.assertFalse(list(self.data.glob("*.session")))

    async def test_selection_is_exclusive_and_configured_strings_leave_files_untouched(
        self,
    ):
        self.manager.SESSION_PATH.write_bytes(b"unrelated disk session")
        self.config.STRING_SESSION = await pyrogram_fixture()
        first = self.client()
        other = Client(
            api_id=API,
            api_hash="offline",
            **self.compat.client_session(self.config, self.manager),
        )
        with offline_transport():
            self.assertTrue(await first.connect())
            shared_engine = Client(
                "another", api_id=API, api_hash="offline", storage_engine=first.storage
            )
            self.addCleanup(shared_engine.executor.shutdown)
            with self.assertRaisesRegex(RuntimeError, "already in use"):
                await shared_engine.connect()

            with self.assertRaisesRegex(RuntimeError, "using this session"):
                await other.connect()
            with self.assertRaisesRegex(RuntimeError, "using this session"):
                self.compat.client_session(self.config, self.manager)
            self.manager.safe_remove_session()
            await first.disconnect()
            self.assertTrue(await other.connect())
            await other.disconnect()
        self.assertEqual(
            self.manager.SESSION_PATH.read_bytes(), b"unrelated disk session"
        )

    async def test_disappearing_authorized_file_does_not_start_a_fresh_login(self):
        source = self.manager.SESSION_PATH
        await pyrogram_fixture(source)
        client = self.client()
        source.rename(self.root / "saved.session")
        with offline_transport(), self.assertRaises(ValueError):
            await client.connect()
        self.assertFalse(source.exists())

    async def test_malformed_and_conflicting_sources_fail_before_client_construction(
        self,
    ):
        source = self.manager.SESSION_PATH
        string = await pyrogram_fixture()
        for invalid in (
            string + "!",
            string[:-1],
            string + "=!",
            string + " ",
            "1" + "A" * 352,
            base64.urlsafe_b64encode(bytes(271)).decode().rstrip("="),
        ):
            self.config.STRING_SESSION = invalid
            with (
                self.subTest(length=len(invalid)),
                self.assertRaises(ValueError) as error,
            ):
                self.compat.client_session(self.config, self.manager)
            self.assertNotIn(invalid, str(error.exception))
        self.config.STRING_SESSION = None
        source.write_bytes(b"not sqlite")
        with self.assertRaises(ValueError):
            self.compat.client_session(self.config, self.manager)
        self.assertEqual(source.read_bytes(), b"not sqlite")
        source.unlink()
        await pyrogram_fixture(source)
        await pyrogram_fixture(
            self.manager.SESSION_PYROGRAM_PATH, key=bytes(reversed(KEY))
        )
        before = source.read_bytes()
        with self.assertRaisesRegex(ValueError, "Multiple different"):
            self.compat.client_session(self.config, self.manager)
        self.assertEqual(source.read_bytes(), before)
        self.manager.SESSION_PYROGRAM_PATH.unlink()
        with closing(sqlite3.connect(source)) as db, db:
            db.execute(
                "INSERT INTO sessions SELECT 3, server_address, port, api_id, test_mode, auth_key, date,"
                " user_id, is_bot FROM sessions"
            )
        with self.assertRaisesRegex(ValueError, "exactly one"):
            self.compat.client_session(self.config, self.manager)

    async def test_wal_state_is_migrated_and_active_storage_can_be_backed_up(self):
        import os
        import tarfile
        from unittest.mock import Mock

        from pagermaid.common import _backup_redis as redis
        from pagermaid.common._backup_recovery import write_backup

        source = self.manager.SESSION_TELETHON_PATH
        telethon_file(source)
        with closing(sqlite3.connect(source)) as writer:
            writer.execute("PRAGMA journal_mode=WAL")
            writer.execute("PRAGMA wal_autocheckpoint=0")
            writer.execute("UPDATE entities SET hash=987 WHERE id=71")
            writer.commit()
            before = source.read_bytes()
            client = self.client()
            with offline_transport():
                self.assertTrue(await client.connect())
                self.assertEqual(
                    (await client.storage.get_peer_by_id(71)).access_hash, 987
                )
                self.assertEqual(source.read_bytes(), before)
                previous = Path.cwd()
                os.chdir(self.root)
                self.stack.callback(os.chdir, previous)
                Path("plugins").mkdir()
                self.raw["redis"] = {}
                fake = Mock()
                fake.scan_iter.return_value = [b"fixture"]
                fake.mget.return_value = [b"state"]
                with patch.object(redis, "live_client", return_value=fake):
                    write_backup(Path("fixture.tar.gz"))
                with tarfile.open("fixture.tar.gz") as backup:
                    self.assertIn(
                        b'"fixture": "state"',
                        backup.extractfile("data/redis.json").read(),
                    )
                await client.disconnect()

    async def test_modify_redis_restore_replays_on_unified_runtime(self):
        import tarfile
        from io import BytesIO
        from unittest.mock import Mock

        from pagermaid.common import _backup_recovery as recovery
        from pagermaid.common import _backup_redis as redis

        self.raw["redis"] = {}
        archive = self.root / "redis-fixture.tar.gz"
        with tarfile.open(archive, "w:gz") as backup:
            payload = b'{"fixture":"saved"}'
            entry = tarfile.TarInfo("data/redis.json")
            entry.size = len(payload)
            backup.addfile(entry, BytesIO(payload))

        fake = Mock()
        options = {"host": "fixture.invalid", "port": 6379, "db": 14, "password": ""}
        fake.connection_pool.connection_kwargs = options
        fake.mset.side_effect = [ConnectionError("fixture lost reply"), True]
        with (
            patch.object(redis, "live_client", return_value=fake),
            self.assertRaises(ConnectionError),
        ):
            recovery.recover_download(archive, self.root)
        # Recovery precedes config loading. Exercise the production binding
        # reader without requiring a Redis process or an optional driver.
        driver = ModuleType("redis")
        driver.StrictRedis = Mock(return_value=fake)
        backoff = ModuleType("redis.backoff")
        backoff.NoBackoff = Mock()
        retry = ModuleType("redis.retry")
        retry.Retry = Mock()
        with patch.dict(
            sys.modules,
            {"redis": driver, "redis.backoff": backoff, "redis.retry": retry},
        ):
            recovery.replay_pending(self.root)
        self.assertEqual(fake.mset.call_count, 2)
        fake.mset.assert_called_with({"fixture": "saved"})
        self.assertEqual(driver.StrictRedis.call_args.kwargs["host"], options["host"])

    async def test_config_hint_and_configured_redis(self):
        self.raw["git_ssh"] = "https://github.com/TeamPGM/PagerMaid-Modify.git"
        self.compat.client_session(self.config, self.manager)
        self.assertEqual(self.compat.legacy_default(), "modify")
        self.raw["git_source"] = "https://v2.xtaolabs.com/"
        self.assertEqual(self.compat.legacy_default(), "pyro")
        redis = importlib.import_module("pagermaid.common._backup_redis")
        self.assertFalse(redis.configured())
        self.raw["redis"] = {}
        self.assertTrue(redis.configured())


if __name__ == "__main__":
    unittest.main()
