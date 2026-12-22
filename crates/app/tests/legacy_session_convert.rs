//! Exercise the historical synchronous SessionConvert API inside real SDK callbacks.
use std::{env, fs, path::PathBuf, time::Duration};

use anyhow::{ensure, Context, Result};
use serde_json::json;
use tokio::{process::Command, time::timeout};

// The two plugin entrypoints import the same API from opposite historical paths.
const PLUGIN: &str = r#"
import asyncio
import inspect
import sqlite3
import sys
import traceback
from contextlib import asynccontextmanager, closing
from datetime import datetime, timezone
from pathlib import Path
from typing import get_type_hints

from pagermaid.listener import listener
from pyrogram.storage import SQLiteStorage
from telethon import types, utils
from telethon.crypto import AuthKey
from telethon.sessions import SQLiteSession

PATTERN = bytes(range(256))
OWNER = (1 << 32) + 46
API = 12345
TEST_DC = "149.154.167.40"
PROD_DC = "149.154.167.51"
CHANNEL = utils.get_peer_id(types.PeerChannel(17))
DATE = datetime(2000, 1, 2, tzinfo=timezone.utc)

if DIALECT == "pyro":
    # Shared by both plugins for the lifetime of this disposable worker.
    # Windows asyncio may create a loopback socket pair when it starts a loop.
    def forbid_remote(event, args):
        if event in ("socket.connect", "socket.sendto"):
            address = args[-1]
            if isinstance(address, tuple) and address[0] not in ("127.0.0.1", "::1"):
                Path("external-socket-attempt").touch()
                raise AssertionError("unexpected external connection")

    sys.addaudithook(forbid_remote)


def check_signatures():
    assert inspect.signature(SessionConvert).parameters["session"].annotation is TDSession
    assert isinstance(vars(SessionConvert)["is_pyrogram_file"], staticmethod)
    predicate = inspect.signature(SessionConvert.is_pyrogram_file)
    assert predicate.parameters["file"].annotation == "Path" and predicate.return_annotation is bool
    assert isinstance(vars(SessionConvert)["from_telethon_file"], classmethod)
    assert inspect.signature(SessionConvert.from_telethon_file).return_annotation == "SessionConvert"
    assert get_type_hints(SessionConvert.is_pyrogram_file) == {"file": Path, "return": bool}
    assert get_type_hints(SessionConvert.from_telethon_file) == {"return": SessionConvert}
    writer = inspect.signature(SessionConvert.pyrogram_file)
    assert writer.parameters["kwargs"].kind is inspect.Parameter.VAR_KEYWORD


class PluginConvert(SessionConvert):
    def __init__(self, session):
        super().__init__(session)
        assert self.session is session
        self.plugin_record = session


@asynccontextmanager
async def open_pyrogram(path):
    storage = SQLiteStorage(path.stem, path.parent, do_vacuum=False)
    await storage.open()
    try:
        yield storage
    finally:
        await storage.close()


def check_collision(write, target, expected=FileExistsError):
    before = target.read_bytes()
    try:
        write(target)
    except expected:
        pass
    else:
        raise AssertionError("accepted an existing session destination")
    assert target.read_bytes() == before, "changed an existing destination"


async def pyro_to_telethon(folder):
    source = folder / "native-pyro.session"
    target = folder / "export-telethon.session"
    async with open_pyrogram(source) as db:
        await db.dc_id(2)
        await db.server_address(PROD_DC)
        await db.port(80)
        await db.test_mode(False)
        await db.api_id(API)
        await db.user_id(OWNER)
        await db.is_bot(True)
        await db.date(123)
        await db.auth_key(PATTERN)

    before = source.read_bytes()
    assert SessionConvert.is_pyrogram_file(source)
    assert not SessionConvert.is_telethon_file(source)
    converter = PluginConvert.from_pyrogram_file(source)
    record = converter.plugin_record
    assert isinstance(record, TDSession) and record.auth_key == PATTERN
    assert (record.dc_id, str(record.server_address), record.port) == (2, PROD_DC, 80)
    assert record.test_mode is False
    assert (record.api_id, record.user_id, record.is_bot, record.date) == (API, OWNER, True, 123)

    assert converter.telethon_file(target) is target
    assert converter.is_telethon_file(target)
    assert not converter.is_pyrogram_file(target)
    with closing(SQLiteSession(str(target))) as db:
        assert (db.dc_id, db.server_address, db.port) == (2, PROD_DC, 80)
        assert db.auth_key.key == PATTERN
        assert db.get_entity_rows_by_id(0) == (0, OWNER)
    imported = SessionConvert.from_telethon_file(target).session
    assert (imported.test_mode, imported.user_id, imported.is_bot) == (False, OWNER, None)
    # The original Telethon writer raises OperationalError at CREATE TABLE on a collision.
    check_collision(converter.telethon_file, target, (FileExistsError, sqlite3.OperationalError))
    assert source.read_bytes() == before, "changed the Pyrogram source"


def make_telethon(source, address, port):
    with closing(SQLiteSession(str(source))) as db:
        db.set_dc(2, address, port)
        db.auth_key = AuthKey(data=PATTERN)
        # Neither the cached user nor the channel identifies the session owner.
        db.process_entities([
            types.User(71, access_hash=19, username="fixture"), types.InputPeerChannel(17, 37)
        ])
        # Telethon keys channel state by the bare ID. Pyrogram keys it by the marked ID.
        for peer_id, pts in [(0, 5), (17, 11)]:
            db.set_update_state(peer_id, types.updates.State(pts, 4, DATE, 3, 2))
        db.save()


async def check_cache(db):
    user = await db.get_peer_by_username("fixture")
    channel = await db.get_peer_by_id(CHANNEL)
    assert (user.user_id, user.access_hash) == (71, 19)
    assert (channel.channel_id, channel.access_hash) == (17, 37)
    states = {(s.id, s.pts, s.qts, s.date, s.seq) for s in await db.get_update_states()}
    date = int(DATE.timestamp())
    assert states == {(0, 5, 4, date, 3), (CHANNEL, 11, 4, date, 3)}, "lost peer update state"


async def telethon_to_pyro(folder, address, port, mode):
    source = folder / "native-telethon.session"
    make_telethon(source, address, port)
    before = source.read_bytes()
    converter = PluginConvert.from_telethon_file(source)
    record = converter.plugin_record
    assert record.auth_key == PATTERN and record.test_mode is mode
    assert (record.dc_id, str(record.server_address), record.port) == (2, address, port)
    assert record.user_id is None and record.is_bot is None

    for name, overrides, (api_id, owner, is_bot) in [
        ("unknown", {"api_id": None}, (None, None, None)),
        ("specified", dict(api_id=API, user_id=OWNER, is_bot=False), (API, OWNER, False)),
        ("numeric", dict(api_id="1.2345e4", user_id=str(OWNER), is_bot="0.0"), (API, OWNER, False)),
    ]:
        target = folder / f"{name}.session"
        assert converter.pyrogram_file(file=target, **overrides) is True
        async with open_pyrogram(target) as db:
            assert await db.auth_key() == PATTERN
            assert (await db.dc_id(), await db.server_address(), await db.port()) == (2, address, port)
            assert await db.test_mode() == mode
            assert (await db.api_id(), await db.user_id(), await db.is_bot()) == (api_id, owner, is_bot)
            await check_cache(db)
        # The public reader exposes a NULL API ID as 0 and preserves unknown owner/bot flags.
        reopened = SessionConvert.from_pyrogram_file(target).session
        assert reopened.test_mode is mode
        assert (reopened.api_id, reopened.user_id, reopened.is_bot) == (api_id or 0, owner, is_bot)
        check_collision(converter.pyrogram_file, target)
    assert (record.api_id, record.user_id, record.is_bot) == (0, None, None), "overrides mutated the converter"
    assert source.read_bytes() == before, "changed the Telethon source"


async def verify_conversions():
    from plugins.pyro_probe import SessionConvert as PyroConvert

    assert asyncio.get_running_loop().is_running()
    assert SessionConvert is Alias is PyroConvert
    assert (SessionConvert.PYROGRAM_VERSION, SessionConvert.TELETHON_VERSION) == (3, 7)
    manual = TDSession(dc_id=2)
    assert SessionConvert(session=manual).session is manual
    root = Path(f"{DIALECT} 会话 %23")
    root.mkdir()
    await pyro_to_telethon(root)
    for name, address, port, mode in [
        ("test", TEST_DC, 443, True),
        ("custom", "192.0.2.44", 8443, None),
    ]:
        folder = root / name
        folder.mkdir()
        await telethon_to_pyro(folder, address, port, mode)
    # Resolving forward references can populate an empty function globals dict.
    # Exercise the public file operations while that instrumentation has yet to run.
    check_signatures()


@listener(command="sessionconvert_probe_" + DIALECT)
async def probe(message):
    try:
        await verify_conversions()
    except Exception as error:
        # Identify a failing assertion without printing SDK objects or session contents.
        site = traceback.extract_tb(error.__traceback__)[-1]
        raise AssertionError(
            f"{DIALECT} {site.name} line {site.lineno} raised {type(error).__name__}"
        ) from None
    with open("verified.log", "a", encoding="utf-8") as log:
        print(DIALECT, message.id, file=log)
"#;

#[tokio::test]
#[ignore = "requires the optional legacy host and the two pinned Telegram SDKs"]
async fn legacy_session_convert_reopens_both_sdk_formats_offline() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    fs::create_dir(root.join("plugins"))?;
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )?;
    let public = "pagermaid.utils";
    let manager = "pagermaid.utils._session_manager";
    for (dialect, first, second) in [("pyro", public, manager), ("modify", manager, public)] {
        let source = format!(
            "from {first} import SessionConvert, TDSession\n\
             from {second} import SessionConvert as Alias\n\
             DIALECT = {dialect:?}\n{PLUGIN}"
        );
        fs::write(root.join(format!("plugins/{dialect}_probe.py")), source)?;
    }

    let events = root.join("events.ndjson");
    let responses = root.join("responses.ndjson");
    let commands = [",sessionconvert_probe_pyro", ",sessionconvert_probe_modify"];
    let updates: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(i, text)| {
            json!({"id":i+1,"chat_id":101,"sender_id":101,"outgoing":true,"text":text}).to_string()
        })
        .collect();
    fs::write(&events, updates.join("\n"))?;
    fs::write(&responses, "")?;

    let app = env::var_os("PAGERMAID_TEST_APP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_rustmaid")));
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app.with_file_name(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX))
        });
    let output = timeout(
        Duration::from_secs(60),
        Command::new(app)
            .env_remove("PYTHONOPTIMIZE")
            .arg("--root")
            .arg(root)
            .arg("--legacy-host")
            .arg(worker)
            .arg("replay")
            .arg(events)
            .arg("--responses")
            .arg(responses)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("SessionConvert replay timed out")??;
    ensure!(
        !root.join("external-socket-attempt").exists(),
        "worker attempted external socket I/O"
    );
    ensure!(
        output.stdout.is_empty(),
        "replay emitted a transport action"
    );
    ensure!(
        output.status.success(),
        "replay {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
            .replace(root.to_string_lossy().as_ref(), "<instance>")
    );
    let verified = fs::read_to_string(root.join("verified.log"))
        .context("neither SDK callback completed the conversion checks")?;
    assert_eq!(verified.lines().collect::<Vec<_>>(), ["pyro 1", "modify 2"]);
    println!("Pyro and Modify reopened both session formats, preserved sources and channel state, and made zero external connections or replay actions.");
    Ok(())
}
