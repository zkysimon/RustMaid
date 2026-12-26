//! Drives the real CPython executable. Set VIRTUAL_ENV to the optional SDK
//! installation and run cargo test -p pagermaid-legacy-host -- --ignored.
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[path = "fixtures/edited_wait.rs"]
mod edited_wait;
#[path = "fixtures/update.rs"]
mod update;

struct Worker {
    child: Child,
    input: Option<ChildStdin>,
    frames: Receiver<String>,
}

impl Worker {
    fn start(root: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pagermaid-legacy-host"))
            .args(["--root"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let input = child.stdin.take();
        let (send, frames) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            frames,
        }
    }

    fn send(&mut self, value: Value) {
        let input = self.input.as_mut().unwrap();
        serde_json::to_writer(&mut *input, &value).unwrap();
        writeln!(input).unwrap();
        input.flush().unwrap();
    }

    fn receive(&self) -> Value {
        self.frame(Duration::from_secs(30))
    }

    fn ready(&self) -> Value {
        self.frame(Duration::from_secs(120))
    }

    fn frame(&self, timeout: Duration) -> Value {
        let line = self
            .frames
            .recv_timeout(timeout)
            .expect("missing worker frame");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-protocol stdout {line:?}: {e}"))
    }

    fn close(&mut self) {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "unexpected worker exit {status}");
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("worker did not stop on EOF");
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires the two pinned layer-233 SDKs and legacy service dependencies"]
fn multiplexes_native_callbacks_and_conversations() {
    let directory = tempfile::tempdir().unwrap();
    let plugins = directory.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::write(
        plugins.join("edited.py"),
        include_bytes!("fixtures/edited.py"),
    )
    .unwrap();
    fs::write(
        plugins.join("conversation.py"),
        include_bytes!("fixtures/conversation.py"),
    )
    .unwrap();
    fs::write(
        plugins.join("offline.py.disabled"),
        "raise AssertionError()",
    )
    .unwrap();

    let mut worker = Worker::start(directory.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready");
    let rows = ready["registrations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let dispatch = |id: u64, plugin: &str, event: Value| {
        let row = rows.iter().find(|row| row["plugin"] == plugin).unwrap();
        json!({"type":"dispatch","id":id,"plugin":plugin,"handler":row["handler"],"event":event})
    };
    let edited = json!({"id":7,"chat_id":-1000000000500i64,"sender_id":42,"outgoing":true,
        "text":"probe","kind":"edited","topic_id":17});
    // A boxed Telegram update with a bold entity which the normalized Event cannot express.
    let original = json!({"id":8,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"start","kind":"message",
        "raw":{"tl":"/QorH9O5AHaCAQAAAAAAAAgAAAAiF1FZKgAAAAAAAACaAcY2ewAAAAAAAADoAwAABXN0YXJ0AAAVxLUcAQAAAMkLYb0AAAAABQAAAAQAAAABAAAA",
        "users":["g8y4sQMEAAAAAAAAKgAAAAAAAAAfAgAAAAAAAAVPd25lcgAA"],
        "chats":["VvLLQQAAAAB7AAAAAAAAAAZTdHVkaW8AHAHBNwIAAADoAwAAAQAAAA=="],"self_id":42}});

    worker.send(dispatch(1, "edited", edited.clone()));
    worker.send(dispatch(2, "conversation", original));
    let calls = [worker.receive(), worker.receive()];
    // Both callbacks are suspended in the SDK while the real asyncio loop is healthy.
    worker.send(json!({"type":"ping","id":100}));
    assert_eq!(
        worker.receive(),
        json!({"type":"result","id":100,"actions":[],"stop":false})
    );
    for call in calls.iter().rev() {
        assert_eq!(call["type"], "rpc", "{call}");
        assert_eq!(call["action"]["op"], "raw");
        let id = &call["id"];
        let reply = match call["action"]["extra"]["tl"].as_str().unwrap() {
            "axj5xA==" => json!({"type":"rpc_result","id":id,
                "error":{"code":400,"message":"MESSAGE_ID_INVALID","method":"help.getConfig"}}),
            "KojU7Q==" => {
                json!({"type":"rpc_result","id":id,"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}})
            }
            other => panic!("unexpected SDK request {other}"),
        };
        worker.send(reply);
    }
    // The Pyromod wait was registered before this secondary-DC call was sent.
    let secondary = worker.receive();
    assert_eq!(secondary["type"], "rpc", "{secondary}");
    assert_eq!(secondary["action"]["extra"]["dc_id"], 4);
    assert_eq!(secondary["action"]["extra"]["tl"], "KojU7Q==");
    worker.send(json!({"type":"rpc_result","id":secondary["id"],"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
    let answer = json!({"id":9,"chat_id":-123,"sender_id":77,"text":"answer",
        "raw":{"tl":"/QorH9O5AHYAAQAAAAAAAAkAAAAiF1FZTQAAAAAAAACaAcY2ewAAAAAAAADpAwAABmFuc3dlcgAFAAAAAQAAAA==","self_id":42}});
    worker.send(json!({"type":"observe","id":3,"packet_id":700,"event":answer}));
    let responses = [worker.receive(), worker.receive(), worker.receive()];
    for id in [2, 3] {
        assert!(
            responses
                .iter()
                .any(|v| v["type"] == "result" && v["id"] == id),
            "{responses:?}"
        );
    }
    let barrier = responses.iter().find(|r| r["type"] == "rpc").unwrap();
    worker.send(json!({"type":"rpc_result","id":barrier["id"],"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
    worker.send(json!({"type":"observe","id":6,"packet_id":700,"event":answer}));
    let duplicate = worker.receive();
    assert_eq!(duplicate["type"], "result", "{duplicate}");
    assert_eq!(duplicate["id"], 6);
    worker.send(json!({"type":"observe","id":7,"packet_id":701,"event":answer}));
    let mut responses = [worker.receive(), worker.receive()];
    responses.sort_by_key(|r| r["id"].as_u64());
    for (id, response) in [1, 7].into_iter().zip(responses) {
        assert_eq!(response["type"], "result", "{response}");
        assert_eq!(response["id"], id);
        assert_eq!(response["stop"], false);
        assert_eq!(response["actions"], json!([]));
    }

    worker.send(dispatch(4, "edited", edited.clone()));
    let rpc = worker.receive();
    worker.send(json!({"type":"rpc_result","id":rpc["id"],"value":{"tl":""}}));
    let failed = worker.receive();
    assert_eq!(failed["type"], "error");
    assert_eq!(failed["id"], 4);
    assert!(failed["error"].as_str().unwrap().contains("truncated TL"));

    // Cancel a live callback, then deliver a late RPC result. Neither it nor
    // a redundant cancellation may produce a second terminal response.
    assert_eq!(ready["cancel_callback_v1"], true);
    worker.send(dispatch(8, "edited", edited.clone()));
    let delayed = worker.receive();
    assert_eq!(delayed["callback_id"], 8);
    worker.send(json!({"type":"cancel_callback","id":8}));
    let cancelled = worker.receive();
    assert_eq!(cancelled["type"], "error", "{cancelled}");
    assert_eq!(cancelled["id"], 8);
    worker.send(json!({"type":"cancel_callback","id":8}));
    worker.send(json!({"type":"rpc_result","id":delayed["id"],"value":{"tl":""}}));
    worker.send(json!({"type":"ping","id":101}));
    assert_eq!(worker.receive()["id"], 101);

    // EOF interrupts a callback with a request still outstanding.
    worker.send(dispatch(5, "edited", edited));
    assert_eq!(worker.receive()["type"], "rpc");
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn renamed_modify_command_clears_match_before_ordinary_callback() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::write(
        plugins.join("match_owner.py"),
        include_bytes!("fixtures/match_owner.py"),
    )
    .unwrap();
    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    let rows = ready["registrations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let event =
        json!({"id":9,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"!!renamed payload"});
    for (id, command) in [(1, json!("original")), (2, Value::Null)] {
        let row = rows.iter().find(|r| r["command"] == command).unwrap();
        let mut dispatch = json!({"type":"dispatch","id":id,"packet_id":42,
            "plugin":"match_owner","handler":row["handler"],"event":event});
        if command.is_string() {
            dispatch["matched_prefix"] = json!("!!");
            dispatch["matched_command"] = json!("renamed");
        }
        worker.send(dispatch);
        let result = worker.receive();
        assert_eq!(result["type"], "result", "{result}");
        assert_eq!(result["id"], id);
        assert_ne!(result["propagation"], "skipped", "{result}");
    }
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn ready_reports_failed_import_and_dispatches_both_healthy_plugins() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    let pyro = r#"from pagermaid import bot
from pyrogram import StopPropagation

@bot.on_message()
async def handle(client, message):
    assert message.text == "a_pyro"
    raise StopPropagation
"#;
    let modify = r#"from pagermaid import bot
from telethon import events

@bot.on(events.NewMessage())
async def handle(event):
    assert event.raw_text == "c_modify"
    raise events.StopPropagation
"#;
    fs::write(plugins.join("a_pyro.py"), pyro).unwrap();
    // Fail after the decorator has registered a handler, between the healthy imports.
    fs::write(
        plugins.join("b_broken.py"),
        format!("{pyro}\nraise RuntimeError('deliberate import failure')\n"),
    )
    .unwrap();
    fs::write(plugins.join("c_modify.py"), modify).unwrap();

    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    let issues = ready["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{ready}");
    assert_eq!(issues[0]["family"], "legacy");
    assert_eq!(issues[0]["plugin"], "b_broken");
    assert!(
        issues[0]["error"]
            .as_str()
            .unwrap()
            .contains("deliberate import failure"),
        "{ready}"
    );

    let rows = ready["registrations"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{ready}");
    for (id, plugin, dialect) in [(1, "a_pyro", "pyro"), (2, "c_modify", "modify")] {
        let row = rows.iter().find(|row| row["plugin"] == plugin).unwrap();
        assert_eq!(row["dialect"], dialect);
        worker.send(
            json!({"type":"dispatch","id":id,"plugin":plugin,"handler":row["handler"],
            "event":{"id":id,"chat_id":-123,"sender_id":42,"text":plugin,"outgoing":true}}),
        );
        let result = worker.receive();
        assert_eq!(result["type"], "result", "{result}");
        assert_eq!(result["id"], id);
        assert_eq!(result["stop"], true, "{result}");
    }
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn fatal_discovery_errors_exit_before_ready() {
    for (file, contents, diagnostic) in [
        ("data/plugin_dialects.json", "{", "plugin_dialects.json"),
        ("plugins/fatal.py", "raise SystemExit(0)\n", "SystemExit"),
    ] {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("plugins")).unwrap();
        fs::create_dir(root.path().join("data")).unwrap();
        fs::write(root.path().join(file), contents).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_pagermaid-legacy-host"))
            .arg("--root")
            .arg(root.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{file}");
        assert!(
            output.stdout.is_empty(),
            "unexpected startup frame for {file}: {:?}",
            output.stdout
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(diagnostic), "{file}: {stderr}");
    }
}

fn plugin_worker(name: &str, source: &[u8]) -> (tempfile::TempDir, Worker, String) {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::write(plugins.join(format!("{name}.py")), source).unwrap();
    let worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    assert!(ready.get("issues").is_none(), "{ready}");
    let rows = ready["registrations"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    (root, worker, rows[0]["handler"].as_str().unwrap().into())
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn cancelled_callback_drains_threads_and_children_before_receipt() {
    for (name, handler) in [
        ("sync_wait", "def handle(client, message):\n    block()"),
        (
            "async_wait",
            r#"async def handle(client, message):
    asyncio.create_task(child())
    await asyncio.sleep(0)
    await asyncio.to_thread(block)"#,
        ),
    ] {
        let source = format!(
            r#"import asyncio, time, pyrogram
from pathlib import Path
from pagermaid import bot

def block():
    Path("entered").touch()
    limit = time.monotonic() + 10
    while not Path("release").exists() and time.monotonic() < limit:
        time.sleep(.01)
    Path("finished").touch()

async def child():
    try:
        await asyncio.Event().wait()
    finally:
        Path("child-stopped").touch()

@bot.on_message()
{handler}
"#
        );
        let (root, mut worker, route) = plugin_worker(name, source.as_bytes());
        worker.send(
            json!({"type":"dispatch","id":1,"plugin":name,"handler":route,
            "event":{"chat_id":-123,"sender_id":42,"id":1,"text":"go"}}),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.path().join("entered").exists() {
            assert!(Instant::now() < deadline, "handler did not start");
            thread::sleep(Duration::from_millis(10));
        }
        worker.send(json!({"type":"cancel_callback","id":1}));
        assert!(matches!(
            worker.frames.recv_timeout(Duration::from_millis(150)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        worker.send(json!({"type":"ping","id":2}));
        assert_eq!(worker.receive()["id"], 2);
        fs::write(root.path().join("release"), []).unwrap();
        let receipt = worker.receive();
        assert_eq!(receipt["id"], 1);
        assert_eq!(receipt["error"], "callback cancelled");
        assert!(root.path().join("finished").exists());
        if name == "async_wait" {
            assert!(root.path().join("child-stopped").exists());
        }
        worker.close();
    }
}

fn expect_account(worker: &mut Worker, operation: &str, outcome: Value) {
    let rpc = worker.receive();
    assert_eq!(rpc["type"], "rpc", "{rpc}");
    assert_eq!(rpc["action"]["op"], format!("account.{operation}"));
    assert_eq!(rpc["action"]["extra"], json!({}));
    let mut frame = outcome;
    frame["type"] = json!("rpc_result");
    frame["id"] = rpc["id"].clone();
    worker.send(frame);
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn explicit_control_changes_both_sdk_views_and_borrowed_scopes_preserve_the_owner() {
    let (_root, mut worker, handler) =
        plugin_worker("account", include_bytes!("fixtures/account.py"));
    worker.send(
        json!({"type":"dispatch","id":1,"plugin":"account","handler":handler,
        "event":{"id":7,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"account"}}),
    );
    let status = |state: &str, connected: bool, authorized: bool| {
        json!({
            "value":{"state":state,"authorized":authorized,"connected":connected,"initialized":state=="running","self_id":authorized.then_some(42)}
        })
    };
    expect_account(&mut worker, "disconnect", status("paused", false, true));
    expect_account(&mut worker, "status", status("paused", false, true));
    expect_account(&mut worker, "connect", status("connected", true, true));
    expect_account(&mut worker, "start", status("running", true, true));
    expect_account(&mut worker, "disconnect", status("paused", false, true));
    expect_account(&mut worker, "start", status("running", true, true));
    let resumed = worker.receive();
    assert_eq!(resumed["action"]["op"], "raw", "{resumed}");
    assert_eq!(resumed["action"]["extra"]["tl"], "KojU7Q==");
    worker.send(json!({"type":"rpc_result","id":resumed["id"],"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
    let denied = json!({"error":{"code":401, "message":"SESSION_PASSWORD_NEEDED"}});
    expect_account(&mut worker, "logout", denied.clone());
    expect_account(&mut worker, "logout", denied);
    expect_account(&mut worker, "logout", json!({"error":"transport failed"}));
    expect_account(&mut worker, "disconnect", status("paused", false, true));
    expect_account(&mut worker, "start", status("running", true, true));
    expect_account(&mut worker, "disconnect", status("paused", false, true));
    expect_account(&mut worker, "start", status("running", true, true));
    expect_account(&mut worker, "logout", status("logged_out", false, false));
    let done = worker.receive();
    assert_eq!(done["type"], "result", "{done}");
    assert_eq!(done["id"], 1);
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn sdk_sessions_keep_dc_identity_and_expire_with_the_parent_connection() {
    let (_root, mut worker, handler) =
        plugin_worker("sdk_sessions", include_bytes!("fixtures/sdk_sessions.py"));
    worker.send(
        json!({"type":"dispatch","id":1,"plugin":"sdk_sessions","handler":handler,
        "event":{"id":1,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"sessions"}}),
    );
    let running = json!({"value":{"state":"running","connected":true,"initialized":true,"authorized":true,"self_id":42}});
    expect_account(&mut worker, "status", running.clone());
    // Only the cache miss queries account.getBotBusinessConnection on the
    // primary. A result naming DC 4 takes precedence over the caller's DC 2.
    const BUSINESS_UPDATES: &str = "QEKudBXEtRwBAAAAesnlivWyNI8AAAAACHVuY2FjaGVkAAAAKgAAAAAAAAAEAAAAAQAAAAEAAAAVxLUcAAAAABXEtRwAAAAAAQAAAAEAAAA=";
    let query = worker.receive();
    assert_eq!(
        query["action"]["extra"],
        json!({"tl":"cGKodgh1bmNhY2hlZAAAAA=="}),
        "{query}"
    );
    worker.send(json!({"type":"rpc_result","id":query["id"],"value":{
        "tl":BUSINESS_UPDATES
    }}));
    let rpc = worker.receive();
    assert_eq!(rpc["action"]["op"], "raw", "{rpc}");
    assert_eq!(rpc["action"]["extra"], json!({"tl":"KojU7Q==","dc_id":4}));
    worker.send(json!({"type":"rpc_result","id":rpc["id"],"value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
    let late = worker.receive();
    assert_eq!(late["action"]["extra"], query["action"]["extra"], "{late}");
    let paused = json!({"value":{"state":"paused","connected":false,"initialized":false,"authorized":true,"self_id":42}});
    expect_account(&mut worker, "disconnect", paused.clone());
    expect_account(&mut worker, "status", paused);
    worker.send(json!({"type":"rpc_result","id":late["id"],"value":{
        "tl":BUSINESS_UPDATES
    }}));
    expect_account(&mut worker, "start", running.clone());
    let mut replacement = running;
    replacement["value"]["self_id"] = json!(99);
    expect_account(&mut worker, "status", replacement);
    let done = worker.receive();
    assert_eq!(done["type"], "result", "{done}");
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn pyrogram_initialize_requires_an_acknowledged_parent_start() {
    let (_root, mut worker, handler) = plugin_worker("initialize", br#"
import asyncio
import inspect
from unittest import TestCase
from unittest.mock import patch
from pagermaid import bot, _bridge
from pyrogram import Client
from pyrogram.types import User as PyroUser
from telethon.tl.types import User as TeleUser

@bot.on_message()
async def check(pyro, event):
    modify = _bridge.modify
    native = Client.initialize.__get__(pyro)
    assert inspect.ismethod(pyro.initialize) and pyro.initialize.__self__ is pyro
    assert inspect.isroutine(inspect.getattr_static(pyro, "initialize"))
    assert inspect.signature(pyro.initialize) == inspect.signature(native)
    assert inspect.iscoroutinefunction(pyro.initialize) == inspect.iscoroutinefunction(native)
    case = TestCase()
    with case.assertRaises(TypeError):
        await pyro.initialize(True)
    await pyro.disconnect()
    with case.assertRaisesRegex(ConnectionError, "Can't initialize a disconnected client"):
        await asyncio.to_thread(pyro.initialize)
    assert await pyro.connect() is True
    pyro.me = owner = PyroUser(id=17, first_name="Former")
    modify.me = tele_owner = TeleUser(id=17, first_name="Former")
    old_session = modify.session

    with patch.object(pyro.dispatcher, "start") as dispatcher_start:
        for error in [RuntimeError] + [ConnectionError] * 5:
            with case.assertRaises(error):
                await pyro.initialize()
            assert pyro.is_connected and modify.is_connected() and not pyro.is_initialized
            assert pyro.me is owner and modify.me is tele_owner and modify.session is old_session
            assert await pyro.storage.user_id() == modify._mb_entity_cache.self_id == 17

        with case.assertRaises(ConnectionError):
            await pyro.initialize()  # Parent confirmed the session was revoked.
        assert pyro.is_connected and modify.is_connected() and not pyro._pagermaid_account.active
        assert not pyro.is_initialized and pyro.me is None and modify.me is None
        assert modify.session is not old_session and modify._mb_entity_cache.self_id is None
        assert await pyro.storage.user_id() is None

        first, second = await asyncio.gather(pyro.initialize(), pyro.initialize(), return_exceptions=True)
        assert first is None and type(second) is ConnectionError
        assert str(second) == "Client is already initialized"
        dispatcher_start.assert_not_called()
    assert pyro.updates_watchdog_task is None
    assert pyro.is_initialized and modify._pagermaid_account.active
    assert await pyro.storage.user_id() == modify._mb_entity_cache.self_id == 42
"#);
    worker.send(
        json!({"type":"dispatch","id":1,"plugin":"initialize","handler":handler,
        "event":{"id":7,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"initialize"}}),
    );
    for (op, state, connected) in [
        ("disconnect", "paused", false),
        ("connect", "connected", true),
    ] {
        expect_account(
            &mut worker,
            op,
            json!({"value":{
                "state":state,"connected":connected,"authorized":true,"initialized":false,"self_id":17
            }}),
        );
    }
    let running = json!({"state":"running","connected":true,"authorized":true,"initialized":true,"self_id":42});
    expect_account(&mut worker, "start", json!({"error":"start failed"}));
    for flag in ["connected", "authorized", "initialized"] {
        let mut rejected = running.clone();
        rejected[flag] = json!(false);
        expect_account(&mut worker, "start", json!({"value":rejected}));
    }
    let mut missing = running.clone();
    missing.as_object_mut().unwrap().remove("initialized");
    expect_account(&mut worker, "start", json!({"value":missing}));
    let mut contradictory = running.clone();
    contradictory["state"] = json!("unauthorized");
    expect_account(&mut worker, "start", json!({"value":contradictory}));
    expect_account(
        &mut worker,
        "start",
        json!({"value":{
            "state":"unauthorized","connected":true,"authorized":false,"initialized":false,"self_id":null
        }}),
    );
    expect_account(&mut worker, "start", json!({"value":running}));
    let done = worker.receive();
    assert_eq!(done["type"], "result", "{done}");
    assert_eq!(done["id"], 1);
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn framework_commands_require_the_active_parent_packet() {
    let (_root, mut worker, handler) =
        plugin_worker("framework", include_bytes!("fixtures/framework.py"));
    let startup = worker.receive();
    assert_eq!(startup["action"]["op"], "pagermaid.query", "{startup}");
    assert_eq!(
        startup["action"]["extra"],
        json!({"method":"status","params":{}})
    );
    worker.send(json!({"type":"rpc_result","id":startup["id"],"value":"ready"}));
    let event = json!({"id":4,"chat_id":-123,"sender_id":42,"text":"tagged","outgoing":true});
    worker.send(json!({"type":"dispatch","id":1,"plugin":"framework","handler":handler,"packet_id":314,"event":event}));
    let command = worker.receive();
    assert_eq!(command["action"]["op"], "pagermaid.command", "{command}");
    assert_eq!(
        command["action"]["extra"],
        json!({"method":"ping","params":{"argument":"hello"},"packet_id":314})
    );
    worker.send(json!({"type":"rpc_result","id":command["id"],"value":"ok"}));
    let responses = [worker.receive(), worker.receive()];
    let done = responses.iter().find(|r| r["type"] == "result").unwrap();
    assert_eq!(done["id"], 1);
    let query = responses.iter().find(|r| r["type"] == "rpc").unwrap();
    assert_eq!(query["action"]["op"], "pagermaid.query");
    assert_eq!(
        query["action"]["extra"],
        json!({"method":"status","params":{"source":"detached"}})
    );
    worker.send(json!({"type":"rpc_result","id":query["id"],"value":null}));
    worker.send(
        json!({"type":"dispatch","id":2,"plugin":"framework","handler":handler,
        "event":{"id":5,"chat_id":-123,"sender_id":42,"text":"untagged","outgoing":true}}),
    );
    let done = worker.receive();
    assert_eq!(done["type"], "result", "{done}");
    assert_eq!(done["id"], 2);
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn synchronous_plugin_files_receive_parent_receipts_on_the_sdk_loop() {
    let (_root, mut worker, handler) = plugin_worker(
        "file_helpers",
        br#"from pagermaid import bot
from pagermaid.modules.plugin import remove_plugin
@bot.on_message()
async def handle(client, message):
    if message.text == "no packet":
        try:
            remove_plugin("sample")
        except PermissionError:
            return
        raise AssertionError("file mutation was not scoped")
    assert remove_plugin(name="sample") is None
"#,
    );
    let dispatch = |id: u64, text: &str| {
        json!({"type":"dispatch","id":id,"plugin":"file_helpers","handler":handler,
        "event":{"id":4,"chat_id":-123,"sender_id":42,"text":text,"outgoing":true}})
    };
    worker.send(dispatch(1, "no packet"));
    assert_eq!(worker.receive()["type"], "result");
    let mut tagged = dispatch(2, ",apt remove sample");
    tagged["packet_id"] = 314.into();
    worker.send(tagged);
    let request = worker.receive();
    assert_eq!(request["action"]["op"], "pagermaid.command");
    assert_eq!(
        request["action"]["extra"],
        json!({"method":"apt.remove","packet_id":314,"params":{"arguments":"sample","parameters":["sample"],"stage_file":true}})
    );
    worker.send(json!({"type":"rpc_result","id":request["id"],"value":null}));
    let done = worker.receive();
    assert_eq!(done["type"], "result", "{done}");
    assert_eq!(done["id"], 2);
    worker.close();
}

#[path = "../src/packet_key.rs"]
mod packet_key;

mod packet_keys {
    use super::packet_key::PacketKey;
    use pagermaid_model::Event;
    use serde_json::json;
    #[test]
    fn explicit_packet_ids_and_legacy_fingerprints_have_disjoint_namespaces() {
        let event: Event = serde_json::from_value(json!({"id":1,"chat_id":5})).unwrap();
        let fallback = PacketKey::new(None, &event).unwrap();
        let PacketKey::Contents(number) = fallback else {
            panic!("missing fallback key")
        };
        assert_ne!(fallback, PacketKey::new(Some(number), &event).unwrap());
        let mut normalized = event.clone();
        normalized.text.push('x');
        assert_eq!(
            PacketKey::new(Some(0), &event).unwrap(),
            PacketKey::new(Some(0), &normalized).unwrap()
        );
        assert_ne!(fallback, PacketKey::new(None, &normalized).unwrap());
    }
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn local_archive_views_restore_committed_files_in_both_dialects() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::create_dir(root.path().join("data")).unwrap();
    for name in ["pyro_files", "modify_files"] {
        fs::write(
            plugins.join(format!("{name}.py")),
            include_bytes!("fixtures/local_archives.py"),
        )
        .unwrap();
    }
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        br#"{"pyro_files":"pyro","modify_files":"modify"}"#,
    )
    .unwrap();
    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["type"], "ready", "{ready}");
    assert!(ready.get("issues").is_none(), "{ready}");
    for dialect in ["pyro", "modify"] {
        assert_eq!(
            fs::read_to_string(root.path().join(dialect).join("verified")).unwrap(),
            dialect
        );
    }
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn targeted_unload_preserves_unrelated_pending_sdk_callback() {
    for dialect in ["modify", "pyro"] {
        let root = tempfile::tempdir().unwrap();
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins).unwrap();
        fs::create_dir(root.path().join("data")).unwrap();
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            json!({"target":dialect,"pending":"pyro"}).to_string(),
        )
        .unwrap();
        fs::write(plugins.join("target.py"),
            "from pagermaid.listener import listener\n@listener(command='target')\nasync def command(message): pass\n").unwrap();
        fs::write(
            plugins.join("pending.py"),
            r#"
from pagermaid import bot
from pyrogram import filters, raw
@bot.on_message(filters.regex("^pending$"))
async def pending(client, message):
    state = await client.invoke(raw.functions.updates.GetState())
    assert isinstance(state, raw.types.updates.State) and state.pts == 7
"#,
        )
        .unwrap();
        let mut worker = Worker::start(root.path());
        let ready = worker.ready();
        assert_eq!(ready["plugin_unload_v1"], true, "{ready}");
        assert!(ready.get("issues").is_none(), "{ready}");
        let routes = ready["registrations"].as_array().unwrap();
        let target = routes
            .iter()
            .find(|row| row["plugin"] == "target" && row["kind"] == "message")
            .unwrap();
        let pending = routes
            .iter()
            .find(|row| row["plugin"] == "pending")
            .unwrap();
        let event = json!({"id":5,"chat_id":-123,"sender_id":42,"outgoing":true,
            "text":"pending","kind":"message"});
        let invoke_pending = |id| {
            json!({"type":"dispatch","id":id,"plugin":"pending",
            "handler":pending["handler"],"event":event})
        };
        let hold = |id, owner, commit| json!({"type":"plugin_unload","id":id,"owner":owner,"commit":commit});
        let receipt =
            |id, unload| json!({"type":"result","id":id,"actions":[],"stop":false,"unload":unload});
        worker.send(invoke_pending(1));
        let rpc = worker.receive();
        assert_eq!(rpc["type"], "rpc", "{rpc}");
        assert_eq!(rpc["action"]["extra"]["tl"], "KojU7Q==");
        // Busy owner and unsupported non-passive source cannot be retired.
        worker.send(hold(2, "pending", false));
        assert_eq!(worker.receive(), receipt(2, false));
        worker.send(hold(3, "target", false));
        assert_eq!(worker.receive(), receipt(3, true));
        // Commit without a disk transaction must not mutate anything.
        worker.send(hold(4, "target", true));
        assert_eq!(worker.receive(), receipt(4, false));
        worker.send(hold(5, "target", false));
        assert_eq!(worker.receive(), receipt(5, true));
        fs::rename(
            plugins.join("target.py"),
            plugins.join("target.py.disabled"),
        )
        .unwrap();
        worker.send(hold(6, "target", true));
        assert_eq!(worker.receive(), receipt(6, true));
        worker.send(json!({"type":"dispatch","id":7,"plugin":"target","handler":target["handler"],"event":event}));
        assert_eq!(
            worker.receive(),
            json!({"type":"result","id":7,"actions":[],"stop":false,"propagation":"skipped"})
        );
        // An unrelated in-flight SDK await is not cancelled by retirement.
        worker.send(json!({"type":"rpc_result","id":rpc["id"],
            "value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
        let completed = worker.receive();
        assert_eq!(completed["type"], "result", "{completed}");
        assert_eq!(completed["id"], 1, "{completed}");
        // It can use the original worker again without reimporting a plugin.
        worker.send(invoke_pending(8));
        let second_rpc = worker.receive();
        assert_eq!(second_rpc["type"], "rpc");
        worker.send(json!({"type":"rpc_result","id":second_rpc["id"],
            "value":{"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}}));
        let completed = worker.receive();
        assert_eq!(completed["type"], "result", "{completed}");
        assert_eq!(completed["id"], 8, "{completed}");
        worker.close();
    }
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn targeted_reconcile_installs_updates_reloads_and_rejects_stale_plans() {
    for dialect in ["modify", "pyro"] {
        let root = tempfile::tempdir().unwrap();
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins).unwrap();
        fs::create_dir(root.path().join("data")).unwrap();
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            json!({"target":dialect,"keep":dialect,"extra":dialect}).to_string(),
        )
        .unwrap();
        let source = |command: &str| {
            format!(
            "from pagermaid.listener import listener\n@listener(command={command:?})\nasync def cmd(message): pass\n")
        };
        let target = plugins.join("target.py");
        fs::write(&target, source("before")).unwrap();
        fs::write(plugins.join("keep.py"), source("keep")).unwrap();
        let mut worker = Worker::start(root.path());
        let ready = worker.ready();
        assert_eq!(ready["plugin_reconcile_v1"], true, "{ready}");
        assert!(ready.get("issues").is_none(), "{ready}");
        let find = |snapshot: &Value, owner: &str| -> Value {
            snapshot["registrations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["plugin"] == owner && row["kind"] == "message")
                .unwrap()
                .clone()
        };
        let old = find(&ready, "target");
        let untouched = find(&ready, "keep");
        let invoke = |id, row: &Value| {
            json!({"type":"dispatch","id":id,
            "plugin":row["plugin"],"handler":row["handler"],
            "matched_prefix":",","matched_command":row["command"],"event":{
                "id":id,"chat_id":-123,"sender_id":42,"outgoing":true,"kind":"message",
                "text":format!(",{}", row["command"].as_str().unwrap())
            }})
        };
        let plan = |id, owner| json!({"type":"plugin_reconcile","id":id,"owner":owner});
        let commit = |id, owner, token| json!({"type":"plugin_reconcile","id":id,"owner":owner,"token":token});
        let committed = |id, applied| {
            json!({"type":"result","id":id,"actions":[],"stop":false,
            "reconcile":{"phase":"committed","applied":applied}})
        };
        worker.send(invoke(1, &untouched));
        assert_eq!(worker.receive()["type"], "result");
        fs::write(&target, "def broken(").unwrap();
        worker.send(plan(2, "target"));
        assert_eq!(worker.receive()["type"], "error");
        // Invalid, read-only preparation leaves the predecessor callable.
        worker.send(invoke(3, &old));
        let old_ok = worker.receive();
        assert_eq!(old_ok["type"], "result", "{old_ok}");
        assert_ne!(old_ok["propagation"], "skipped");

        fs::write(&target, source("after")).unwrap();
        worker.send(plan(4, "target"));
        let prepared = worker.receive();
        assert_eq!(prepared["reconcile"]["phase"], "planned", "{prepared}");
        assert_eq!(prepared["reconcile"]["token"], 4);
        worker.send(commit(5, "target", 123));
        assert_eq!(worker.receive(), committed(5, false));
        worker.send(plan(6, "target"));
        let prepared = worker.receive();
        assert_eq!(prepared["reconcile"]["phase"], "planned", "{prepared}");
        fs::write(&target, source("changed_between")).unwrap();
        worker.send(commit(7, "target", 6));
        assert_eq!(worker.receive(), committed(7, false));

        fs::write(&target, source("after")).unwrap();
        worker.send(plan(8, "target"));
        let prepared = worker.receive();
        let updated = find(&prepared["reconcile"]["snapshot"], "target");
        assert_eq!(find(&prepared["reconcile"]["snapshot"], "keep"), untouched);
        assert_eq!(updated["command"], "after");
        assert_ne!(updated["handler"], old["handler"]);
        worker.send(commit(9, "target", 8));
        assert_eq!(worker.receive(), committed(9, true));
        worker.send(invoke(10, &old));
        assert_eq!(worker.receive()["propagation"], "skipped");
        worker.send(invoke(11, &updated));
        let live = worker.receive();
        assert_eq!(live["type"], "result", "{live}");
        assert_ne!(live["propagation"], "skipped", "{live}");

        // Explicit reload with unchanged source still rotates callback IDs.
        worker.send(plan(12, "target"));
        let prepared = worker.receive();
        let reloaded = find(&prepared["reconcile"]["snapshot"], "target");
        assert_ne!(reloaded["handler"], updated["handler"]);
        worker.send(commit(13, "target", 12));
        assert_eq!(worker.receive(), committed(13, true));
        worker.send(invoke(14, &updated));
        assert_eq!(worker.receive()["propagation"], "skipped");

        fs::write(plugins.join("extra.py"), source("extra")).unwrap();
        worker.send(plan(15, "extra"));
        let prepared = worker.receive();
        let extra = find(&prepared["reconcile"]["snapshot"], "extra");
        assert_eq!(find(&prepared["reconcile"]["snapshot"], "keep"), untouched);
        assert_eq!(find(&prepared["reconcile"]["snapshot"], "target"), reloaded);
        worker.send(commit(16, "extra", 15));
        assert_eq!(worker.receive(), committed(16, true));
        worker.send(invoke(17, &extra));
        let installed = worker.receive();
        assert_eq!(installed["type"], "result", "{installed}");
        assert_ne!(installed["propagation"], "skipped", "{installed}");
        worker.send(invoke(18, &untouched));
        let kept = worker.receive();
        assert_eq!(kept["type"], "result", "{kept}");
        assert_ne!(kept["propagation"], "skipped", "{kept}");
        worker.close();
    }
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn global_reconcile_fences_stale_plans_and_replaces_both_dialects() {
    let root = tempfile::tempdir().unwrap();
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins).unwrap();
    fs::create_dir(root.path().join("data")).unwrap();
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        json!({"first":"modify","second":"pyro","extra":"pyro"}).to_string(),
    )
    .unwrap();
    let source = |command: &str| {
        format!(
        "from pagermaid.listener import listener\n@listener(command={command:?})\nasync def cmd(message): pass\n")
    };
    fs::write(plugins.join("first.py"), source("before")).unwrap();
    fs::write(plugins.join("second.py"), source("keep")).unwrap();
    let mut worker = Worker::start(root.path());
    let ready = worker.ready();
    assert_eq!(ready["plugin_reconcile_all_v1"], true, "{ready}");
    assert!(ready.get("issues").is_none(), "{ready}");
    let find = |snapshot: &Value, owner: &str| -> Value {
        snapshot["registrations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["plugin"] == owner && row["kind"] == "message")
            .unwrap()
            .clone()
    };
    let original = find(&ready, "first");
    let original2 = find(&ready, "second");
    let invoke = |id, row: &Value| {
        json!({"type":"dispatch","id":id,
        "plugin":row["plugin"],"handler":row["handler"],
        "matched_prefix":",","matched_command":row["command"],"event":{
            "id":id,"chat_id":-123,"sender_id":42,"outgoing":true,"kind":"message",
            "text":format!(",{}", row["command"].as_str().unwrap())
        }})
    };
    let plan = |id| json!({"type":"plugin_reconcile_all","id":id});
    let commit = |id, token| json!({"type":"plugin_reconcile_all","id":id,"token":token});
    let committed = |id, applied| {
        json!({"type":"result","id":id,"actions":[],"stop":false,
        "reconcile":{"phase":"committed","applied":applied}})
    };
    worker.send(invoke(1, &original));
    assert_eq!(worker.receive()["type"], "result");
    fs::write(plugins.join("first.py"), "def broken(").unwrap();
    worker.send(plan(99));
    let failure = worker.receive();
    assert_eq!(failure["type"], "error", "{failure}");
    worker.send(invoke(100, &original));
    let surviving = worker.receive();
    assert_eq!(surviving["type"], "result", "{surviving}");
    assert_ne!(surviving["propagation"], "skipped");
    fs::write(plugins.join("first.py"), source("after")).unwrap();
    fs::write(plugins.join("extra.py"), source("extra")).unwrap();
    worker.send(plan(2));
    let prepared = worker.receive();
    assert_eq!(prepared["reconcile"]["phase"], "planned", "{prepared}");
    worker.send(commit(3, 123));
    assert_eq!(worker.receive(), committed(3, false));
    worker.send(plan(4));
    let prepared = worker.receive();
    assert_eq!(prepared["reconcile"]["phase"], "planned", "{prepared}");
    // Admission to an old callback invalidates this exact global plan,
    // even when the callback has completed by the time commit arrives.
    worker.send(invoke(5, &original2));
    assert_eq!(worker.receive()["type"], "result");
    worker.send(commit(6, 4));
    assert_eq!(worker.receive(), committed(6, false));
    worker.send(plan(7));
    let prepared = worker.receive();
    let table = &prepared["reconcile"]["snapshot"];
    let first = find(table, "first");
    let second = find(table, "second");
    let extra = find(table, "extra");
    assert_ne!(first["handler"], original["handler"]);
    assert_ne!(second["handler"], original2["handler"]);
    assert_eq!(first["command"], "after");
    assert_eq!(second["command"], "keep");
    worker.send(commit(8, 7));
    assert_eq!(worker.receive(), committed(8, true));
    for (id, row) in [(9, &original), (10, &original2)] {
        worker.send(invoke(id, row));
        assert_eq!(worker.receive()["propagation"], "skipped");
    }
    for (id, row) in [(11, &first), (12, &second), (13, &extra)] {
        worker.send(invoke(id, row));
        let result = worker.receive();
        assert_eq!(result["type"], "result", "{result}");
        assert_ne!(result["propagation"], "skipped", "{result}");
    }
    worker.close();
}

#[test]
#[ignore = "requires the pinned SDKs and legacy services"]
fn legacy_sdk_outgoing_formats_are_selected_before_sending() {
    let (_root, mut worker, handler) = plugin_worker(
        "default_format",
        include_bytes!("fixtures/default_format.py"),
    );
    worker.send(
        json!({"type":"dispatch","id":1,"plugin":"default_format","handler":handler,
        "event":{"id":7,"chat_id":-123,"sender_id":42,"outgoing":true,"text":"format"}}),
    );
    let result = worker.receive();
    assert_eq!(result["type"], "result", "{result}");
    assert_eq!(result["stop"], true, "{result}");
    worker.close();
}
