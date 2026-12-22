//! Merged WebLogin lifecycle exercised by two legacy plugins through the Rust replay CLI.
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tokio::{process::Command, time::timeout};

// Both plugin scopes import the public API independently. The merged Modify import is an
// alias of the canonical Pyro module, although the Modify plugin's own bot is Telethon.
const IMPORTS: &str = r#"
import asyncio
import inspect
import sys
import traceback
from importlib import import_module
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase

from pagermaid.hook import Hook
from pagermaid.listener import listener
from pagermaid.services import bot as plugin_bot
from pyrogram import Client
from pyrogram.types import User

result = Path(DIALECT + ".result")
if DIALECT == "modify":
    def offline(event, args):
        if event in ("socket.connect", "socket.sendto"):
            address = args[-1]
            if isinstance(address, tuple) and address[0] not in ("127.0.0.1", "::1"):
                Path("external-socket-attempt").touch()
                raise AssertionError("unexpected external connection")
    sys.addaudithook(offline)

try:
    from pagermaid.web.api.web_login import WebLogin, web_login
    from pagermaid.web.api import web_login as module
except ImportError as exc:
    result.write_text(f"{type(exc).__name__}: {exc.name}", encoding="utf-8")
    raise

async def verify(check):
    try:
        assert import_module("pagermaid.web.api.web_login") is module
        assert type(web_login) is WebLogin is module.WebLogin and web_login is module.web_login
        assert isinstance(module.bot, Client)
        assert callable(module.load_all) and callable(module.lang) and callable(module.logs.info)
        assert str(inspect.signature(WebLogin)) == "()"
        methods = ["__init__", "connect", "init", "has_login", "init_bot"]
        if DIALECT == "pyro":
            methods.append("initialize")
        for name in methods:
            static = name in {"has_login", "init_bot", "initialize"}
            descriptor = inspect.getattr_static(WebLogin, name)
            assert isinstance(descriptor, staticmethod) == static, name
            assert not isinstance(descriptor, classmethod), name
            method = getattr(WebLogin, name)
            assert (method.__module__, method.__qualname__) == (module.__name__, f"WebLogin.{name}")
            assert str(inspect.signature(method)) == ("()" if static else "(self)"), name
            assert inspect.iscoroutinefunction(method) == (name not in {"has_login", "__init__"}), name
        await check()
    except BaseException as exc:
        # Report the failing assertion without logging SDK data or plugin configuration.
        site = traceback.extract_tb(exc.__traceback__)[-1]
        result.write_text(f"{type(exc).__name__} in {site.name} at {site.lineno}", encoding="utf-8")
        raise
    result.write_text("ok", encoding="utf-8")
"#;

const MODIFY: &str = r#"
from telethon import TelegramClient

calls = []
gate = None

@Hook.load_success()
async def loaded():
    calls.append("load")
    if gate is not None:
        entered, resume = gate
        entered.set()
        await resume.wait()

async def init_from_modify(entered):
    entered.set()
    return await web_login.init()

@listener(command="verify_cached_login")
async def probe(message):
    async def cached():
        assert isinstance(plugin_bot, TelegramClient) and plugin_bot is not module.bot
        owner = module.bot.me
        assert isinstance(owner, User) and web_login.has_login()
        assert await web_login.init() is None and module.bot.me is owner and calls == []
    await verify(cached)
"#;

const PYRO: &str = r#"
from plugins import modify_probe as modify
from pyrogram.errors import SessionRevoked

@Hook.on_startup()
async def started():
    modify.calls.append("startup")

def hooks(*expected):
    assert modify.calls == list(expected), (modify.calls, expected)
    modify.calls.clear()

def no_login():
    assert module.bot.me is None and WebLogin.has_login() is False

async def blocked_init(cancel):
    entered, resume = asyncio.Event(), asyncio.Event()
    modify.gate = entered, resume
    first = asyncio.create_task(web_login.init())
    tasks = [first]
    try:
        await asyncio.wait_for(entered.wait(), 8)
        assert isinstance(module.bot.me, User) and module.bot.me.first_name == "Fixture"
        if cancel:
            first.cancel()
            with TestCase().assertRaises(asyncio.CancelledError):
                await first
        else:
            attempted = asyncio.Event()
            second = asyncio.create_task(modify.init_from_modify(attempted))
            tasks.append(second)
            await attempted.wait()
            assert not second.done(), "Modify returned before Pyro's startup completed"
            resume.set()
            assert await asyncio.gather(*tasks) == [None, None]
    finally:
        resume.set()
        modify.gate = None
        await asyncio.gather(*tasks, return_exceptions=True)

async def exercise():
    bot = module.bot
    assert module is modify.module and web_login is modify.web_login and WebLogin is modify.WebLogin
    assert bot is plugin_bot
    fresh = WebLogin()
    assert fresh is not web_login
    for login in (fresh, web_login):
        assert (login.is_authorized, login.need_password, login.password_hint) == (False, False, "")
    hooks("load", "startup")

    await bot.disconnect()  # Drop the identity supplied by the synthetic outgoing event.
    no_login()
    assert await WebLogin.initialize() is None  # Disconnected.
    assert await web_login.init() is None and web_login.is_authorized is False
    no_login()
    assert await web_login.connect() is None and web_login.is_authorized is False  # Already connected.
    await bot.disconnect()
    assert await web_login.connect() is None and web_login.is_authorized is True
    no_login()
    hooks()

    with TestCase().assertRaises(SessionRevoked):
        await web_login.init()
    no_login()
    assert web_login.is_authorized is False
    hooks()
    await bot.disconnect()  # Retry after the synthetic session is authorized again.
    with TestCase().assertRaisesRegex(RuntimeError, "fixture start"):
        await web_login.init()
    no_login()
    hooks()

    await bot.storage.is_bot(True)
    bot.takeout = True  # For a bot, skip InitTakeoutSession even when takeout is requested.
    with TestCase().assertRaises(SystemExit) as refused:
        await web_login.init()
    assert refused.exception.code == 0
    no_login()
    hooks()
    await bot.storage.is_bot(False)
    bot.takeout = False

    await blocked_init(cancel=True)  # Cancel real load_all while the load-success hook is waiting.
    no_login()
    hooks("load")
    bot.takeout = True
    await blocked_init(cancel=False)
    hooks("load", "startup")
    assert bot.takeout_id == 17
    bot.takeout, bot.takeout_id = False, None
    owner = bot.me
    assert owner.id == 101 and web_login.has_login() is True
    assert await web_login.init() is None and bot.me is owner
    assert await WebLogin.initialize() is None  # Already initialized.
    hooks()
    assert await WebLogin.init_bot() is None
    hooks("load", "startup")

    def challenge(hint, retry):
        return web_login._password_required(SimpleNamespace(hint=hint), retry)

    assert challenge(None, False) == {"status": 2, "msg": "需要密码", "content": ""}
    assert web_login.need_password and web_login.password_hint == ""
    assert challenge("first", False)["content"] == "first"
    assert challenge("retry", True) == {"status": 2, "msg": "密码错误", "content": "retry"}
    assert web_login.password_hint == "first"

    await bot.disconnect()
    bot.me = owner  # A cached identity skips even connect() on a disconnected transport.
    assert await web_login.init() is None and bot.me is owner and not bot.is_connected
    bot.me = None
    hooks()
    with TestCase().assertRaises(RuntimeError):
        await web_login._finish()
    no_login()
    assert web_login.need_password and web_login.password_hint == "first"
    hooks()
    await bot.disconnect()
    assert await web_login._finish() == {"status": 0, "msg": "登录成功"}
    assert web_login.has_login() and isinstance(bot.me, User) and bot.me.id == 101
    assert web_login.need_password is False and web_login.password_hint == ""
    hooks("load", "startup")

@listener(command="exercise_login")
async def probe(message):
    await verify(exercise)
"#;

fn raw(query: &str, reply: &str) -> Value {
    json!({"expect":{"op":"raw","extra":{"tl":query}},"value":{"tl":reply}})
}

fn failure(request: &Value, reason: &str) -> Value {
    json!({"expect":request["expect"],"error":reason})
}

fn responses() -> Vec<Value> {
    let account = |op: &str, state: &str, connected: bool, authorized: bool| {
        json!({"expect":{"op":op},"value":{
            "state":state,"connected":connected,"authorized":authorized,
            "initialized":state=="running","self_id":authorized.then_some(101)
        }})
    };
    let pause = account("account.disconnect", "paused", false, false);
    let waiting = account("account.connect", "unauthorized", true, false);
    let connect = account("account.connect", "connected", true, true);
    let start = account("account.start", "running", true, true);

    // Pinned layer 233 encodings: updates.GetState and users.GetFullUser(InputUserSelf).
    // Both users.UserFull replies contain id=101, first_name="Fixture"; only the second is a bot.
    let state_reply = "PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA";
    let state = raw("KojU7Q==", state_reply);
    let me = "GFkPtj+xwfc=";
    let human = "LhVtO/0qDLkAAAAAAAAAAGUAAAAAAAAA90F39AAAAAAMLGKZAAAAAAAAAAAVxLUcAAAAABXEtRwBAAAAg8y4sQMEAAAAAAAAZQAAAAAAAAADAAAAAAAAAAdGaXh0dXJl";
    let user = raw(me, human);
    let bot = raw(me, "LhVtO/0qDLkAAAAAAAAAAGUAAAAAAAAA90F39AAAAAAMLGKZAAAAAAAAAAAVxLUcAAAAABXEtRwBAAAAg8y4sQNEAAAAAAAAZQAAAAAAAAADAAAAAAAAAAdGaXh0dXJlAQAAAA==");
    let mut script = vec![
        pause.clone(),
        waiting.clone(),
        pause.clone(),
        connect.clone(),
    ];
    script.extend([
        state.clone(),
        failure(&user, "rpc error 401: SESSION_REVOKED"),
    ]);
    script.extend([pause.clone(), connect.clone()]);
    script.extend([
        state.clone(),
        user.clone(),
        failure(&start, "fixture start"),
    ]);
    script.extend([state.clone(), bot]);
    // Cancel during load_all, after the parent acknowledges account.start.
    script.extend([state.clone(), user.clone(), start.clone()]);
    // The retry acquires takeout 17 and wraps both reads with InvokeWithTakeout.
    // The prior start succeeded, so this retry skips initialization.
    script.extend([
        raw("sOrzjgAAAAA=", "AUW6TREAAAAAAAAA"),
        raw("Lv2prBEAAAAAAAAAKojU7Q==", state_reply),
        raw("Lv2prBEAAAAAAAAAGFkPtj+xwfc=", human),
    ]);
    // _finish fails on a denied connection, then really initializes the new identity.
    script.extend([pause.clone(), waiting, pause, connect, state, user, start]);
    script
}

fn legacy_app(root: &Path) -> Command {
    let app = env::var_os("PAGERMAID_TEST_APP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_rustmaid")));
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app.with_file_name(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX))
        });
    let mut command = Command::new(app);
    command
        .env_remove("PYTHONOPTIMIZE")
        .arg("--root")
        .arg(root)
        .arg("--legacy-host")
        .arg(worker)
        .kill_on_drop(true);
    command
}

#[tokio::test]
#[ignore = "requires the optional legacy host and the two pinned Telegram SDKs"]
async fn legacy_web_login_retries_and_serializes_real_plugin_startup() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    fs::create_dir(root.join("plugins"))?;
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )?;
    for (dialect, plugin) in [("pyro", PYRO), ("modify", MODIFY)] {
        let source = format!("DIALECT = {dialect:?}\n{IMPORTS}\n{plugin}");
        fs::write(root.join(format!("plugins/{dialect}_probe.py")), source)?;
    }
    let events = root.join("events.ndjson");
    let replies = root.join("responses.ndjson");
    let commands = [",exercise_login", ",verify_cached_login"];
    let updates: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(i, command)| {
            json!({"id":i+1,"chat_id":101,"sender_id":101,"outgoing":true,"text":command})
                .to_string()
        })
        .collect();
    fs::write(&events, updates.join("\n"))?;
    let script = responses();
    fs::write(
        &replies,
        script
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )?;

    let output = timeout(
        Duration::from_secs(60),
        legacy_app(root)
            .arg("replay")
            .arg(events)
            .arg("--responses")
            .arg(replies)
            .output(),
    )
    .await
    .context("WebLogin replay timed out")??;
    let results = ["pyro", "modify"].map(|dialect| {
        fs::read_to_string(root.join(format!("{dialect}.result")))
            .unwrap_or_else(|_| "probe did not finish".into())
    });
    ensure!(
        !root.join("external-socket-attempt").exists(),
        "worker attempted external socket I/O"
    );
    let actions = String::from_utf8(output.stdout)?.lines().count();
    ensure!(
        output.status.success() && results == ["ok", "ok"],
        "WebLogin replay {}; Pyro = {}, Modify = {}; {actions}/{} scripted actions",
        output.status,
        results[0],
        results[1],
        script.len()
    );
    // The CLI also checks the entire ordered request stream and rejects extra or missing calls.
    assert_eq!(actions, script.len());
    println!("Both plugin dialects matched {actions} scripted actions. Concurrent init completed one load and one startup hook.");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the optional legacy host and its pinned dependencies"]
async fn user_model_requires_keyword_password_in_both_dialects() -> Result<()> {
    const PROBE: &str = r#"
from inspect import signature
from pathlib import Path
from unittest import TestCase
from pydantic import BaseModel, ValidationError
from pagermaid.version import pgm_telethon
from pagermaid.web.api import web_login
from pagermaid.web.api.web_login import UserModel

assert UserModel is web_login.UserModel
assert UserModel.__module__ == "pagermaid.web.api.web_login"
assert UserModel.__bases__ == (BaseModel,)
assert str(signature(UserModel)) == "(*, password: str) -> None"
assert UserModel.model_json_schema()["required"] == ["password"]

for value in ("", "  模拟 input  "):
    model = UserModel(password=value)
    assert model.password == value
    assert model.model_dump() == {"password": value}

case = TestCase()
with case.assertRaises(TypeError):
    UserModel("positional")
for payload, reason in (({}, "missing"), ({"password": None}, "string_type")):
    with case.assertRaises(ValidationError) as failure:
        UserModel(**payload)
    error, = failure.exception.errors()
    assert (error["loc"], error["type"]) == (("password",), reason)

dialect = "modify" if pgm_telethon else "pyro"
Path(dialect + ".model-id").write_text(str(id(UserModel)), encoding="ascii")
"#;
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    let plugins = root.join("plugins");
    fs::create_dir(&plugins)?;
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"model_modify":"modify","model_pyro":"pyro"}"#,
    )?;
    for name in ["model_modify.py", "model_pyro.py"] {
        fs::write(plugins.join(name), PROBE)?;
    }
    let output = timeout(
        Duration::from_secs(60),
        legacy_app(root).args(["apt", "status", "--json"]).output(),
    )
    .await
    .context("UserModel plugin discovery timed out")??;
    let inventory: Value = serde_json::from_slice(&output.stdout)
        .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
    ensure!(
        output.status.success(),
        "UserModel probes failed: {}",
        inventory["load_errors"]
    );
    assert_eq!(
        fs::read_to_string(root.join("modify.model-id"))?,
        fs::read_to_string(root.join("pyro.model-id"))?
    );
    Ok(())
}

const HTML_PROBE: &str = r#"
from inspect import iscoroutine, iscoroutinefunction, signature
from pathlib import Path
from unittest.mock import patch
from httpx2 import ASGITransport, AsyncClient
from pagermaid.listener import listener
from pagermaid.version import pgm_telethon
from starlette.responses import HTMLResponse

probe_name = "login_html_modify_probe" if pgm_telethon else "login_html_pyro_probe"

async def check_page(module, getter, read_template):
    name = f"get_{PAGE}"
    cache = f"{PAGE}_html"
    assert module.__name__ == getter.__module__ == f"pagermaid.web.api.{PAGE}"
    assert getattr(module, name) is getter
    assert getter.__name__ == getter.__qualname__ == name
    assert iscoroutinefunction(getter) and str(signature(getter)) == "()"
    assert getter.__annotations__ == {}

    # Only the template reader sees edits made after the plugin imported the endpoint.
    template = Path("pagermaid/web/html") / f"{PAGE}.html"
    template.write_text("edited after import", encoding="utf-8")
    assert read_template() == "edited after import"
    page = await getter()
    assert type(page) is str and page is getattr(module, cache)
    pending = getter()
    assert iscoroutine(pending)
    with patch.object(module, cache, "<p>replacement</p>"):
        assert await pending == "<p>replacement</p>"

    async def serve(scope, receive, send):
        assert (scope["method"], scope["path"]) == ("GET", f"/{PAGE}")
        await HTMLResponse(await getter())(scope, receive, send)

    async with AsyncClient(transport=ASGITransport(app=serve), trust_env=False) as client:
        response = await client.get(f"http://testserver/{PAGE}")
    assert response.status_code == 200
    assert response.headers["content-type"] == "text/html; charset=utf-8"
    assert int(response.headers["content-length"]) == len(page.encode("utf-8"))
    dialect = "modify" if pgm_telethon else "pyro"
    Path(dialect + ".body").write_bytes(response.content)
"#;

const INSTANCE_HTML: &str = "<!doctype html>\r\n<p>登录 · café &amp; tea</p>\r\n";

async fn replay_login_pages(
    page: &str,
    probe: &str,
    bundled: &str,
    instance_templates: &[Option<&str>],
) -> Result<()> {
    let source = format!("PAGE = {page:?}\n{HTML_PROBE}\n{probe}");
    for &template in instance_templates {
        let instance = tempfile::tempdir()?;
        let root = instance.path();
        let plugins = root.join("plugins");
        let templates = root.join("pagermaid/web/html");
        fs::create_dir_all(&templates)?;
        fs::create_dir(&plugins)?;
        fs::create_dir(root.join("data"))?;
        if let Some(text) = template {
            fs::write(templates.join(format!("{page}.html")), text)?;
        }
        fs::write(
            root.join("data/plugin_dialects.json"),
            r#"{"page_pyro":"pyro","page_modify":"modify"}"#,
        )?;
        for name in ["page_pyro.py", "page_modify.py"] {
            fs::write(plugins.join(name), &source)?;
        }
        let events = root.join("events.ndjson");
        let replies = root.join("empty.ndjson");
        fs::write(
            &events,
            r#"{"id":1,"chat_id":101,"sender_id":101,"outgoing":true,"text":",login_html_pyro_probe"}
{"id":2,"chat_id":101,"sender_id":101,"outgoing":true,"text":",login_html_modify_probe"}"#,
        )?;
        fs::write(&replies, b"")?;
        let output = timeout(
            Duration::from_secs(60),
            legacy_app(root)
                .arg("replay")
                .arg(events)
                .arg("--responses")
                .arg(replies)
                .output(),
        )
        .await
        .context("login page replay timed out")??;
        ensure!(
            output.status.success(),
            "{page} replay failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(output.stdout.is_empty(), "unexpected replay action");
        let expected = template.unwrap_or(bundled).replace("\r\n", "\n");
        for dialect in ["pyro", "modify"] {
            let body = fs::read(root.join(format!("{dialect}.body")))
                .with_context(|| format!("{dialect} did not finish the {page} probe"))?;
            ensure!(
                body == expected.as_bytes(),
                "{dialect} returned a different {page} HTML body"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the legacy SDKs and Starlette for the in-memory HTML response"]
async fn get_web_login_serves_cached_html_in_both_dialects() -> Result<()> {
    const PROBE: &str = r#"
from pagermaid.web.api import web_login as module
from pagermaid.web.api.web_login import get_web_login
from pagermaid.web.html import get_web_login_html

@listener(command=probe_name)
async def probe(message):
    await check_page(module, get_web_login, get_web_login_html)
"#;
    replay_login_pages(
        "web_login",
        PROBE,
        include_str!("../../../pagermaid/web/html/web_login.html"),
        &[None, Some(INSTANCE_HTML)],
    )
    .await?;
    println!(
        "Both dialects returned HTTP 200 and exact UTF-8 bodies for bundled and instance HTML."
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the legacy SDKs and Starlette for the in-memory HTML response"]
async fn get_web_login_passkey_serves_cached_html() -> Result<()> {
    const PROBE: &str = r#"
from pagermaid.web.api.web_login_passkey import get_web_login_passkey
from pagermaid.web.api import web_login_passkey as module
from pagermaid.web.api.web_login import get_web_login
from pagermaid.web.html import get_web_login_passkey_html

@listener(command=probe_name)
async def probe(message):
    assert await get_web_login_passkey() != await get_web_login()
    if pgm_telethon:
        from plugins import page_pyro
        assert module is page_pyro.module
        assert get_web_login_passkey is page_pyro.get_web_login_passkey
    await check_page(module, get_web_login_passkey, get_web_login_passkey_html)
"#;
    replay_login_pages(
        "web_login_passkey",
        PROBE,
        include_str!("../../../pagermaid/web/html/web_login_passkey.html"),
        &[None, Some(INSTANCE_HTML), Some("")],
    )
    .await
}
