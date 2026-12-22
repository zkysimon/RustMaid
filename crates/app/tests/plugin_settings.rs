//! Exercise the public setting command and the real v1 WIT import in the services-test component.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use pagermaid_services::Services;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

const PLUGIN: &str = "services-test";

fn app(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustmaid"));
    command.arg("--root").arg(root).kill_on_drop(true);
    command
}

async fn run(command: &mut Command) -> Result<Output> {
    Ok(timeout(Duration::from_secs(30), command.output())
        .await
        .context("CLI timed out")??)
}

async fn success(command: &mut Command) -> Result<Vec<u8>> {
    let result = run(command).await?;
    ensure!(
        result.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

async fn install(root: &Path, package: &Path) -> Result<()> {
    success(app(root).args(["plugin", "install"]).arg(package)).await?;
    Ok(())
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../wasm/tests/fixtures/services")
}

fn setting(root: &Path, plugin: &str, key: &str) -> Command {
    let mut cmd = app(root);
    cmd.args(["plugin", "setting", plugin, key]);
    cmd
}

async fn get(root: &Path, plugin: &str, key: &str) -> Result<Value> {
    Ok(serde_json::from_slice(
        &success(&mut setting(root, plugin, key)).await?,
    )?)
}

fn event(id: i64) -> Value {
    json!({"id":id,"chat_id":-123,"sender_id":42,"outgoing":true,"topic_id":19,"text":",pm:exercise"})
}

fn check_reply(line: &str, id: i64, expected: &str) -> Result<()> {
    let frame: Value = serde_json::from_str(line)?;
    ensure!(
        frame
            == json!({"type":"action","action":{
                "op":"reply","chat_id":-123,"message_id":id,"extra":{"topic_id":19},"text":expected
            }}),
        "unexpected guest reply: {frame}"
    );
    Ok(())
}

async fn exercise(
    input: &mut ChildStdin,
    replies: &mut Lines<BufReader<ChildStdout>>,
    id: i64,
    label: &str,
) -> Result<()> {
    input
        .write_all(format!("{}\n", event(id)).as_bytes())
        .await?;
    input.flush().await?;
    check_reply(
        &replies.next_line().await?.context("missing guest reply")?,
        id,
        label,
    )
}

#[tokio::test]
async fn cli_and_live_service_writes_reach_only_the_selected_guest() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("instance");
    install(&root, &fixture()).await?;
    let other = dir.path().join("ping");
    fs::create_dir(&other)?;
    fs::write(
        other.join("plugin.toml"),
        include_str!("../../../examples/ping/plugin.toml")
            .replace(r#"["reply"]"#, r#"["reply","settings"]"#),
    )?;
    fs::copy(
        fixture().with_file_name("ping.wasm"),
        other.join("plugin.wasm"),
    )?;
    install(&root, &other).await?;

    assert_eq!(get(&root, PLUGIN, "label").await?, Value::Null);
    success(setting(&root, "pm:ping", "label").arg("other scope")).await?;
    success(setting(&root, "pm:services-test", "label").arg("from CLI")).await?;
    assert_eq!(get(&root, PLUGIN, "label").await?, "from CLI");

    // An older standalone checkpoint still exists. Its read-only settings
    // must never override the bound service or acquire a copy of live values.
    let checkpoint = root.join("data/wasm/services-test.json");
    fs::create_dir_all(checkpoint.parent().unwrap())?;
    fs::write(
        &checkpoint,
        serde_json::to_vec(&json!({
            "plugin_id":PLUGIN,"kv":{},"timers":{},"settings":{"label":"old explicit checkpoint"}
        }))?,
    )?;
    let services = Services::open(root.join("data"))?;
    let mut replay = app(&root)
        .args(["replay", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    timeout(Duration::from_secs(30), async {
        let mut input = replay.stdin.take().context("missing stdin")?;
        let mut replies = BufReader::new(replay.stdout.take().context("missing stdout")?).lines();
        exercise(&mut input, &mut replies, 1, "from CLI").await?;
        services.set_plugin_setting(PLUGIN, "label", Some("changed during replay"))?;
        exercise(&mut input, &mut replies, 2, "changed during replay").await?;
        drop(input);
        ensure!(
            replies.next_line().await?.is_none(),
            "unexpected extra guest action"
        );
        ensure!(replay.wait().await?.success(), "replay failed");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("settings replay timed out")??;
    let saved: Value = serde_json::from_slice(&fs::read(checkpoint)?)?;
    assert_eq!(
        saved["settings"],
        json!({"label": "old explicit checkpoint"})
    );
    assert_eq!(saved["kv"]["message"], ",pm:exercise");

    success(setting(&root, PLUGIN, "label").arg("--unset")).await?;
    assert_eq!(get(&root, PLUGIN, "label").await?, Value::Null);
    assert_eq!(get(&root, "ping", "label").await?, "other scope");
    let input = dir.path().join("event.ndjson");
    fs::write(&input, event(3).to_string())?;
    let output = success(app(&root).arg("replay").arg(input)).await?;
    check_reply(std::str::from_utf8(&output)?.trim_end(), 3, "")?;
    Ok(())
}

#[tokio::test]
async fn rejects_invalid_scope_and_wit_bounds_without_committing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    install(root, &fixture()).await?;
    let services = Services::open(root.join("data"))?;
    services.set_plugin_setting(PLUGIN, "label", Some("keep"))?;
    for name in ["pm:missing", "legacy:services-test", "../services-test"] {
        assert!(!run(setting(root, name, "label").arg("unexpected"))
            .await?
            .status
            .success());
    }
    assert!(!run(setting(root, PLUGIN, &"雪".repeat(43)).arg("x"))
        .await?
        .status
        .success());
    assert!(
        !run(setting(root, PLUGIN, "label").arg("x".repeat(16 * 1024 + 1)))
            .await?
            .status
            .success()
    );
    assert!(
        !run(setting(root, PLUGIN, "label").args(["erase", "--unset"]))
            .await?
            .status
            .success()
    );

    // Each pre-existing entry is a valid WIT value. Replacing the short label
    // with one more maximum-size value would exceed the per-plugin map quota.
    let big = "x".repeat(16 * 1024);
    for i in 0..7 {
        services.set_plugin_setting(PLUGIN, &format!("large-{i}"), Some(&big))?;
    }
    assert!(!run(setting(root, PLUGIN, "label").arg(&big))
        .await?
        .status
        .success());
    assert_eq!(get(root, PLUGIN, "label").await?, "keep");
    for i in 8..64 {
        services.set_plugin_setting(PLUGIN, &format!("key-{i}"), Some(""))?;
    }
    assert!(!run(setting(root, PLUGIN, "sixty-fifth").arg("x"))
        .await?
        .status
        .success());
    assert_eq!(services.plugin_settings(PLUGIN)?.len(), 64);
    assert!(services.plugin_setting(PLUGIN, "sixty-fifth")?.is_none());

    let manifest = root.join("plugins/services-test/plugin.toml");
    let original = fs::read_to_string(&manifest)?;
    fs::write(&manifest, original.replace(r#""settings", "#, ""))?;
    assert!(!run(setting(root, PLUGIN, "label").arg("--unset"))
        .await?
        .status
        .success());
    assert_eq!(
        services.plugin_setting(PLUGIN, "label")?.as_deref(),
        Some("keep")
    );
    Ok(())
}
