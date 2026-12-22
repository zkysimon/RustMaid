use anyhow::{ensure, Context, Result};
use std::{env, fs, path::PathBuf, time::Duration};
use tokio::{process::Command, time::timeout};

#[tokio::test]
#[ignore = "requires the optional legacy host with both pinned SDKs"]
async fn managed_dispatcher_first_reaches_the_root_router_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    let plugins = root.path().join("plugins");
    fs::create_dir(&plugins)?;
    fs::write(
        plugins.join("sdk_dispatcher.py"),
        include_str!("../../legacy-facade/tests/fixtures/sdk_dispatcher.py"),
    )?;
    let input = root.path().join("events.ndjson");
    fs::write(
        &input,
        r#"{"id":1,"chat_id":101,"sender_id":101,"outgoing":true,"text":"sdk dispatch"}"#,
    )?;
    let app = PathBuf::from(
        env::var_os("PAGERMAID_TEST_APP").unwrap_or_else(|| env!("CARGO_BIN_EXE_rustmaid").into()),
    );
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app.with_file_name(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX))
        });
    let output = timeout(
        Duration::from_secs(60),
        Command::new(&app)
            .arg("--root")
            .arg(root.path())
            .arg("--legacy-host")
            .arg(worker)
            .arg("replay")
            .arg(input)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "replay failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = fs::read_to_string(root.path().join("dispatcher-calls.txt")).with_context(|| {
        format!(
            "no callbacks recorded: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })?;
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        ["lower", "positional", "front", "tail", "bot"]
    );
    Ok(())
}
