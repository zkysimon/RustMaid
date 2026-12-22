mod fixtures;
mod memory;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use clap::Parser;
use fixtures::{Batch, Reviewed, Workload};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
};

#[derive(Parser)]
#[command(about = "Benchmark an installed RustMaid offline replay executable")]
struct Args {
    #[arg(long)]
    app: PathBuf,
    #[arg(long)]
    worker: PathBuf,
    /// Directory containing the ping component and manifest that handle ,ping.
    #[arg(long)]
    ping: PathBuf,
    /// Local pinned Pyro ZIP, named as in rust-tests/fixtures/sources.json, in this directory.
    #[arg(long)]
    archives: PathBuf,
    #[arg(long, default_value="20", value_parser=clap::value_parser!(u32).range(1..=500))]
    warmup: u32,
    /// Timed repetitions of each reply-producing command per fresh CLI process.
    #[arg(long, default_value="120",value_parser=clap::value_parser!(u32).range(1..=2000))]
    samples: u32,
    #[arg(long, default_value="3",value_parser=clap::value_parser!(u32).range(1..=10))]
    trials: u32,
    #[arg(long, default_value="180",value_parser=clap::value_parser!(u64).range(1..=600))]
    deadline_seconds: u64,
    /// Description of the tested build, e.g. Cargo profile and compiler version.
    #[arg(long, default_value = "supplied binaries")]
    build_label: String,
    /// Write a new JSON report. Existing reports are preserved.
    #[arg(long)]
    report: PathBuf,
}

type Samples = BTreeMap<String, Vec<u64>>;

fn command(args: &Args, root: &Path, mixed: bool) -> Command {
    let mut cmd = Command::new(&args.app);
    cmd.current_dir(root)
        .arg("--root")
        .arg(root)
        .env_clear()
        .kill_on_drop(true);
    for k in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "WINDIR",
        "ComSpec",
        "SystemDrive",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "LANG",
        "LC_ALL",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(v) = env::var_os(k) {
            cmd.env(k, v);
        }
    }
    for k in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        cmd.env(k, root);
    }
    if mixed {
        cmd.arg("--legacy-host").arg(&args.worker);
        if let Some(v) = env::var_os("PYTHONHOME") {
            cmd.env("PYTHONHOME", v);
        }
        let venv = env::var_os("VIRTUAL_ENV").map(PathBuf::from).or_else(|| {
            let interpreter = PathBuf::from(env::var_os("PYO3_PYTHON")?);
            let v = interpreter.parent()?.parent()?;
            v.join("pyvenv.cfg").is_file().then(|| v.to_owned())
        });
        if let Some(v) = venv {
            cmd.env("VIRTUAL_ENV", v);
        }
        cmd.env("PYTHONNOUSERSITE", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUTF8", "1");
    }
    cmd
}

async fn registrations(args: &Args, root: &Path, mixed: bool, loaded: bool) -> Result<Value> {
    let out = command(args, root, mixed)
        .args(["apt", "status", "--json"])
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        out.status.success(),
        "plugins exited {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let rows = report["registrations"]
        .as_array()
        .context("plugins response has no registry")?;
    let mut unused = BTreeSet::new();
    for r in rows {
        let Some(name) = r["command"]
            .as_str()
            .filter(|s| s.starts_with("bench_unused_"))
        else {
            continue;
        };
        ensure!(r["dialect"] == "pm", "unexpected filler dialect");
        ensure!(
            unused.insert((
                name.to_owned(),
                r["kind"].as_str().context("registration kind")?.to_owned()
            )),
            "duplicate filler registration"
        );
    }
    let mut wanted = BTreeSet::new();
    if loaded {
        for i in 0..250 {
            for kind in ["message", "edited"] {
                wanted.insert((format!("bench_unused_{i:03}"), kind.to_owned()));
            }
        }
    }
    ensure!(unused == wanted, "unrelated registration set differs");
    for (command, dialect, plugin) in [
        ("ping", "pm", "ping"),
        ("get_status", "pyro", "get_status"),
        ("hl", "modify", "hyperlink"),
    ] {
        let count = rows
            .iter()
            .filter(|r| {
                r["command"] == command
                    && r["dialect"] == dialect
                    && r["plugin"] == plugin
                    && r["kind"] == "message"
            })
            .count();
        ensure!(
            count == usize::from(mixed || dialect == "pm"),
            "unexpected registration count {count} for command {command:?} in {plugin} ({dialect})"
        );
    }
    Ok(
        json!({"total":rows.len(),"unrelated":unused.len(),"unrelated_new_message":unused.len()/2,
              "unrelated_edited":unused.len()/2}),
    )
}

struct Stream {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    lines: Vec<String>,
}

impl Stream {
    async fn exchange(&mut self, batch: &Batch) -> Result<u64> {
        for line in &mut self.lines {
            line.clear();
        }
        let start = Instant::now();
        self.input.write_all(&batch.input).await?;
        self.input.flush().await?;
        for line in &mut self.lines[..batch.expected.len()] {
            ensure!(
                self.output.read_line(line).await? != 0,
                "premature stdout EOF during {}",
                batch.name
            );
        }
        let elapsed = start.elapsed().as_nanos() as u64;
        for (raw, expected) in self.lines.iter().zip(&batch.expected) {
            let actual: Value = serde_json::from_str(raw).context("non-JSON replay stdout")?;
            ensure!(
                &actual == expected,
                "{}: expected {}, got {}",
                batch.name,
                expected,
                actual
            );
        }
        Ok(elapsed)
    }
}

fn percentiles(values: &[u64]) -> Value {
    let mut ns = values.to_vec();
    ns.sort_unstable();
    let at = |p: usize| ns[(ns.len() * p).div_ceil(100) - 1] as f64 / 1000.0;
    json!({"n":ns.len(),"p50_us":at(50),"p95_us":at(95),"max_us":at(100)})
}

fn latency(samples: &Samples) -> Value {
    let mut summary: BTreeMap<_, _> = samples
        .iter()
        .map(|(k, v)| (k.as_str(), percentiles(v)))
        .collect();
    let all: Vec<_> = samples.values().flatten().copied().collect();
    summary.insert("all_replied_updates", percentiles(&all));
    json!(summary)
}

async fn trial(args: &Args, root: &Path, mixed: bool, load: &Workload) -> Result<(Samples, Value)> {
    let mut child = command(args, root, mixed)
        .args(["replay", "-", "--responses"])
        .arg(&load.script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pid = child.id().context("missing replay PID")?;
    let mut io = Stream {
        input: child.stdin.take().context("replay stdin")?,
        output: BufReader::new(child.stdout.take().context("replay stdout")?),
        lines: vec![String::new(); 5],
    };
    io.exchange(&load.controls)
        .await
        .context("opening four-event control")?;
    for _ in 0..args.warmup {
        for c in &load.commands {
            io.exchange(c).await.context("warmup")?;
        }
    }
    let warm = memory::snapshot(pid, mixed, &args.worker)?;
    let mut samples = Samples::new();
    for _ in 0..args.samples {
        for c in &load.commands {
            let elapsed = io
                .exchange(c)
                .await
                .with_context(|| format!("timing {}", c.name))?;
            samples.entry(c.name.to_owned()).or_default().push(elapsed);
        }
    }
    io.exchange(&load.controls)
        .await
        .context("closing four-event control")?;
    let end = memory::snapshot(pid, mixed, &args.worker)?;
    ensure!(
        warm["legacy_worker"]["pid"] == end["legacy_worker"]["pid"],
        "worker PID changed during replay"
    );
    drop(io.input);
    let mut extra = String::new();
    io.output.read_to_string(&mut extra).await?;
    ensure!(extra.is_empty(), "additional replay stdout: {extra}");
    let status = child.wait().await?;
    ensure!(status.success(), "replay exited {status}");
    let responses = load
        .commands
        .iter()
        .map(|c| c.expected.len())
        .sum::<usize>()
        * (args.samples + args.warmup) as usize
        + 2 * load.controls.expected.len();
    Ok((
        samples,
        json!({"warm":warm,"end":end,"validated_frames":responses,"exit":status.code()}),
    ))
}

async fn run(args: &Args, report: &mut Value) -> Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix("pagermaid-replay-bench-")
        .tempdir()?;
    for (k, bin) in [("app_version", &args.app), ("worker_version", &args.worker)] {
        let version = Command::new(bin)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            version.status.success(),
            "could not read version of {}",
            bin.display()
        );
        report[k] = String::from_utf8(version.stdout)?.trim().into();
    }
    let input = Reviewed::load(&args.archives).await?;
    for loaded in [false, true] {
        let mut cases = Vec::new();
        for mixed in [false, true] {
            let root = tmp.path().join(format!("loaded-{loaded}-mixed-{mixed}"));
            fixtures::setup(&root, &args.ping, mixed.then_some(&input), loaded)?;
            let registry = registrations(args, &root, mixed, loaded).await?;
            let work = Workload::create(&root, mixed, (args.warmup + args.samples) as usize)?;
            let script_bytes = fs::metadata(&work.script)?.len();
            let key = format!(
                "{}_{}",
                if mixed { "mixed" } else { "native" },
                if loaded { 500 } else { 0 }
            );
            report["scenarios"][&key] = json!({"registrations":registry,"preloaded_response_script_bytes":script_bytes,"trials":[]});
            cases.push((key, root, work, Samples::new()));
        }
        for round in 0..args.trials {
            // Alternate order across fresh process pairs.
            for index in [round as usize % 2, 1 - round as usize % 2] {
                let (key, root, load, pooled) = &mut cases[index];
                report["active"] = json!({"scenario":key.as_str(),"trial":round+1});
                let (observed, mut row) = trial(args, root, index == 1, load)
                    .await
                    .with_context(|| format!("{key} trial {}", round + 1))?;
                row["latency"] = latency(&observed);
                row["samples_ns"] = json!(&observed);
                row["trial"] = (round + 1).into();
                for (name, ns) in observed {
                    pooled.entry(name).or_default().extend(ns);
                }
                let case = &mut report["scenarios"][key.as_str()];
                case["trials"].as_array_mut().unwrap().push(row);
                case["latency"] = latency(pooled);
                eprintln!("{key} trial {} passed", round + 1);
            }
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = Args::parse();
    args.app = args.app.canonicalize()?;
    args.worker = args.worker.canonicalize()?;
    args.ping = args.ping.canonicalize()?;
    let mut dest = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&args.report)
        .context("create new report")?;
    let mut report = json!({
        "offline":true,"build_label":args.build_label,"hardware":memory::hardware(),
        "app_sha256":fixtures::file_hash(&args.app)?,"worker_sha256":fixtures::file_hash(&args.worker)?,
        "ping_sha256":fixtures::file_hash(&args.ping.join("plugin.wasm"))?,
        "warmup_cycles":args.warmup,"timed_cycles_per_trial":args.samples,"trials_per_scenario":args.trials,
        "deadline_seconds":args.deadline_seconds,"scenarios":{},
        "latency":"Monotonic wall time immediately before writing one update through reading its final action line; full JSON validation follows. Nearest-rank pooled percentiles in microseconds.",
        "memory":"Current resident bytes (Windows working set) after warmup and after the closing control, with stdin still open. OS lifetime peak at each checkpoint is Linux VmHWM or Windows PeakWorkingSetSize.",
    });
    let start = Instant::now();
    let limit = Duration::from_secs(args.deadline_seconds);
    let result = match tokio::time::timeout(limit, run(&args, &mut report)).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "benchmark exceeded {}s",
            args.deadline_seconds
        )),
    };
    report["wall_seconds"] = start.elapsed().as_secs_f64().into();
    if let Err(error) = &result {
        report["error"] = format!("{error:#}").into();
    }
    if result.is_ok() {
        report.as_object_mut().unwrap().remove("active");
    }
    report["passed"] = result.is_ok().into();
    serde_json::to_writer_pretty(&mut dest, &report)?;
    use std::io::Write;
    writeln!(dest)?;
    result
}
