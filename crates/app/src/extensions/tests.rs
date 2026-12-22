use std::fs;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::contract::{ACCOUNT_COMMANDS, BUILTINS, MANAGEMENT};

struct NoRpc;

#[async_trait]
impl Transport for NoRpc {
    async fn invoke(&self, _: Action) -> Result<Value> {
        bail!("unexpected immediate account RPC")
    }
}

fn install_ping(path: &Path, events: &str, capabilities: &str) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::write(
        path.join("plugin.wasm"),
        include_bytes!("../../../wasm/tests/fixtures/ping.wasm"),
    )?;
    let manifest = format!(
        "id = \"ping\"\nversion = \"0.1.0\"\napi_version = \"1.0.0\"\ncommands = [\"ping\"]\nevents = {events}\ncapabilities = {capabilities}\n"
    );
    fs::write(path.join("plugin.toml"), manifest)?;
    Ok(())
}

#[tokio::test]
async fn staged_identity_routed_commands_and_filtered_raw_subscription() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let plugins = temp.path().join("plugins");
    let staged = tempfile::tempdir_in(temp.path())?;
    install_ping(
        staged.path(),
        r#"["message","user_typing"]"#,
        r#"["reply"]"#,
    )?;
    let (id, component) = native_info(staged.path())?;
    assert_eq!(id, "ping");
    assert_eq!(component, Path::new("plugin.wasm"));
    fs::create_dir_all(plugins.join("broken.disabled"))?;
    fs::write(plugins.join("broken.disabled/plugin.toml"), "broken")?;
    fs::write(plugins.join("old.py.disabled"), "raise Exception()")?;
    fs::rename(staged.path(), plugins.join(&id))?;

    let app = Extensions::load(
        temp.path(),
        Some(Path::new("missing-worker")),
        Arc::new(NoRpc),
        WorkerStartup::Initial,
    )
    .await?;
    assert!(!app.needs_restart());
    app.check_health().await?;
    let rows = app.registrations();
    assert_eq!(rows.len(), 3);
    let ping = rows
        .iter()
        .find(|r| r["command"] == "ping" && r["kind"] == "edited")
        .unwrap();
    let observer = rows.iter().find(|r| r["command"].is_null()).unwrap();
    assert_eq!(observer["kind"], "raw");
    let mut event: Event = serde_json::from_value(json!({
        "id": 31, "chat_id": -123, "topic_id": 7, "text": "!!renamed  argument",
        "kind": "edited", "outgoing": true
    }))?;
    app.observe_packet(&event, 1).await?;
    let result = app.invoke_packet(ping, &event, " argument", 1).await?;
    assert!(result.handled && !result.stop);
    assert_eq!(result.actions.len(), 1);
    let action = &result.actions[0];
    assert_eq!(
        (
            &*action.op,
            &*action.text,
            action.chat_id,
            action.message_id
        ),
        ("reply", "pong", -123, Some(31))
    );
    assert_eq!(action.extra["topic_id"], 7);
    assert!(!app.invoke_packet(observer, &event, "", 1).await?.handled);
    event.kind = "user_typing".into();
    assert!(app.invoke_packet(observer, &event, "", 2).await?.handled);
    Ok(())
}

#[tokio::test]
async fn timer_commits_survive_failures_and_generation_changes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    install_ping(&root.join("plugins/ping"), "[]", r#"["reply","timers"]"#)?;
    let directory = root.join("data/wasm");
    fs::create_dir_all(&directory)?;
    let checkpoint = directory.join("ping.json");
    let origin = json!({"id": 31, "chat_id": 92, "sender_id": 15, "outgoing": true, "topic_id": 7});
    fs::write(
        &checkpoint,
        serde_json::to_vec(&json!({
            "plugin_id": "ping", "settings": {}, "kv": {"persisted": "value"},
            "timers": {
                "first": {"deadline_ms": 1, "origin": origin},
                "second": {"deadline_ms": 2, "origin": origin},
                "third": {"deadline_ms": 2, "origin": origin}
            }
        }))?,
    )?;
    let old = Extensions::load(root, None, Arc::new(NoRpc), WorkerStartup::Initial).await?;
    assert_eq!(old.poll_timers(0).await?, (vec![], Some(1)));
    let previous = root.join("saved");
    fs::rename(&directory, &previous)?;
    fs::write(&directory, "cannot commit here")?;
    assert!(old.poll_timers(1).await.is_err());
    fs::remove_file(&directory)?;
    fs::rename(previous, &directory)?;

    let new = Extensions::load(root, None, Arc::new(NoRpc), WorkerStartup::Initial).await?;
    let (a, b) = tokio::join!(old.poll_timers(1), new.poll_timers(1));
    assert_eq!(a?, (vec![], Some(2)));
    assert_eq!(b?, (vec![], Some(2)));
    old.shutdown().await?;
    assert_eq!(old.poll_timers(2).await?, (vec![], None));
    assert!(!old.needs_restart());
    assert_eq!(new.poll_timers(2).await?, (vec![], Some(2)));
    drop((old, new));
    let fresh = Extensions::load(root, None, Arc::new(NoRpc), WorkerStartup::Initial).await?;
    assert_eq!(fresh.poll_timers(1).await?, (vec![], Some(2)));
    assert_eq!(fresh.poll_timers(2).await?, (vec![], None));
    assert_eq!(fresh.poll_timers(u64::MAX).await?, (vec![], None));
    let saved: Value = serde_json::from_reader(fs::File::open(checkpoint)?)?;
    assert_eq!(saved["timers"], json!({}));
    assert_eq!(saved["kv"]["persisted"], "value");
    Ok(())
}

#[tokio::test]
async fn reserved_python_filenames_are_rejected_before_worker_startup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let plugins = temp.path().join("plugins");
    fs::create_dir(&plugins)?;
    for reserved in [BUILTINS, MANAGEMENT, ACCOUNT_COMMANDS] {
        let entry = plugins.join(format!("{reserved}.py"));
        fs::write(&entry, "")?;
        let error = Extensions::load(temp.path(), None, Arc::new(NoRpc), WorkerStartup::Initial)
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("reserved plugin identity"),
            "{error:#}"
        );
        fs::remove_file(entry)?;
    }
    Ok(())
}

#[test]
fn rpc_errors_preserve_transport_fields_and_replay_json() {
    let error = anyhow::Error::new(pagermaid_telegram::TransportError::Invalid("bad peer"))
        .context("perform account action");
    let wire: Value = serde_json::from_str(&legacy_rpc_error(error)).unwrap();
    assert_eq!(wire, json!({"kind": "transport", "message": "bad peer"}));
    let replay = r#"{"code":420,"message":"FLOOD_WAIT_31"}"#;
    assert_eq!(legacy_rpc_error(anyhow::anyhow!(replay)), replay);
}

#[tokio::test]
#[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
async fn distinct_identical_packets_get_separate_sdk_messages() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
    fs::create_dir(root.path().join("data"))?;
    fs::write(
        plugins.join("identity.py"),
        r#"import pyrogram
from pagermaid import bot

previous = None

async def record(client, message):
    global previous
    with open("message-identity.txt", "a") as log:
        log.write("same\n" if message is previous else "new\n")
    previous = message

bot.on_message(group=0)(record)
bot.on_message(group=1)(record)
"#,
    )?;
    let extensions = Extensions::load(
        root.path(),
        Some(Path::new(&worker)),
        Arc::new(NoRpc),
        WorkerStartup::Initial,
    )
    .await?;
    let handlers = extensions.registrations();
    assert_eq!(handlers.len(), 2);
    let event = serde_json::from_value(
        json!({"id": 7, "chat_id": -123, "sender_id": 42, "text": "same update"}),
    )?;
    for packet_id in [u64::MAX - 1, u64::MAX] {
        extensions.observe_packet(&event, packet_id).await?;
        for handler in &handlers {
            extensions
                .invoke_packet(handler, &event, "", packet_id)
                .await?;
        }
    }
    extensions.shutdown().await?;
    let log = fs::read_to_string(root.path().join("message-identity.txt"))?;
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["new", "same", "new", "same"]
    );
    Ok(())
}

#[tokio::test]
async fn native_raw_subscription_receives_the_original_payload() -> Result<()> {
    let root = tempfile::tempdir()?;
    let plugin = root.path().join("plugins/services-test");
    fs::create_dir_all(&plugin)?;
    fs::write(
        plugin.join("plugin.wasm"),
        include_bytes!("../../../wasm/tests/fixtures/services/plugin.wasm"),
    )?;
    fs::write(
        plugin.join("plugin.toml"),
        r#"
id = "services-test"
version = "0.1.0"
api_version = "1.0.0"
events = ["edited"]
capabilities = ["raw-event", "send"]
"#,
    )?;
    let extensions =
        Extensions::load(root.path(), None, Arc::new(NoRpc), WorkerStartup::Initial).await?;
    let observer = extensions
        .registrations()
        .pop()
        .context("missing subscription")?;
    let raw = json!({"self_id": 12, "update": {"value": "original"}});
    let event =
        serde_json::from_value(json!({"id": 5, "chat_id": 1, "kind": "edited", "raw": raw}))?;
    for packet_id in [1, u64::MAX] {
        let result = extensions
            .invoke_packet(&observer, &event, "", packet_id)
            .await?;
        assert_eq!(result.actions.len(), 1);
        let value: Value = serde_json::from_str(&result.actions[0].text)?;
        assert_eq!(value, raw);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
async fn legacy_handler_deadlines_follow_the_registration_kind() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    let data = root.path().join("data");
    fs::create_dir(&plugins)?;
    fs::create_dir(&data)?;
    fs::write(
        plugins.join("slow.py"),
        r#"import asyncio, pyrogram
from pagermaid import bot
from pagermaid.listener import listener

@listener(command="slow")
async def command(message):
    await asyncio.sleep(0.25)

@bot.on_message()
async def passive(client, message):
    await asyncio.sleep(0.25)
"#,
    )?;
    let event = serde_json::from_value(json!({
        "id": 8, "chat_id": -123, "sender_id": 42, "outgoing": true, "text": ".slow"
    }))?;
    for unlimited_command in [true, false] {
        let (callback, command) = if unlimited_command {
            ("0.04", "0")
        } else {
            ("0", "0.04")
        };
        fs::write(data.join("config.yml"), format!(
            "health:\n  callback_timeout: {callback}\n  command_timeout: {command}\n  watchdog_timeout: 3\n  shutdown_timeout: 1\n"
        ))?;
        let extensions = Extensions::load(
            root.path(),
            Some(Path::new(&worker)),
            Arc::new(NoRpc),
            WorkerStartup::Initial,
        )
        .await?;
        extensions.check_health().await?;
        let rows = extensions.registrations();
        let handler = |named: bool| {
            rows.iter()
                .find(|r| r["kind"] == "message" && r["command"].is_string() == named)
                .context("missing test handler")
        };
        extensions
            .invoke_packet(handler(unlimited_command)?, &event, "", 1)
            .await?;
        let result = extensions
            .invoke_packet(handler(!unlimited_command)?, &event, "", 2)
            .await;
        let error = result
            .err()
            .context("slow handler completed inside its deadline")?;
        assert!(
            matches!(
                error.downcast_ref::<pagermaid_legacy_client::ClientError>(),
                Some(pagermaid_legacy_client::ClientError::Timeout(_))
            ),
            "{error:#}"
        );
        assert!(extensions.needs_restart());
        extensions.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn initial_load_keeps_ping_when_another_native_manifest_is_invalid() -> Result<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    install_ping(&plugins.join("ping"), "[]", r#"["reply"]"#)?;
    let broken = plugins.join("broken");
    fs::create_dir(&broken)?;
    fs::write(broken.join("plugin.toml"), "id = [")?;

    let live = Extensions::load_initial(root.path(), None, Arc::new(NoRpc), WorkerStartup::Initial)
        .await?;
    let issues = live.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["family"], "native");
    assert_eq!(issues[0]["plugin"], "broken");
    assert!(issues[0]["error"]
        .as_str()
        .unwrap()
        .contains("invalid plugin.toml"));
    assert!(
        Extensions::load(root.path(), None, Arc::new(NoRpc), WorkerStartup::Initial)
            .await
            .is_err()
    );

    let rows = live.registrations();
    assert!(rows.iter().all(|row| row["plugin"] == "ping"));
    let command = rows
        .iter()
        .find(|row| row["command"] == "ping" && row["kind"] == "message")
        .context("missing healthy ping command")?;
    let event =
        serde_json::from_value(json!({"id": 6, "chat_id": 3, "outgoing": true, "text": ".ping"}))?;
    let result = live.invoke_packet(command, &event, "", 1).await?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].text, "pong");
    live.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn missing_legacy_worker_is_one_worker_wide_initial_issue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    install_ping(&plugins.join("ping"), "[]", r#"["reply"]"#)?;
    fs::write(plugins.join("first.py"), "")?;
    fs::write(plugins.join("second.py"), "")?;
    let missing = root.path().join("absent-worker");
    for worker in [None, Some(missing.as_path())] {
        let live =
            Extensions::load_initial(root.path(), worker, Arc::new(NoRpc), WorkerStartup::Initial)
                .await?;
        let issues = live.issues();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["family"], "legacy");
        assert!(issues[0].get("plugin").is_some_and(Value::is_null));
        assert!(issues[0]["error"].as_str().unwrap().contains("worker"));
        let rows = live.registrations();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| row["plugin"] == "ping"));
        assert!(!live.needs_restart());
        live.check_health().await?;
        live.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
async fn bad_python_import_is_isolated_on_initial_load_and_rejects_strict_load() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
    fs::create_dir(root.path().join("data"))?;
    fs::write(
        plugins.join("alpha.py"),
        r#"import pyrogram
from pagermaid.listener import listener

@listener(command="first", block_process=True)
async def first(message):
    with open("calls.txt", "a") as calls:
        print(message.text, file=calls)
"#,
    )?;
    fs::write(
        plugins.join("broken.py"),
        r#"import os, pyrogram
from pagermaid.listener import listener

@listener(command="unfinished")
async def unfinished(message):
    raise AssertionError("failed plugin was dispatched")

with open("failed-imports.txt", "a") as starts:
    print(os.getpid(), file=starts)
raise RuntimeError("fixture import failure")
"#,
    )?;
    fs::write(
        plugins.join("zulu.py"),
        r#"import telethon
from pagermaid.listener import listener

@listener(command="last", block_process=True)
async def last(context):
    with open("calls.txt", "a") as calls:
        print(context.raw_text, file=calls)
"#,
    )?;

    let worker = Some(Path::new(&worker));
    let live =
        Extensions::load_initial(root.path(), worker, Arc::new(NoRpc), WorkerStartup::Initial)
            .await?;
    let issues = live.issues();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0]["family"], "legacy");
    assert_eq!(issues[0]["plugin"], "broken");
    assert!(
        issues[0]["error"]
            .as_str()
            .unwrap()
            .contains("fixture import failure"),
        "{issues:?}"
    );
    assert!(!live.needs_restart());
    live.check_health().await?;
    let starts = root.path().join("failed-imports.txt");
    assert_eq!(fs::read_to_string(&starts)?.lines().count(), 1);

    let error = Extensions::load(root.path(), worker, Arc::new(NoRpc), WorkerStartup::Initial)
        .await
        .err()
        .context("strict loading accepted the failed plugin")?;
    let cause = format!("{error:#}");
    assert!(
        cause.contains("broken") && cause.contains("fixture import failure"),
        "{cause}"
    );
    let pids = fs::read_to_string(&starts)?;
    let pids: Vec<&str> = pids.lines().collect();
    assert_eq!(pids.len(), 2);
    assert_ne!(pids[0], pids[1]);
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new("/proc").join(pids[1]).exists(),
        "strict candidate still running"
    );

    let rows = live.registrations();
    assert!(rows
        .iter()
        .all(|row| matches!(row["plugin"].as_str(), Some("alpha" | "zulu"))));
    for (id, owner, text) in [(1, "alpha", ".first"), (2, "zulu", ".last")] {
        let row = rows
            .iter()
            .find(|row| row["plugin"] == owner && row["kind"] == "message")
            .with_context(|| format!("missing healthy registration for {owner}"))?;
        let event = serde_json::from_value(json!({
            "id": id, "chat_id": -123, "sender_id": 42, "outgoing": true, "text": text
        }))?;
        assert!(live.invoke_packet(row, &event, "", id).await?.stop);
    }
    live.shutdown().await?;
    assert_eq!(
        fs::read_to_string(root.path().join("calls.txt"))?
            .lines()
            .collect::<Vec<_>>(),
        [".first", ".last"]
    );
    Ok(())
}

#[test]
fn legacy_startup_issues_are_scoped_to_enabled_packages() -> Result<()> {
    let names = BTreeSet::from(["healthy".to_owned(), "broken".to_owned()]);
    let issue = StartupIssue {
        family: "legacy".into(),
        plugin: "broken".into(),
        error: "import failed".into(),
    };
    let registrations = vec![
        Registration::listener(pagermaid_router::Dialect::Pyro, "healthy", "0", "message"),
        Registration::listener(pagermaid_router::Dialect::Pyro, "broken", "1", "message"),
    ];
    let initial =
        LegacyReport::validate(names, registrations, vec![issue.clone()], LoadMode::Initial)?;
    assert_eq!(initial.registrations.len(), 1);
    assert_eq!(initial.registrations[0]["plugin"], "healthy");
    assert_eq!(
        initial.issues,
        [json!({"family":"legacy","plugin":"broken","error":"import failed"})]
    );

    let unknown = LegacyReport::validate(
        BTreeSet::from(["healthy".into()]),
        vec![],
        vec![issue],
        LoadMode::Initial,
    );
    let mut issues = Vec::new();
    assert!(LoadMode::Initial
        .accept(unknown, Family::Legacy, None, &mut issues)?
        .is_none());
    assert_eq!(issues.len(), 1);
    assert!(issues[0].get("plugin").is_some_and(Value::is_null));
    assert!(issues[0]["error"]
        .as_str()
        .unwrap()
        .contains("unknown or disabled plugin"));
    Ok(())
}
