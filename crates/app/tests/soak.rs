//! cargo test -p rustmaid --test soak -- --ignored --nocapture
//! Uses the checked-in ping component and example manifest. Override PAGERMAID_TEST_PING
//! with a package directory or component file. Both replays use local, ordered RPC scripts.
//! For an OS-enforced offline run on Linux x86_64, set
//! CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="unshare --user --map-root-user --net".
//!
//! Set PAGERMAID_SOAK_SECONDS=300 to spread the same traffic and plugin changes
//! across five minutes in two continuously running application processes.

use std::{
    collections::HashSet,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{timeout, timeout_at, Instant},
};

const CYCLES: usize = 12;
const PROBE_INTERVAL: usize = 25;
const DISABLED_REPLY: &str = "plugin ping disabled";
const ENABLED_REPLY: &str = "plugin ping enabled";
const LIMIT: Duration = Duration::from_secs(300);
fn prefix_reply(hint: &str) -> String {
    let catalog: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../../languages/built-in/en.yml")).unwrap();
    let title = catalog["prefix_active"].as_str().unwrap();
    let usage = catalog[hint]
        .as_str()
        .unwrap()
        .replace("{command}", "!!prefix");
    format!("{title}\n!!\n{usage}")
}

fn app(root: &Path) -> Command {
    let executable =
        env::var_os("PAGERMAID_TEST_APP").unwrap_or_else(|| env!("CARGO_BIN_EXE_rustmaid").into());
    let mut command = Command::new(executable);
    command
        .arg("--root")
        .arg(root)
        .env("PGM_LANGUAGE", "en")
        .env("PAGERMAID_LEGACY_HOST", root.join("absent-worker"))
        .kill_on_drop(true);
    command
}

async fn output(command: &mut Command, deadline: Instant) -> Result<Vec<u8>> {
    let output = timeout_at(deadline, command.output())
        .await
        .context("CLI deadline elapsed")??;
    ensure!(
        output.status.success(),
        "CLI {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

#[derive(Default)]
struct Batch {
    input: Vec<u8>,
    count: usize,
    expected: Vec<Value>,
    /// Change the installed subscription after the previous batch's last reply.
    watch_edits: Option<bool>,
    check_enabled: Option<bool>,
}

impl Batch {
    fn event(
        &mut self,
        last: &mut i64,
        text: &str,
        outgoing: bool,
        edited: bool,
        reply: Option<(&str, &str)>,
    ) {
        *last += 1;
        let id = *last;
        let chat = -1_000_000_000_100i64 - id % 3;
        let topic = if id % 2 == 0 { 17 } else { 29 };
        writeln!(
            self.input,
            "{}",
            json!({
                "id":id, "chat_id":chat, "sender_id":if outgoing { 101 } else { 202 },
                "outgoing":outgoing, "kind":if edited { "edited" } else { "message" },
                "text":text, "topic_id":topic
            })
        )
        .unwrap();
        self.count += 1;
        if let Some((op, text)) = reply {
            self.expected
                .push(json!({"op":op,"chat_id":chat,"message_id":id,
                "text":text,"extra":{"topic_id":topic}}));
        }
    }

    fn ping(&mut self, last: &mut i64, label: &str, enabled: bool, edited: bool) {
        let text = format!("!!ping {label}-{}", *last + 1);
        let reply = if enabled {
            ("reply", "pong")
        } else {
            ("edit", "Pong!")
        };
        self.event(last, &text, true, edited, Some(reply));
        if !enabled {
            // The native plugin is disabled; the application ping now performs
            // one real RPC and two edits (progress and a nonconstant measurement).
            let mut final_edit = self.expected.last().unwrap().clone();
            final_edit.as_object_mut().unwrap().remove("text");
            let raw = json!({"op":"raw","chat_id":final_edit["chat_id"],"text":"",
                "extra":{"tl":"7He+egAAAAAAAAAA"}});
            self.expected.insert(self.expected.len() - 1, raw);
            self.expected.push(final_edit);
        }
    }

    fn traffic(&mut self, last: &mut i64, count: usize, enabled: bool) {
        for i in 1..=count {
            let edited = i % 2 == 0;
            if i % PROBE_INTERVAL == 0 {
                self.ping(last, "probe", enabled, enabled && edited);
            } else {
                let (text, owner) = match i % 5 {
                    0 => ("ordinary message", false),
                    1 => ("!!ping incoming owner prefix", false),
                    2 => (",ping removed prefix", true),
                    3 => ("/ping unlisted sender", false),
                    _ => ("!!unregistered", true),
                };
                self.event(last, text, owner, edited, None);
            }
        }
    }
}

fn first_boot(last: &mut i64, original_handlers: usize) -> Vec<Batch> {
    let mut startup = Batch::default();
    startup.event(last, ",ping", true, false, Some(("reply", "pong")));
    startup.event(
        last,
        ",prefix set !!",
        true,
        false,
        Some(("edit", &prefix_reply("prefix_next"))),
    );
    let mut batches = vec![startup];
    for cycle in 0..CYCLES {
        let mut active = Batch::default();
        active.traffic(last, 1_000, true);
        let watch = cycle % 2 == 0;
        let mut reload = Batch {
            watch_edits: Some(watch),
            check_enabled: Some(false),
            ..Batch::default()
        };
        let ack = format!(
            "Reloaded {} handlers.",
            original_handlers + usize::from(watch)
        );
        reload.event(last, "!!reload", true, false, Some(("edit", &ack)));
        reload.ping(last, "after-reload", true, true);
        reload.event(
            last,
            "!!apt disable ping",
            true,
            false,
            Some(("edit", DISABLED_REPLY)),
        );

        let mut disabled = Batch {
            check_enabled: Some(true),
            ..Batch::default()
        };
        disabled.traffic(last, 500, false);
        disabled.event(
            last,
            "!!apt enable ping",
            true,
            false,
            Some(("edit", ENABLED_REPLY)),
        );
        let mut restored = Batch::default();
        restored.ping(last, "after-enable", true, false);
        restored.traffic(last, 1_000, true);
        batches.extend([active, reload, disabled, restored]);
    }
    batches
}

#[derive(Default)]
struct Counts {
    updates: usize,
    ids: HashSet<i64>,
    native: usize,
    builtin: usize,
    reloads: usize,
    disables: usize,
    enables: usize,
}

/// Only a matching, single progress edit on the same command, chat and topic
/// may precede its mandatory final receipt when a real reload takes over 1 s.
/// It is not counted as a second delivery or an acknowledged change of state.
fn optional_progress(expected: &Value) -> Option<Value> {
    if expected["op"] != "edit" {
        return None;
    }
    let text = match expected["text"].as_str()? {
        DISABLED_REPLY | ENABLED_REPLY => "Applying plugin changes…",
        value if value.starts_with("Reloaded ") => "Reloading plugins…",
        _ => return None,
    };
    let mut action = expected.clone();
    action["text"] = json!(text);
    Some(action)
}

async fn replay(
    root: &Path,
    batches: &[Batch],
    manifest: (&str, &str),
    counts: &mut Counts,
    deadline: Instant,
    pace: Option<(Instant, Duration)>,
) -> Result<()> {
    let responses = root.join("expected.ndjson");
    let mut script = fs::File::create(&responses)?;
    for action in batches.iter().flat_map(|b| &b.expected) {
        if let Some(progress) = optional_progress(action) {
            writeln!(script, "{}", json!({"optional":true, "expect":progress}))?;
        }
        let mut step = json!({"expect":action});
        if action["op"] == "raw" {
            step["value"] = json!({"tl":"xXN3NBAAAAAAAAAAAAAAAAAAAAA="});
        }
        writeln!(script, "{step}")?;
    }
    drop(script);

    let log = root.join("replay.stderr");
    let mut child = app(root)
        .args(["replay", "-", "--responses"])
        .arg(&responses)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(&log)?)
        .spawn()?;
    let mut input = child.stdin.take().context("missing replay stdin")?;
    let mut lines = BufReader::new(child.stdout.take().context("missing replay stdout")?).lines();
    let work = async {
        for batch in batches {
            if let Some(watch) = batch.watch_edits {
                fs::write(
                    root.join("plugins/ping/plugin.toml"),
                    if watch { manifest.1 } else { manifest.0 },
                )?;
            }
            // Drain stdout while feeding stdin so even small OS pipe buffers cannot deadlock.
            let send = async {
                input.write_all(&batch.input).await?;
                input.flush().await?;
                Ok::<_, anyhow::Error>(())
            };
            let verify = async {
                for expected in &batch.expected {
                    let line = lines
                        .next_line()
                        .await?
                        .with_context(|| format!("EOF before {expected}"))?;
                    let mut frame: Value = serde_json::from_str(&line)?;
                    if optional_progress(expected)
                        .is_some_and(|progress| frame == json!({"type":"action", "action":progress}))
                    {
                        let receipt = lines
                            .next_line()
                            .await?
                            .with_context(|| format!("EOF after progress, before {expected}"))?;
                        frame = serde_json::from_str(&receipt)?;
                    }
                    if expected.get("text").is_none() {
                        let value = frame["action"]
                            .as_object_mut()
                            .and_then(|r| r.remove("text"))
                            .context("missing ping measurement")?;
                        let value = value.as_str().unwrap_or("");
                        ensure!(
                            value.starts_with("Pong! | PING: ")
                                && value.contains(" ms | MSG: ")
                                && value.ends_with(" ms"),
                            "missing two measured durations: {value}"
                        );
                    }
                    ensure!(
                        frame == json!({"type":"action","action":expected}),
                        "expected {expected}, got {frame}"
                    );
                    let actual = &frame["action"];
                    if actual["op"] == "raw" || actual["text"] == "Pong!" {
                        continue;
                    }
                    let id = actual["message_id"]
                        .as_i64()
                        .context("missing action message ID")?;
                    ensure!(counts.ids.insert(id), "duplicate delivery for message {id}");
                    match actual["text"].as_str() {
                        Some("pong") => counts.native += 1,
                        None => counts.builtin += 1,
                        Some(DISABLED_REPLY) => counts.disables += 1,
                        Some(ENABLED_REPLY) => counts.enables += 1,
                        Some(text) if text.starts_with("Reloaded ") => counts.reloads += 1,
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(send, verify)?;
            counts.updates += batch.count;
            if let Some((started, duration)) = pace {
                let at = started + duration.mul_f64(counts.updates as f64 / 30_066.0);
                tokio::time::sleep_until(at).await;
            }
            if let Some(enabled) = batch.check_enabled {
                ensure!(
                    root.join("plugins/ping/plugin.wasm").is_file() == enabled
                        && root.join("plugins/ping.disabled/plugin.wasm").is_file() != enabled,
                    "plugin state on disk disagrees with management reply: enabled={enabled}"
                );
            }
        }
        drop(input);
        let extra = lines.next_line().await?;
        ensure!(
            extra.is_none(),
            "unexpected action after final probe: {extra:?}"
        );
        let status = child.wait().await?;
        ensure!(status.success(), "replay exited {status}");
        Ok::<_, anyhow::Error>(())
    };
    let result = timeout_at(deadline, work)
        .await
        .context("replay wall-clock deadline elapsed")
        .and_then(|r| r);
    if let Err(error) = result {
        let _ = child.start_kill();
        let _ = timeout(Duration::from_secs(2), child.wait()).await;
        let stderr = fs::read_to_string(log).unwrap_or_default();
        return Err(error.context(format!(
            "replay stopped after {} checked actions; stderr: {stderr}",
            counts.ids.len()
        )));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "extended offline replay against the packaged Rust ping component"]
async fn thirty_thousand_updates_across_native_plugin_generations() -> Result<()> {
    let started = Instant::now();
    let seconds = env::var("PAGERMAID_SOAK_SECONDS")
        .unwrap_or_else(|_| "0".to_string())
        .parse::<u32>()
        .context("PAGERMAID_SOAK_SECONDS must be an unsigned number of seconds")?;
    let duration = Duration::from_secs(seconds.into());
    let pace = (seconds != 0).then_some((started, duration));
    let deadline = started
        .checked_add(LIMIT + duration)
        .context("soak deadline overflow")?;
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("instance");
    let package = env::var_os("PAGERMAID_TEST_PING")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../wasm/tests/fixtures/ping.wasm")
        });
    let package = if package.is_file() {
        let source = scratch.path().join("source");
        fs::create_dir(&source)?;
        let adjacent = package.with_file_name("plugin.toml");
        let manifest = if adjacent.is_file() {
            adjacent
        } else {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/ping/plugin.toml")
        };
        fs::copy(manifest, source.join("plugin.toml"))?;
        fs::copy(package, source.join("plugin.wasm"))?;
        source
    } else {
        package
    };
    ensure!(
        package.join("plugin.wasm").is_file(),
        "build or select the prebuilt ping package: {}",
        package.display()
    );
    output(app(&root).args(["apt", "install"]).arg(package), deadline).await?;
    let catalog: Value = serde_json::from_slice(
        &output(app(&root).args(["apt", "status", "--json"]), deadline).await?,
    )?;
    let rows = catalog["registrations"]
        .as_array()
        .context("missing registration list")?;
    ensure!(
        rows.iter()
            .filter(|r| r["plugin"] == "ping" && r["command"] == "ping")
            .count()
            == 2,
        "expected new-message and edit registrations for the real component"
    );
    let original = fs::read_to_string(root.join("plugins/ping/plugin.toml"))?;
    // Only the test instance's copy changes. The Rust component stays byte-for-byte intact.
    let mut watched = String::new();
    let mut found = false;
    for line in original.lines() {
        if line
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == "events")
        {
            watched.push_str("events = [\"edited\"]\n");
            found = true;
        } else {
            watched.push_str(line);
            watched.push('\n');
        }
    }
    if !found {
        watched.push_str("events = [\"edited\"]\n");
    }

    let mut last = 0;
    let mut counts = Counts::default();
    let first = first_boot(&mut last, rows.len());
    replay(
        &root,
        &first,
        (&original, &watched),
        &mut counts,
        deadline,
        pace,
    )
    .await?;
    let mut reopened = Batch::default();
    reopened.event(&mut last, ",ping stale after restart", true, false, None);
    reopened.event(&mut last, "-ping stale after restart", true, false, None);
    reopened.event(
        &mut last,
        "!!prefix",
        true,
        false,
        Some(("edit", &prefix_reply("prefix_usage"))),
    );
    reopened.ping(&mut last, "reopened", true, true);
    replay(
        &root,
        &[reopened],
        (&original, &watched),
        &mut counts,
        deadline,
        pace,
    )
    .await?;
    ensure!(
        counts.updates == 30_066 && counts.ids.len() == 1_264,
        "unexpected replay totals"
    );
    ensure!(
        counts.native == 986 && counts.builtin == 240,
        "unexpected component/builtin probe totals"
    );
    ensure!(
        [counts.reloads, counts.disables, counts.enables] == [CYCLES; 3],
        "incomplete lifecycle cycles"
    );
    println!("{} updates, {} verified actions, {} native replies, {} disabled-component builtin replies, \
        {} reloads, {} disables, {} enables, two replay processes, {:.3}s elapsed",
        counts.updates, counts.ids.len(), counts.native, counts.builtin, counts.reloads,
        counts.disables, counts.enables, started.elapsed().as_secs_f64());
    Ok(())
}
