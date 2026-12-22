//! The test executable also acts as a legacy worker whose event loop is paused.
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--root")) {
        return worker(Path::new(&args.next().context("missing worker root")?));
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join("plugins"))?;
    fs::write(
        root.join("plugins/observer.py"),
        b"# served by test worker\n",
    )?;
    let event = json!({"id":77,"chat_id":101,"sender_id":101,"outgoing":true,"text":",pm:prefix"});
    let input = root.join("events.ndjson");
    fs::write(&input, event.to_string())?;
    let mut app = Command::new(env!("CARGO_BIN_EXE_rustmaid"))
        .arg("--root")
        .arg(root)
        .arg("--legacy-host")
        .arg(env::current_exe()?)
        .arg("replay")
        .arg(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let (tx, rx) = mpsc::channel();
    let pipe = app.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    // The only thread in the worker that can send a result remains blocked
    // until after the parent's native response has been observed.
    let first = rx.recv_timeout(Duration::from_secs(10));
    fs::write(root.join("release-worker"), b"resume")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = app.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            app.kill()?;
            app.wait()?;
            bail!("application did not exit after the worker resumed");
        }
        thread::sleep(Duration::from_millis(10));
    };
    reader.join().unwrap();
    ensure!(status.success(), "replay failed: {status}");
    let line = first.context("native command waited for the frozen interpreter")??;
    let output: Value = serde_json::from_str(&line)?;
    ensure!(
        output["action"]["op"] == "edit" && output["action"]["message_id"] == 77,
        "unexpected native response: {output}"
    );
    ensure!(
        rx.try_recv().is_err(),
        "the replay emitted a duplicate response"
    );
    println!("qualified native command replied while the legacy event loop was paused");
    Ok(())
}

fn worker(root: &Path) -> Result<()> {
    let mut writer = io::stdout().lock();
    let registration = json!({"plugin":"observer","handler":"all","dialect":"pyro","command":null,"kind":"raw","sudo":false,"priority":-100});
    writeln!(
        writer,
        "{}",
        json!({"type":"ready","registrations":[registration]})
    )?;
    writer.flush()?;
    for line in io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line?)?;
        if req["type"] == "observe" || req["type"] == "dispatch" {
            while !root.join("release-worker").is_file() {
                thread::sleep(Duration::from_millis(10));
            }
            writeln!(
                writer,
                "{}",
                json!({"type":"result","id":req["id"],"actions":[],"stop":false})
            )?;
            writer.flush()?;
        }
    }
    Ok(())
}
