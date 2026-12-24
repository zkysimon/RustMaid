use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

// These two test-only plugins record the types delivered by the real SDKs.
const PYRO: &str = r#"import json
from pagermaid import bot
from pyrogram import Client
from pyrogram.types import Message

@bot.on_message()
async def observe(client, message):
    assert isinstance(client, Client) and message._client is bot
    assert isinstance(message, Message)
    with open("observed.ndjson", "a", encoding="utf-8") as out:
        print(json.dumps(["pyro", message.id, message.chat.id, str(message.text)]), file=out)
"#;

const MODIFY: &str = r#"import json
from pagermaid import bot
from telethon import events

@bot.on(events.NewMessage())
async def observe(event):
    assert isinstance(event, events.NewMessage.Event) and event.client is bot
    with open("observed.ndjson", "a", encoding="utf-8") as out:
        print(json.dumps(["modify", event.id, event.chat_id, event.raw_text]), file=out)
"#;

fn replay(root: &Path, path: &Path) -> Result<std::process::Output> {
    let executable =
        env::var_os("PAGERMAID_TEST_APP").unwrap_or_else(|| env!("CARGO_BIN_EXE_rustmaid").into());
    let app = Path::new(&executable);
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            app.with_file_name(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX))
        });
    Ok(Command::new(app)
        .arg("--root")
        .arg(root)
        .arg("--legacy-host")
        .arg(worker)
        .arg("replay")
        .arg(path)
        .env_remove("PGM_LANGUAGE")
        .output()?)
}

#[test]
#[ignore = "requires the legacy host and its pinned Telegram SDKs"]
fn pyro_and_modify_each_observe_one_account_update() -> Result<()> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("pyro_probe.py"), PYRO)?;
    fs::write(directory.join("modify_probe.py"), MODIFY)?;
    fs::create_dir(root.path().join("data"))?;
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        r#"{"pyro_probe":"pyro","modify_probe":"modify"}"#,
    )?;
    let update = include_str!("../../../rust-tests/fixtures/events.ndjson")
        .lines()
        .next()
        .unwrap();
    let event: Value = serde_json::from_str(update)?;
    let input = root.path().join("one.ndjson");
    fs::write(&input, update)?;
    let run = replay(root.path(), &input)?;
    ensure!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    ensure!(
        run.stdout.is_empty(),
        "observers unexpectedly emitted an action"
    );
    let observations =
        fs::read_to_string(root.path().join("observed.ndjson")).context("SDK observations")?;
    let mut families = Vec::new();
    for line in observations.lines() {
        let row: Value = serde_json::from_str(line)?;
        ensure!(
            row[1] == event["id"] && row[2] == event["chat_id"] && row[3] == event["text"],
            "SDK event differs from the input: {row}"
        );
        families.push(row[0].as_str().context("missing family")?.to_owned());
    }
    families.sort();
    assert_eq!(families, ["modify", "pyro"]);
    println!("one update, one Pyrogram callback and one Telethon callback");
    Ok(())
}

#[test]
#[ignore = "requires the legacy host and its pinned Telegram SDKs"]
fn language_change_reaches_already_installed_python_plugins() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("plugins"))?;
    fs::create_dir(root.path().join("data"))?;
    let config = include_str!("../../../config.gen.yml").replace(
        "application_language: \"zh-cn\"",
        "application_language: \"en\"",
    );
    fs::write(root.path().join("data/config.yml"), config)?;
    fs::write(
        root.path().join("plugins/probe_lang.py"),
        r#"from pagermaid.listener import listener
from pagermaid.config import Config

@listener(command="probe_lang")
async def probe_lang(message):
    with open("observed-language.txt", "a", encoding="utf-8") as output:
        print(Config.LANGUAGE, file=output)
"#,
    )?;
    let input = root.path().join("language.ndjson");
    let lines = [",probe_lang", ",lang zh-cn", ",probe_lang"]
        .iter()
        .enumerate()
        .map(|(i, text)| {
            serde_json::json!({"id":i+1,"chat_id":101,"sender_id":101,"outgoing":true,"text":text})
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&input, lines)?;
    let run = replay(root.path(), &input)?;
    ensure!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let records = String::from_utf8(run.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    // Reload may cross the slow-command threshold on a cold or busy worker.
    // If present, the progress edit and the final receipt must target the same command.
    ensure!(
        matches!(records.len(), 1 | 2)
            && records.iter().all(|r| r["action"]["op"] == "edit"
                && r["action"]["chat_id"] == 101
                && r["action"]["message_id"] == 2)
            && (records.len() == 1
                || matches!(
                    records[0]["action"]["text"].as_str(),
                    Some("正在重载插件…" | "Reloading plugins…")
                ))
            && records
                .last()
                .and_then(|r| r["action"]["text"].as_str())
                .is_some_and(|text| text.contains("zh-cn")),
        "unexpected language actions: {records:?}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("observed-language.txt"))?
            .lines()
            .collect::<Vec<_>>(),
        ["en", "zh-cn"]
    );
    Ok(())
}
