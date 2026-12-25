//! Long, fully offline replay through a real Pyro+Modify worker.
//! Run with PAGERMAID_TEST_LEGACY_HOST and both pinned SDKs installed.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{collections::BTreeSet, env, fs, io::Write, process::Command};

#[test]
#[ignore = "30,000 packets through the Python worker with pinned Pyrogram and Telethon"]
fn thirty_thousand_updates_across_python_plugin_generations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let app =
        env::var_os("PAGERMAID_TEST_APP").unwrap_or_else(|| env!("CARGO_BIN_EXE_rustmaid").into());
    let worker = env::var_os("PAGERMAID_TEST_LEGACY_HOST")
        .or_else(|| env::var_os("PAGERMAID_LEGACY_HOST"))
        .context("set PAGERMAID_TEST_LEGACY_HOST to the Python compatibility worker")?;
    let run = |args: &[&str]| -> Result<Vec<u8>> {
        let out = Command::new(&app)
            .arg("--root")
            .arg(root)
            .arg("--legacy-host")
            .arg(&worker)
            .args(args)
            .env("PGM_LANGUAGE", "en")
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    };
    run(&["init"])?;
    for (plugin, sdk) in [("soak_pyro", "pyrogram"), ("soak_modify", "telethon")] {
        fs::write(root.join(format!("plugins/{plugin}.py")), format!(
            "import {sdk}\nfrom pagermaid.listener import listener\n@listener(command='{plugin}')\nasync def cmd(m):\n    with open('seen', 'a') as f: print('{plugin}', m.id, file=f)\n"
        ))?;
    }
    let mut expected = BTreeSet::new();
    let mut expected_receipts = BTreeSet::new();
    let mut python_enabled = true;
    for boot in 0..2 {
        let input = root.join(format!("events-{boot}.ndjson"));
        {
            let mut file = fs::File::create(&input)?;
            for i in 1..=15_000i64 {
                let id = boot * 15_000 + i;
                let text = match i % 2500 {
                    500 => "-reload",
                    1000 => {
                        python_enabled = false;
                        "-apt disable soak_pyro"
                    }
                    2000 => {
                        python_enabled = true;
                        "-apt enable soak_pyro"
                    }
                    n if n % 100 == 1 => "-soak_modify",
                    n if n % 100 == 2 => "-soak_pyro",
                    _ => "ordinary message",
                };
                if text == "-soak_modify" || (text == "-soak_pyro" && python_enabled) {
                    expected.insert(format!("{} {id}", &text[1..]));
                }
                if text == "-reload" || text.starts_with("-apt ") {
                    expected_receipts.insert(id);
                }
                writeln!(
                    file,
                    "{}",
                    json!({"id":id,"chat_id":-100101,"sender_id":7,"outgoing":true,"text":text,"topic_id":17,"raw":{"self_id":7}})
                )?;
            }
        }
        let bytes = run(&["replay", input.to_str().context("non-UTF8 input")?])?;
        let mut receipts = BTreeSet::new();
        for line in std::str::from_utf8(&bytes)?.lines() {
            let row: Value = serde_json::from_str(line)?;
            let action = &row["action"];
            ensure!(
                action["op"] == "edit"
                    && action["chat_id"] == -100101
                    && action["extra"]["topic_id"] == 17,
                "unexpected action: {action}"
            );
            let id = action["message_id"]
                .as_i64()
                .context("missing message ID")?;
            ensure!(
                expected_receipts.contains(&id),
                "unexpected management reply {id}"
            );
            let text = action["text"].as_str().context("missing receipt text")?;
            if matches!(text, "Reloading plugins…" | "Applying plugin changes…") {
                continue;
            }
            match id % 2500 {
                500 => ensure!(
                    text == "Reloaded all plugins.",
                    "reload did not finish: {text}"
                ),
                1000 => ensure!(
                    text == "plugin soak_pyro disabled",
                    "disable failed: {text}"
                ),
                2000 => ensure!(text == "plugin soak_pyro enabled", "enable failed: {text}"),
                _ => anyhow::bail!("unmatched receipt"),
            }
            ensure!(receipts.insert(id), "duplicate completion {id}");
        }
        ensure!(receipts.len() == 18, "missing final receipts: {receipts:?}");
        ensure!(
            root.join("plugins/soak_pyro.py").is_file(),
            "re-enabled plugin missing"
        );
    }
    let logs = fs::read_to_string(root.join("seen"))?;
    let actual: BTreeSet<_> = logs.lines().map(ToOwned::to_owned).collect();
    ensure!(actual.len() == logs.lines().count(), "duplicate delivery");
    ensure!(
        actual == expected,
        "lost, misattributed or disabled callback was dispatched"
    );
    Ok(())
}
