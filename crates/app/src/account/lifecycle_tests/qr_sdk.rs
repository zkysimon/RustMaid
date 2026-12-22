//! Real worker, pinned SDK clients, authenticated native HTTP console and
//! account lifecycle. Only the Telegram session's network boundary is scripted.
use super::*;
use crate::{admin_http, application::Runtime, instance::Instance};
use pagermaid_legacy_client::LegacyClient;
use std::{env, fs, path::PathBuf};

pub(super) fn sdk_reply(action: &Action) -> Result<Value> {
    ensure!(action.op == "raw", "unexpected SDK action");
    // Layer 233 updates.GetState, users.GetFullUser(self) and users.GetUsers([self]).
    let tl = match action.extra["tl"].as_str() {
        Some("KojU7Q==") => "PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA",
        Some("GFkPtj+xwfc=") => "LhVtO/0qDLkAAAAAAAAAACoAAAAAAAAA90F39AAAAAAMLGKZAAAAAAAAAAAVxLUcAAAAABXEtRwBAAAAg8y4sQMEAAAAAAAAKgAAAAAAAAADAAAAAAAAAAdGaXh0dXJl",
        Some("SKWRDRXEtRwBAAAAP7HB9w==") => "FcS1HAEAAACDzLixAwQAAAAAAAAqAAAAAAAAAAMAAAAAAAAAB0ZpeHR1cmU=",
        _ => bail!("unexpected SDK request during login"),
    };
    Ok(json!({"tl":tl}))
}

const PLUGIN: &str = r#"
import asyncio
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase
import sys

def offline(event, args):
    if event in ("socket.connect", "socket.sendto"):
        target = args[-1]
        if isinstance(target, tuple) and target[0] not in ("127.0.0.1", "::1"):
            raise AssertionError("External connections are disabled in the offline QR fixture")
sys.addaudithook(offline)
from httpx2 import AsyncClient
from pagermaid.listener import listener
from pagermaid.services import bot
from pagermaid.version import pgm_telethon
from pyromod.methods import sign_in_qrcode as sdk
from pyrogram.types import User as PyroUser
from telethon.types import User as ModifyUser

async def exercise():
    check = TestCase()
    with check.assertRaisesRegex(RuntimeError, "login_console"):
        await sdk.start_client(bot)
    if not pgm_telethon:
        from pagermaid import _bridge
        from pyrogram.errors import BadRequest
        with check.assertRaises(PermissionError):
            await _bridge.wire.action({"op":"account.migrate_to_dc", "chat_id":0, "message_id":None,
                                       "text":"", "extra":{"dc_id":4}})
        old = await bot.storage.dc_id()
        with check.assertRaises(BadRequest):
            await sdk.migrate_to_dc(bot, dc_id=3)
        assert await bot.storage.dc_id() == old
        assert await sdk.migrate_to_dc(bot, dc_id=4) is None
        assert await bot.storage.dc_id() == 4

    async with AsyncClient(base_url=BASE, trust_env=False) as http:
        answers = iter(["wrong fixture", "correct fixture"])
        async def read(prompt, *, hide):
            assert hide
            return next(answers)
        visible, released = asyncio.Event(), asyncio.Event()
        async def wait_for_scan(url):
            assert url == "tg://login?token=offline"
            visible.set()
            try:
                await asyncio.Future()
            finally:
                released.set()
        console = SimpleNamespace(http=http, read=read, show_qr=wait_for_scan)
        binding = sdk.login_console.set(console)
        try:
            with check.assertRaises(PermissionError):
                await sdk.authorize_by_qrcode(bot)
            response = await http.post("/pagermaid/api/login", json={"password": "test-console-key-for-qr"})
            assert response.json()["status"] == 0
            task = asyncio.create_task(sdk.authorize_by_qrcode(bot))
            await asyncio.wait_for(visible.wait(), 5)
            task.cancel()
            with check.assertRaises(asyncio.CancelledError):
                await task
            assert released.is_set()

            shown = []
            async def show_qr(url):
                assert url == "tg://login?token=offline"
                shown.append(True)
            console.show_qr = show_qr
            user = await sdk.authorize_by_qrcode(bot)
            assert isinstance(user, ModifyUser if pgm_telethon else PyroUser)
            assert user.id == 42 and shown == [True]
            assert next(answers, None) is None
            started = await sdk.start_client(bot)
            if pgm_telethon:
                assert started is None and bot.is_connected()
            else:
                assert started is bot and bot.me.id == 42 and bot.is_initialized
        finally:
            sdk.login_console.reset(binding)
@listener(command="qr_sdk")
async def probe(message):
    from contextlib import redirect_stdout, redirect_stderr
    from io import StringIO
    import logging
    output = StringIO()
    handler = logging.StreamHandler(output)
    log = logging.getLogger()
    log.addHandler(handler)
    try:
        with redirect_stdout(output), redirect_stderr(output):
            await exercise()
    finally:
        log.removeHandler(handler)
    assert all(marker not in output.getvalue() for marker in (
        "tg://login?token=offline", "wrong fixture", "correct fixture"
    )), "Login printed private data"
    Path("qr-sdk-complete").touch()
"#;

async fn exercise(dialect: &str, program: &Path) -> Result<()> {
    let mut fixture = Fixture::open(None).await?;
    let root = fixture.directory.path();
    let instance = Instance::open(root)?;
    let runtime = Runtime::open(instance, None, fixture.account.clone())?;
    let address = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?;
    fs::write(root.join("data/config.yml"), format!(
        "qrcode_login: true\nweb_interface:\n  enable: true\n  host: 127.0.0.1\n  port: {}\n  secret_key: test-console-key-for-qr\n", address.port()
    ))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        json!({"probe":dialect}).to_string(),
    )?;
    fs::write(
        root.join("plugins/probe.py"),
        format!("BASE = 'http://{address}'\n{PLUGIN}"),
    )?;
    let qr = || LoginState::Qr {
        url: "tg://login?token=offline".into(),
        expires: i32::MAX,
    };
    {
        let mut server = fixture.server.lock().unwrap();
        server.sdk_fixture = true;
        server.logins.extend([
            ("qr", Ok(qr())), // cancelled display
            ("qr", Ok(LoginState::Expired)),
            ("qr", Ok(qr())),
            (
                "qr",
                Ok(LoginState::PasswordRequired {
                    hint: Some("fixture hint".into()),
                }),
            ),
            ("password", Err(TransportError::InvalidPassword)),
            ("password", Ok(LoginState::Authorized)),
        ]);
    }
    let web = {
        let runtime = runtime.clone();
        let account = fixture.account.clone();
        tokio::spawn(
            async move { admin_http::serve(runtime.root(), runtime.clone(), account).await },
        )
    };
    let account = fixture.account.clone();
    let worker = LegacyClient::start(program, root, move |action| {
        let account = account.clone();
        async move { account.invoke(action).await.map_err(|e| e.to_string()) }
    })
    .await?;
    let reg = worker
        .registrations()
        .iter()
        .find(|r| r.plugin == "probe" && r.command.as_deref() == Some("qr_sdk"))
        .context("login probe registration missing")?;
    let prefix = ",";
    let event: Event = serde_json::from_value(json!({
        "id":1, "sender_id":42, "chat_id":42, "outgoing":true,"text":format!("{prefix}qr_sdk")
    }))?;
    let result = tokio::time::timeout(
        Duration::from_secs(25),
        worker.dispatch_matched(
            &reg.plugin,
            &reg.handler,
            &event,
            Some(prefix),
            Some("qr_sdk"),
        ),
    )
    .await;
    worker.shutdown().await?;
    runtime.stop_web();
    web.await??;
    result??;
    ensure!(
        root.join("qr-sdk-complete").exists(),
        "SDK login probe did not complete"
    );
    assert!(fixture.server.lock().unwrap().logins.is_empty());
    assert_eq!(fixture.account.active_owner()?, 42);
    assert_eq!(fixture.event().await?.sender_id, 42);
    assert_eq!(
        fixture
            .server
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|&&op| op == "start")
            .count(),
        1
    );
    fixture.account.close().await
}

#[tokio::test]
#[ignore = "requires the optional legacy worker and pinned Python SDKs"]
async fn both_workers_sign_in_on_one_native_account() -> Result<()> {
    let program = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or(
            env::current_exe()?
                .parent()
                .context("test executable parent")?
                .parent()
                .context("cargo target directory")?
                .join(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX)),
        );
    for dialect in ["pyro", "modify"] {
        exercise(dialect, &program)
            .await
            .with_context(|| format!("{dialect} QR login"))?;
    }
    Ok(())
}
