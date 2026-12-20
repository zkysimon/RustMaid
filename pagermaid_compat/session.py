"""Select and load one existing authorization on PagerMaid's Pyrogram client."""

import asyncio
import base64
import re
import sqlite3
import struct
import sys
from contextlib import suppress
from pathlib import Path

from pyrogram.storage import SQLiteStorage
from pyrogram.storage.sqlite_storage import PROD, TEST
from telethon.sessions import StringSession

_profile = None
_READ = object()


def legacy_default():
    """Default dialect for a plugin which cannot itself be identified."""
    if _profile is not None:
        return _profile
    raw = getattr(sys.modules.get("pagermaid.config"), "config", {})
    source = str(raw.get("git_source", "")).lower().rstrip("/")
    repo = str(raw.get("git_ssh", "")).lower().rstrip("/").removesuffix(".git")
    modify = (
        repo.endswith("/teampgm/pagermaid-modify")
        or source == "https://v1.xtaolabs.com"
        or "/teampgm/pagermaid_plugins/" in source + "/"
    )
    pyro = (
        repo.endswith("/teampgm/pagermaid-pyro")
        or source == "https://v2.xtaolabs.com"
        or "/teampgm/pagermaid_plugins_pyro/" in source + "/"
    )
    return "modify" if modify and not pyro else "pyro"


async def _pyrogram_string(value, api_id):
    from pagermaid.utils._session_manager import _auth_fields

    storage = SQLiteStorage("decode", Path("."), session_string=value, in_memory=True)
    try:
        await storage.open()
        _auth_fields(await storage.dc_id(), await storage.auth_key())
        if await storage.dc_id() not in (TEST if await storage.test_mode() else PROD):
            raise ValueError("Unknown data center")
        if (await storage.user_id() or 0) <= 0:
            raise ValueError("Missing account ID")
        old = len(value) in (
            storage.SESSION_STRING_SIZE,
            storage.SESSION_STRING_SIZE_64,
        )
        if not old and await storage.export_session_string() != value:
            raise ValueError("Non-canonical Pyrogram session")
        # A native session may predate api_id, even after being exported in the
        # current format. load_session uses the configured application in that case.
        if not await storage.api_id():
            await storage.api_id(api_id)
        if not 0 < await storage.api_id() <= 0x7FFFFFFF:
            raise ValueError("Invalid API ID")
        # Re-export old strings: this pinned SDK's legacy decoder leaves the
        # address and port at the DC 2 production defaults.
        normalized = await storage.export_session_string()
        return normalized, bool(await storage.test_mode())
    finally:
        with suppress(RuntimeError):
            await storage.close()


def _string_source(value, api_id):
    from pagermaid.utils._session_manager import _local_sdk, telethon_record

    try:
        if not isinstance(value, str) or len(value) > 400:
            raise ValueError
        if value.startswith("1") and len(value) in (353, 369):
            session = StringSession(value)
            if not session.auth_key or session.save() != value:
                raise ValueError
            record = telethon_record(
                session.dc_id,
                session.server_address,
                session.port,
                session.auth_key.key,
            )
            record.api_id = api_id
            return None, record, record.test_mode

        if not re.fullmatch(r"[A-Za-z0-9_-]+={0,2}", value):
            raise ValueError
        unpadded = value.rstrip("=")
        padded = unpadded + "=" * (-len(unpadded) % 4)
        decoded = base64.b64decode(padded, altchars=b"-_", validate=True)
        if ("=" in value and value != padded) or base64.urlsafe_b64encode(
            decoded
        ).decode() != padded:
            raise ValueError
        # The two boolean fields in both legacy SDK formats are single bytes.
        legacy_sizes = (
            SQLiteStorage.SESSION_STRING_SIZE,
            SQLiteStorage.SESSION_STRING_SIZE_64,
        )
        if len(unpadded) in legacy_sizes and (
            decoded[1] not in (0, 1) or decoded[-1] not in (0, 1)
        ):
            raise ValueError
        normalized, test_mode = _local_sdk(_pyrogram_string, unpadded, api_id)
        return normalized, None, test_mode
    except (
        ValueError,
        TypeError,
        KeyError,
        IndexError,
        OverflowError,
        struct.error,
        sqlite3.Error,
    ):
        # SDK and validation exceptions must not disclose a credential.
        raise ValueError("Invalid or unsupported STRING_SESSION") from None


class _SessionStorage(SQLiteStorage):
    """One native SQLite storage engine, optionally seeded from a Telethon string."""

    def __init__(
        self, path, *, string=None, telethon=None, verify_owner=False, expected_key=None
    ):
        super().__init__(
            path.stem,
            path.parent,
            session_string=string,
            in_memory=string is not None or telethon is not None,
        )
        self.expected_key = expected_key
        self.directory = path.parent
        self.telethon = telethon
        self.verify_owner = verify_owner
        self.lease = None
        self.opening_task = None
        self.pending_owner = False

    def _primary(self):
        # The factory publishes the singleton before its asynchronous startup.
        # Never import or construct another client to resolve an account ID.
        factory = sys.modules.get("pagermaid.services._bot")
        client = getattr(factory, "bot", None)
        return client if client is not None and client.storage is self else None

    async def open(self):
        from pagermaid.utils._session_manager import _exclusive, _read, _set_record

        # The SDK can retry load_session after an interrupted connect.
        if self.lease is not None:
            client = self._primary()
            other_task = (
                self.opening_task is not asyncio.current_task()
                and not self.opening_task.done()
            )
            if client is None or client.is_connected or other_task:
                raise RuntimeError("Session storage is already in use")
            await self.close()
        lease = _exclusive(self.directory)
        lease.__enter__()
        self.lease = lease
        self.opening_task = asyncio.current_task()
        try:
            if (
                self.expected_key is not None
                and _read(self.database).record.auth_key != self.expected_key
            ):
                raise ValueError("The selected session changed before connecting")
            await super().open()
            if self.telethon is not None:
                await _set_record(self, self.telethon)
            self.pending_owner = self.verify_owner
        except BaseException:
            await self.close()
            raise

    async def close(self):
        try:
            if self.lease is not None:
                with suppress(RuntimeError):
                    await super().close()
                self.conn = None
        finally:
            if self.lease is not None:
                self.lease.__exit__(None, None, None)
                self.lease = None
                self.opening_task = None

    async def test_mode(self, value=_READ):
        if value is not _READ:
            return await super().test_mode(value)
        mode = await super().test_mode()
        # A Telethon endpoint without a recorded environment must connect to
        # its exact address before help.getConfig can confirm the network.
        return False if self.pending_owner and mode is None else mode

    async def is_bot(self, value=_READ):
        if value is not _READ:
            return await super().is_bot(value)
        result = await super().is_bot()
        # None tells Client.load_session to replace the authorization.
        return False if self.pending_owner and result is None else result

    async def user_id(self, value=_READ):
        if value is not _READ:
            return await super().user_id(value)
        stored = await super().user_id()
        if not self.pending_owner:
            return stored

        client = self._primary()
        if client is None:
            raise RuntimeError(
                "Imported session must be opened by the PagerMaid service client"
            )
        if not client.is_connected:
            # Only for load_session's 'is None' test. Zero means unresolved
            # and is never written to the file or exported as an account ID.
            return stored or 0
        # Client.connect asks for user_id again immediately after connecting
        # with this storage's existing key, before choosing any login flow.
        try:
            mode = await super().test_mode()
            if mode is None:
                from pyrogram.raw.functions.help import GetConfig

                config = await client.invoke(GetConfig())
                if (
                    config.this_dc != await self.dc_id()
                    or type(config.test_mode) is not bool
                ):
                    raise ValueError(
                        "Telegram did not confirm the imported data center"
                    )
                mode = config.test_mode
            me = await client.get_me()
            if type(me.id) is not int or me.id <= 0:
                raise ValueError("Telegram did not return the session account")
            with self.conn:
                self.conn.execute(
                    "UPDATE sessions SET user_id=?, is_bot=?, test_mode=?",
                    (me.id, bool(me.is_bot), mode),
                )
            client.test_mode = client.session.test_mode = bool(mode)
            self.pending_owner = False
            return me.id
        except BaseException:
            with suppress(ConnectionError):
                await client.disconnect()
            raise

    async def export_session_string(self):
        if self.pending_owner:
            raise ValueError("Session identity has not been verified")
        return await super().export_session_string()


def client_session(config, manager):
    """Return session kwargs for the sole Pyrogram Client, before its construction."""
    global _profile
    from pagermaid.utils._session_manager import _exclusive

    path = manager.SESSION_PATH
    value = config.STRING_SESSION
    with _exclusive(path.parent):
        if value is not None and value != "":
            # Both legacy applications explicitly selected the environment
            # string over any local session file. Keep it memory-only.
            string, telethon, test_mode = _string_source(value, config.API_ID)
            storage = _SessionStorage(
                path,
                string=string,
                telethon=telethon,
                verify_owner=telethon is not None,
            )
            manager._in_memory = True
            manager.REAL_SESSION_PATH = None
            _profile = "modify" if telethon is not None else "pyro"
        else:
            path, record, modify = manager.select_pyrogram(config.API_ID)
            storage = _SessionStorage(
                path,
                verify_owner=modify,
                expected_key=record.auth_key if record else None,
            )
            test_mode = record.test_mode if record is not None else False
            manager._in_memory = False
            manager.REAL_SESSION_PATH = path
            _profile = "modify" if modify else None
    kwargs = {"name": path.stem, "workdir": path.parent, "storage_engine": storage}
    if test_mode:
        kwargs["test_mode"] = True
    return kwargs
