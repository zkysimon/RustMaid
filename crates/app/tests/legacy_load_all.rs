//! Historical plugin API exercised through the app, the legacy subprocess and both SDKs.
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tokio::{process::Command, time::timeout};

/// All expected outgoing requests are updates.getState, answered locally with pts = 7.
async fn replay(root: &Path, texts: &[&str], expected_requests: usize) -> Result<()> {
    let events: Vec<_> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            json!({"id":i+1,"chat_id":101,"sender_id":101,"outgoing":true,"text":text}).to_string()
        })
        .collect();
    let state = json!({
        "expect": {"op":"raw","extra":{"tl":"KojU7Q=="}},
        "value": {"tl":"PipspQcAAAAAAAAAAAAAAAEAAAAAAAAA"}
    })
    .to_string();
    let input = root.join("events.ndjson");
    let responses = root.join("responses.ndjson");
    fs::write(&input, events.join("\n"))?;
    fs::write(&responses, vec![state; expected_requests].join("\n"))?;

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
            .arg("--root")
            .arg(root)
            .arg("--legacy-host")
            .arg(worker)
            .arg("replay")
            .arg(input)
            .arg("--responses")
            .arg(responses)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("plugin lifecycle did not finish")??;
    ensure!(
        output.status.success(),
        "replay {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let frames = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    assert_eq!(frames.len(), expected_requests);
    for frame in frames {
        assert_eq!(frame["type"], "action");
        assert_eq!(frame["action"]["op"], "raw");
        assert_eq!(frame["action"]["extra"]["tl"], "KojU7Q==");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the optional legacy host and the two pinned Telegram SDKs"]
async fn shared_command_has_the_same_single_owner_for_every_prefix() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    let plugins = root.join("plugins");
    fs::create_dir(&plugins)?;
    let data = root.join("data");
    pagermaid_services::Services::open(&data)?.update_prefixes("add", &["!!".into()])?;
    fs::write(
        data.join("plugin_dialects.json"),
        r#"{"alpha":"modify","beta":"pyro"}"#,
    )?;
    let source = r#"from pagermaid.listener import listener

@listener(command="shared_probe")
async def record(message):
    with open("selected.log", "a", encoding="utf-8") as trace:
        print(plugin_name, message.id, file=trace)
"#;
    for name in ["alpha", "beta"] {
        fs::write(
            plugins.join(format!("{name}.py")),
            format!("plugin_name = {name:?}\n{source}"),
        )?;
    }
    let commands = [
        ",shared_probe",
        "-shared_probe",
        "\u{ff0c}shared_probe",
        "!!shared_probe",
    ];
    for _ in 0..2 {
        replay(root, &commands, 0).await?;
    }
    let trace = fs::read_to_string(root.join("selected.log"))?;
    let owner = trace
        .split_whitespace()
        .next()
        .context("no command callback")?;
    assert!(matches!(owner, "alpha" | "beta"));
    let expected: Vec<_> = (1..=commands.len())
        .map(|id| format!("{owner} {id}"))
        .collect();
    assert_eq!(
        trace.lines().collect::<Vec<_>>(),
        [expected.as_slice(), expected.as_slice()].concat()
    );
    Ok(())
}

// Each dialect imports these functions from its actual module view.
const PLUGIN: &str = r#"
import asyncio
import inspect
from pathlib import Path
from pagermaid import bot
from pagermaid.common.plugin import plugin_manager
from pagermaid.common.reload import load_all, reload_all
from pagermaid.hook import Hook
from pagermaid.listener import listener

assert inspect.iscoroutinefunction(load_all) and str(inspect.signature(load_all)) == "()"

def record(what):
    with open(f"{dialect}.log", "a", encoding="utf-8") as output:
        print(version, what, file=output)

if version == "v2":
    assert Path(f"{dialect}.pre").read_text() == "v1"
record("import")

@Hook.load_success()
async def loaded():
    assert plugin_manager.get_local_plugin(dialect + "_probe") is not None
    # A child of the active lifecycle must not wait for its own parent.
    await asyncio.wait_for(asyncio.create_task(load_all()), 5)
    assert await reload_all() is None
    record("loaded")

@Hook.on_startup()
async def started():
    record("startup")

@Hook.reload_preprocessor()
async def retiring():
    assert await load_all() is None
    Path(f"{dialect}.pre").write_text(version)
    record("reload_pre")

@listener(command="compatload_" + dialect)
async def load_from_plugin(message):
    Path("plugins/inventory_only.py.disabled").touch()
    assert await load_all() is None
    assert plugin_manager.get_local_plugin("inventory_only").status is False
    record(f"load-return {message.id}")
"#;

const PYRO: &str = r#"
import builtins
import gc
import os
import weakref
from pagermaid import _bridge
from pyrogram import filters, raw

@bot.on_message(filters.regex("^probe$"))
async def probe(client, message):
    state = await client.invoke(raw.functions.updates.GetState())
    assert state.pts == 7
    record(f"probe {message.id}")

@listener(command="replace_probes")
async def replace_probes(message):
    async def old_task():
        try:
            await asyncio.Event().wait()
        finally:
            Path("old-task-finished").touch()

    task = asyncio.create_task(old_task())
    await asyncio.sleep(0)
    builtins.previous_probe = os.getpid(), [weakref.ref(obj) for obj in (bot, _bridge, _bridge.runtime, task)]
    for source in Path("next").glob("*.py"):
        source.replace(Path("plugins") / source.name)
    assert await reload_all() is None
    # This RPC still belongs to the old packet after the new routes go live.
    state = await bot.invoke(raw.functions.updates.GetState())
    assert state.pts == 7
    record(f"reload-return {message.id}")

@listener(command="check_retirement")
async def check_retirement(message):
    pid, refs = builtins.previous_probe
    assert os.getpid() == pid
    # The triggering packet must finish before the parent can retire its generation.
    for attempt in range(100):
        await asyncio.sleep(.02)
        gc.collect()
        if Path("old-task-finished").exists() and all(ref() is None for ref in refs):
            Path("retirement-verified").touch()
            return
    raise AssertionError("retired generation still owns SDK objects or background tasks")
"#;

const MODIFY: &str = r#"
from telethon import events, functions

@bot.on(events.NewMessage(pattern="^probe$"))
async def probe(event):
    state = await bot(functions.updates.GetStateRequest())
    assert state.pts == 7
    record(f"probe {event.id}")
"#;

#[tokio::test]
#[ignore = "requires the optional legacy host and the two pinned Telegram SDKs"]
async fn legacy_load_all_then_reload_dispatches_each_handler_once() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    for (dir, version) in [("plugins", "v1"), ("next", "v2")] {
        fs::create_dir(root.join(dir))?;
        for (dialect, implementation) in [("pyro", PYRO), ("modify", MODIFY)] {
            let source =
                format!("dialect = {dialect:?}\nversion = {version:?}\n{PLUGIN}{implementation}");
            fs::write(root.join(dir).join(format!("{dialect}_probe.py")), source)?;
        }
    }
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )?;
    pagermaid_services::Services::open(root.join("data"))?
        .update_prefixes("add", &["!!".into()])?;
    replay(
        root,
        &[
            "probe",
            "!!compatload_pyro",
            "!!compatload_modify",
            "probe",
            ",replace_probes",
            "probe",
            "!!compatload_modify",
            "probe",
            "!!check_retirement",
        ],
        9,
    )
    .await?;
    assert!(root.join("retirement-verified").is_file());
    for (dialect, first_loads, second_loads) in [
        ("pyro", vec!["load-return 2", "reload-return 5"], vec![]),
        ("modify", vec!["load-return 3"], vec!["load-return 7"]),
    ] {
        let trace = fs::read_to_string(root.join(format!("{dialect}.log")))?;
        for (version, loads, hooks, probes) in [
            (
                "v1",
                first_loads,
                vec![
                    "loaded",
                    "startup",
                    "loaded",
                    "startup",
                    "loaded",
                    "startup",
                    "reload_pre",
                ],
                vec!["probe 1", "probe 4"],
            ),
            (
                "v2",
                second_loads,
                vec!["loaded", "loaded", "startup"],
                vec!["probe 6", "probe 8"],
            ),
        ] {
            let calls: Vec<_> = trace
                .lines()
                .filter_map(|row| row.split_once(' '))
                .filter(|(v, _)| *v == version)
                .map(|(_, call)| call)
                .collect();
            assert_eq!(
                calls.iter().filter(|v| **v == "import").count(),
                1,
                "{dialect}: {trace}"
            );
            assert_eq!(
                calls
                    .iter()
                    .copied()
                    .filter(|v| v.contains("-return"))
                    .collect::<Vec<_>>(),
                loads,
                "{dialect}: {trace}"
            );
            assert_eq!(
                calls
                    .iter()
                    .copied()
                    .filter(|v| matches!(*v, "loaded" | "startup" | "reload_pre"))
                    .collect::<Vec<_>>(),
                hooks,
                "{dialect}: {trace}"
            );
            assert_eq!(
                calls
                    .iter()
                    .copied()
                    .filter(|v| v.starts_with("probe "))
                    .collect::<Vec<_>>(),
                probes,
                "{dialect}: {trace}"
            );
        }
        println!("{dialect}: one module import per generation; handled IDs 1, 4 on v1 and 6, 8 on v2, once each");
    }
    println!(
        "9 expected SDK requests; load-success/startup order and nested lifecycle calls verified"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the optional legacy host and the two pinned Telegram SDKs"]
async fn load_all_activates_only_newly_listed_modules_in_the_same_worker() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    fs::create_dir(root.join("plugins"))?;
    fs::create_dir(root.join("data"))?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        r#"{"driver":"pyro","late":"pyro"}"#,
    )?;
    fs::write(
        root.join("plugins/driver.py"),
        r#"import asyncio
from pathlib import Path
from pagermaid.common.reload import load_all
from pagermaid.common.plugin import plugin_manager
from pagermaid.listener import listener
from pagermaid.modules import plugin_list

with open("driver.log", "a") as log:
    print("import", file=log)
saved = None

@listener(command="place")
async def place(message):
    Path("next.source").replace("plugins/late.py")
    Path("data/plugin_dialects.json").write_text('{"driver":"pyro","late":"modify"}')
    assert await load_all() is None
    assert plugin_manager.get_local_plugin("late") is not None
    assert "late" not in plugin_list and not Path("late.log").exists()

@listener(command="list_late")
async def add(message):
    global saved
    plugin_list.extend(["not_installed", "late"])
    results = await asyncio.gather(load_all(), load_all())
    assert results == [None, None] and "not_installed" not in plugin_list
    from plugins.late import probe
    if saved is None:
        saved = probe
    assert saved is probe
    with open("driver.log", "a") as log:
        print(message.id, file=log)
"#,
    )?;
    fs::write(
        root.join("next.source"),
        r#"from pagermaid import bot
from telethon import events, functions

with open("late.log", "a") as log:
    print("import", file=log)

@bot.on(events.NewMessage(pattern="^late$"))
async def probe(event):
    result = await bot(functions.updates.GetStateRequest())
    assert result.pts == 7
    with open("late.log", "a") as log:
        print(event.id, file=log)
"#,
    )?;
    replay(
        root,
        &[",place", "late", ",list_late", "late", ",list_late", "late"],
        2,
    )
    .await?;
    assert_eq!(
        fs::read_to_string(root.join("driver.log"))?
            .lines()
            .collect::<Vec<_>>(),
        ["import", "3", "5"]
    );
    assert_eq!(
        fs::read_to_string(root.join("late.log"))?
            .lines()
            .collect::<Vec<_>>(),
        ["import", "4", "6"]
    );
    println!("unlisted module: 0 calls; listed module: 1 import, 2 updates, 2 SDK requests; cached callback identity preserved");
    Ok(())
}
