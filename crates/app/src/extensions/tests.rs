use std::fs;

use async_trait::async_trait;
use pagermaid_model::Action;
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

#[tokio::test]
async fn old_component_directory_and_checkpoint_are_ignored_and_preserved() -> Result<()> {
    let root = tempfile::tempdir()?;
    let package = root.path().join("plugins/previous");
    let state = root.path().join("data/wasm/previous.json");
    fs::create_dir_all(&package)?;
    fs::create_dir_all(state.parent().unwrap())?;
    fs::write(package.join("plugin.toml"), "broken = [")?;
    fs::write(package.join("plugin.wasm"), b"not a component")?;
    fs::write(&state, b"existing user state")?;
    for mode in [LoadMode::Initial, LoadMode::Strict] {
        let runtime = Extensions::build(
            root.path(),
            None,
            Arc::new(NoRpc),
            mode,
            WorkerStartup::Initial,
            None,
            pagermaid_legacy_client::DEFAULT_CONCURRENCY,
        )
        .await?;
        assert!(runtime.registrations().is_empty() && runtime.issues().is_empty());
        assert!(!runtime.has_live_worker());
        runtime.shutdown().await?;
    }
    assert_eq!(fs::read(&state)?, b"existing user state");
    assert_eq!(fs::read(package.join("plugin.wasm"))?, b"not a component");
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
                .invoke_packet(handler, &event, false, packet_id)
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
        "id": 8, "chat_id": -123, "sender_id": 42, "outgoing": true, "text": ",slow"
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
            .invoke_packet(handler(unlimited_command)?, &event, false, 1)
            .await?;
        let result = extensions
            .invoke_packet(handler(!unlimited_command)?, &event, false, 2)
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
        assert!(!extensions.needs_restart());
        extensions.check_health().await?;
        extensions
            .invoke_packet(handler(unlimited_command)?, &event, false, 3)
            .await?;
        assert_eq!(
            extensions.python().unwrap().load()["callbacks"]["in_flight"],
            0
        );
        extensions.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn missing_legacy_worker_is_one_worker_wide_initial_issue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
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
        assert!(rows.is_empty());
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
    for (id, owner, text) in [(1, "alpha", ",first"), (2, "zulu", ",last")] {
        let row = rows
            .iter()
            .find(|row| row["plugin"] == owner && row["kind"] == "message")
            .with_context(|| format!("missing healthy registration for {owner}"))?;
        let event = serde_json::from_value(json!({
            "id": id, "chat_id": -123, "sender_id": 42, "outgoing": true, "text": text
        }))?;
        assert!(live.invoke_packet(row, &event, false, id).await?.stop);
    }
    live.shutdown().await?;
    assert_eq!(
        fs::read_to_string(root.path().join("calls.txt"))?
            .lines()
            .collect::<Vec<_>>(),
        [",first", ",last"]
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

#[test]
fn process_concurrency_is_bounded_and_compatible_with_existing_configs() -> Result<()> {
    assert_eq!(worker_concurrency(&json!({}))?, 64);
    for value in [json!(1), json!(" 32 "), json!(96), json!(256)] {
        assert!(worker_concurrency(&json!({"health":{"worker_concurrency":value}})).is_ok());
    }
    for value in [json!(0), json!(-1), json!(1.2), json!("bad"), json!(257)] {
        assert!(worker_concurrency(&json!({"health":{"worker_concurrency":value}})).is_err());
    }
    Ok(())
}
