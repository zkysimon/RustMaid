//! Exercise per-plugin settings on the Python-only CLI without requiring a worker.

use std::{fs, path::Path, process::Output, time::Duration};

use anyhow::{ensure, Context, Result};
use pagermaid_services::Services;
use serde_json::Value;
use tokio::{process::Command, time::timeout};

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

fn setting(root: &Path, plugin: &str, key: &str) -> Command {
    let mut cmd = app(root);
    cmd.args(["apt", "setting", plugin, key]);
    cmd
}

async fn get(root: &Path, plugin: &str, key: &str) -> Result<Value> {
    Ok(serde_json::from_slice(
        &success(&mut setting(root, plugin, key)).await?,
    )?)
}

#[tokio::test]
async fn rejects_invalid_scope_and_settings_bounds_without_committing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("plugins"))?;
    fs::write(root.join("plugins/services-test.py.disabled"), "# offline")?;
    let services = Services::open(root.join("data"))?;
    services.set_plugin_setting(PLUGIN, "label", Some("keep"))?;
    for name in ["pm:missing", "../services-test"] {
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

    // Each pre-existing entry is a valid setting value. Replacing the short label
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

    assert_eq!(get(root, PLUGIN, "label").await?, "keep");
    success(setting(root, PLUGIN, "label").arg("--unset")).await?;
    assert_eq!(get(root, PLUGIN, "label").await?, Value::Null);
    Ok(())
}
