//! Replays through the actual account dispatcher, its legacy worker and the
//! two real SDKs. The two tiny plugin fixtures exist only in their temp instances.

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

const PROBE: &str = r#"from pathlib import Path
from pagermaid.enums.command import CommandHandler
from pagermaid.listener import listener
from pagermaid.modules.help import help_raw_command
from pagermaid.modules.status import status
from pagermaid.modules.sudo import sudo_on

assert isinstance(help_raw_command, CommandHandler)
previous_owner_message = None

@listener(command="bridgehelp", outgoing=True, ignore_edited=True)
async def outgoing(message):
    global previous_owner_message
    previous_owner_message = message
    await help_raw_command(message)

@listener(command="bridgestatus", outgoing=True, ignore_edited=True)
async def overview(message):
    await status(message)

async def incoming(message):
    assert previous_owner_message.id == 617 and message.id == 618
    for command in (help_raw_command, sudo_on):
        try:
            await command(previous_owner_message)
        except Exception as error:
            if "command permission denied" not in str(error):
                raise
        else:
            raise AssertionError("an ungranted incoming packet ran a built-in")
    Path(__file__).resolve().parents[1].joinpath("denied").write_text(str(message.id))
"#;

const PYRO: &str = r#"
listener(incoming=True, outgoing=False, ignore_edited=True)(incoming)
"#;

const MODIFY: &str = r#"
from pagermaid import bot
from telethon import events

@bot.on(events.Raw)
async def observe(update):
    message = getattr(update, "message", None)
    if message is not None and not message.out:
        await incoming(message)
"#;

fn binaries() -> Result<(PathBuf, PathBuf)> {
    let name = format!("rustmaid{}", env::consts::EXE_SUFFIX);
    let bin = match env::var_os("PAGERMAID_TEST_BIN") {
        Some(dir) => PathBuf::from(dir),
        None => env::current_exe()?
            .ancestors()
            .find(|dir| dir.join(&name).is_file())
            .context("set PAGERMAID_TEST_BIN to the directory containing the built app and worker")?
            .to_owned(),
    };
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .map(PathBuf::from)
        .unwrap_or_else(|| bin.join(format!("pagermaid-legacy-host{}", env::consts::EXE_SUFFIX)));
    Ok((bin.join(name).canonicalize()?, worker.canonicalize()?))
}

const CHAT: i64 = -1_000_000_000_901;

fn instance(dialect: &str, source: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir(root.join("plugins"))?;
    fs::create_dir(root.join("data"))?;
    fs::write(root.join("plugins/probe.py"), source)?;
    fs::write(
        root.join("data/plugin_dialects.json"),
        json!({"probe":dialect}).to_string(),
    )?;
    Ok(dir)
}

fn replay(app: &Path, worker: &Path, dialect: &str, observer: &str) -> Result<()> {
    let dir = instance(dialect, &format!("{PROBE}{observer}"))?;
    let root = dir.path();
    let outgoing = json!({"id":617,"chat_id":CHAT,"sender_id":101,"outgoing":true,"kind":"message",
        "topic_id":29,"text":",bridgehelp id","raw":{"self_id":101,"dc_id":2}});
    let incoming = json!({"id":618,"chat_id":CHAT,"sender_id":303,"outgoing":false,"kind":"message",
        "topic_id":31,"text":"ordinary incoming","raw":{"self_id":101,"dc_id":2}});
    let expected = json!({"op":"edit","chat_id":CHAT,"message_id":617,
                          "extra":{"topic_id":29,"no_webpage":true}});
    let actions = run(
        app,
        worker,
        root,
        dialect,
        &[
            outgoing,
            incoming,
            json!({"id":619,"chat_id":CHAT,"sender_id":101,"outgoing":true,
            "kind":"message","topic_id":33,"text":",bridgestatus health","raw":{"self_id":101,"dc_id":2}}),
        ],
        &[
            json!({"expect":expected,"value":null}),
            json!({"expect":{
            "op":"edit","chat_id":CHAT,"message_id":619,"extra":{"topic_id":33}
        },"value":null}),
        ],
    )?;
    ensure!(
        actions.len() == 2 && actions.iter().all(|row| row["type"] == "action"),
        "{dialect}: {actions:?}"
    );
    let overview = &actions[1]["action"];
    ensure!(
        overview["message_id"] == 619
            && overview["extra"]["topic_id"] == 33
            && overview["text"]
                .as_str()
                .is_some_and(|text| text.contains("grammers (TL ") && text.contains('%')),
        "{dialect}: expected the native status overview"
    );
    let action = &actions[0]["action"];
    ensure!(
        action["text"]
            .as_str()
            .is_some_and(|s| s.to_lowercase().contains("id")),
        "{dialect}: {action}"
    );
    for key in ["op", "chat_id", "message_id"] {
        ensure!(
            action[key] == expected[key],
            "{dialect}: unexpected {key} in {action}"
        );
    }
    let extra = &action["extra"];
    ensure!(
        extra["topic_id"] == 29 && extra["no_webpage"] == true,
        "{dialect}: wrong help reply options: {extra}"
    );
    let entities = extra["entities"]
        .as_array()
        .context("missing help formatting")?;
    for style in ["bold", "code"] {
        ensure!(
            entities.iter().any(|entity| entity["type"] == style),
            "{dialect}: missing {style} in help reply: {entities:?}"
        );
    }
    ensure!(
        fs::read_to_string(root.join("denied"))
            .context("incoming callback never confirmed its denials")?
            == "618"
    );
    Ok(())
}

fn run(
    app: &Path,
    worker: &Path,
    root: &Path,
    dialect: &str,
    events: &[Value],
    responses: &[Value],
) -> Result<Vec<Value>> {
    for (name, records) in [("events.ndjson", events), ("responses.ndjson", responses)] {
        let mut file = fs::File::create(root.join(name))?;
        for record in records {
            serde_json::to_writer(&mut file, record)?;
            writeln!(file)?;
        }
    }
    let run = Command::new(app)
        .current_dir(root)
        .arg("--root")
        .arg(root)
        .arg("--legacy-host")
        .arg(worker)
        .args(["replay", "events.ndjson", "--responses", "responses.ndjson"])
        .output()?;
    ensure!(
        run.status.success(),
        "{dialect} replay failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let actions = String::from_utf8(run.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    Ok(actions)
}

fn check_published_handlers(app: &Path) -> Result<()> {
    let root = tempfile::tempdir()?;
    let run = Command::new(app)
        .current_dir(root.path())
        .arg("--root")
        .arg(root.path())
        .arg("plugins")
        .output()?;
    ensure!(
        run.status.success(),
        "load root registrations: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let document: Value = serde_json::from_slice(&run.stdout)?;
    let rows = document["registrations"]
        .as_array()
        .context("root registration table")?;
    for &(module, exports) in crate::commands::COMMANDS {
        for export in exports {
            ensure!(
                rows.iter().any(|r| r["builtin"] == true
                    && r["handler"] == export.method
                    && r["command"].is_string()),
                "pagermaid.modules.{module}.{} has no registered root handler {:?}",
                export.name,
                export.method
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires the built app, legacy worker and pinned SDKs"]
fn direct_builtins_keep_packet_authority_and_topic_in_both_dialects() -> Result<()> {
    let (app, worker) = binaries()?;
    check_published_handlers(&app)?;
    replay(&app, &worker, "pyro", PYRO)?;
    replay(&app, &worker, "modify", MODIFY)
}

const CONNECTION_PROBE: &str = r#"from pathlib import Path
from pagermaid.listener import listener
from pagermaid.modules.status import connection
from pagermaid.version import pgm_telethon

@listener(command="authorizedprobe", ignore_edited=True)
async def authorized(client, message):
    try:
        if pgm_telethon:
            await connection(context=message)
        else:
            await connection(client=client, message=message)
    except (PermissionError, RuntimeError) as error:
        if "command permission denied" not in str(error):
            raise
        result = "denied"
    else:
        result = "granted"
    with Path(__file__).resolve().parents[1].joinpath("calls").open("a") as log:
        print(message.id, result, file=log)
"#;

fn compare_connection(app: &Path, worker: &Path, dialect: &str) -> Result<()> {
    const OWNER: i64 = 101;
    const CALLER: i64 = 303;
    let dir = instance(dialect, CONNECTION_PROBE)?;
    let root = dir.path();
    let event = |id: i64, sender: i64, text: &str| {
        json!({
            "id": id, "chat_id": CHAT, "sender_id": sender, "outgoing": sender == OWNER,
            "kind": "message", "topic_id": 29, "text": text, "raw": {"self_id": OWNER, "dc_id": 2}
        })
    };
    let events = [
        event(799, OWNER, ",sudo on"),
        event(800, OWNER, ",sudo add 303"),
        event(801, OWNER, ",sudo uaddp plugins.authorizedprobe 303"),
        event(802, CALLER, "/connection"),
        event(803, CALLER, "/authorizedprobe"),
        event(804, OWNER, ",sudo uaddp modules.connection 303"),
        event(805, CALLER, "/connection"),
        event(806, CALLER, "/authorizedprobe"),
    ];
    let action = |op: &str, message_id: i64| {
        json!({
            "expect":{"op":op,"chat_id":CHAT,"message_id":message_id,"extra":{"topic_id":29}},
            "value":null
        })
    };
    // Boxed help.getNearestDc and nearestDc(country="ZZ", this_dc=2, nearest_dc=4)
    // serialized by the pinned Telegram SDK.
    let nearest = json!({"expect":{"op":"raw","chat_id":CHAT,"extra":{"tl":"JjCzHw=="}},
                         "value":{"tl":"dRcajgJaWgACAAAABAAAAA=="}});
    let responses = [
        action("edit", 799),
        action("edit", 800),
        action("edit", 801),
        action("edit", 804),
        nearest.clone(),
        action("reply", 805),
        nearest,
        action("reply", 806),
    ];
    let frames = run(app, worker, root, dialect, &events, &responses)?;
    // Before the target grant, the plugin ran and saw the denial. Neither
    // incoming path could consume an RPC or send a Telegram reply.
    ensure!(
        fs::read_to_string(root.join("calls"))?
            .lines()
            .eq(["803 denied", "806 granted"]),
        "{dialect}: unexpected outcomes from the imported command"
    );
    ensure!(
        frames.len() == responses.len(),
        "{dialect}: unexpected actions {frames:?}"
    );
    let direct = &frames[5]["action"];
    let imported = &frames[7]["action"];
    ensure!(
        direct["text"] == imported["text"]
            && direct["text"]
                .as_str()
                .is_some_and(|s| ["ZZ", "2", "4"].iter().all(|part| s.contains(part))),
        "{dialect}: nearest-DC replies differ or lack fixture data: {direct} / {imported}"
    );
    Ok(())
}

#[test]
#[ignore = "requires the built app, legacy worker and pinned SDKs"]
fn granted_incoming_connection_matches_direct_and_denies_without_its_grant() -> Result<()> {
    let (app, worker) = binaries()?;
    compare_connection(&app, &worker, "pyro")?;
    compare_connection(&app, &worker, "modify")
}
