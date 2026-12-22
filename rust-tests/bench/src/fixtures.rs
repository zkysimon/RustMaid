use std::{
    fs,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;

const EVENTS: &str = include_str!("../../fixtures/events.ndjson");
const RESPONSES: &str = include_str!("../../fixtures/responses.ndjson");
const EXPECTED: &str = include_str!("../../fixtures/expected.ndjson");
const PINS: &str = include_str!("../../fixtures/sources.json");
const LINK: &[u8] = include_bytes!("../../fixtures/hyperlink.py");
const NOTICE: &[u8] = include_bytes!("../../fixtures/LICENSE-hyperlink.txt");
const IDLE_COMPONENT: &[u8] =
    include_bytes!("../../../crates/wasm/tests/fixtures/services/plugin.wasm");
const IDLE_MANIFEST: &str =
    include_str!("../../../crates/wasm/tests/fixtures/services/plugin.toml");

pub fn file_hash(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    let mut reader =
        BufReader::new(fs::File::open(path).with_context(|| format!("open {}", path.display()))?);
    io::copy(&mut reader, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub struct Reviewed {
    status: Vec<u8>,
}

impl Reviewed {
    pub async fn load(archives: &Path) -> Result<Self> {
        let pins: Value = serde_json::from_str(PINS)?;
        let pyro = &pins["get_status.py"];
        let zip = archives
            .join(pyro["archive"].as_str().context("archive filename")?)
            .canonicalize()?;
        let member = pyro["entry"].as_str().context("archive member")?;
        // Read one member, bound its size, then compare the reviewed source digest.
        // bsdtar ships with Windows. The Linux replay fixture also uses unzip.
        let mut cmd = if cfg!(windows) {
            let mut cmd = Command::new("tar.exe");
            cmd.arg("-xOf").arg(&zip).arg(member);
            cmd
        } else {
            let mut cmd = Command::new("unzip");
            cmd.arg("-p").arg(&zip).arg(member);
            cmd
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let size = pyro["source_bytes"]
            .as_u64()
            .context("reviewed source size")?;
        let mut status = Vec::new();
        use tokio::io::AsyncReadExt;
        child
            .stdout
            .take()
            .context("ZIP stdout")?
            .take(size + 1)
            .read_to_end(&mut status)
            .await?;
        ensure!(
            status.len() as u64 == size && child.wait().await?.success(),
            "could not extract reviewed get_status.py"
        );
        for (name, bytes, expected) in [
            ("get_status.py", &status[..], &pyro["source_sha256"]),
            ("hyperlink.py", LINK, &pins["hyperlink.py"]["source_sha256"]),
            (
                "LICENSE-hyperlink.txt",
                NOTICE,
                &pins["hyperlink.py"]["license_sha256"],
            ),
        ] {
            let actual = format!("{:x}", Sha256::digest(bytes));
            ensure!(
                expected.as_str() == Some(actual.as_str()),
                "fixture digest mismatch: {name}"
            );
        }
        Ok(Self { status })
    }
}

pub fn setup(root: &Path, ping: &Path, reviewed: Option<&Reviewed>, loaded: bool) -> Result<()> {
    let plugins = root.join("plugins");
    let package = plugins.join("ping");
    fs::create_dir_all(&package)?;
    fs::copy(ping.join("plugin.wasm"), package.join("plugin.wasm"))?;
    if loaded {
        // Every manifest command produces independent new-message and edited-message rows.
        // 125 unused spellings in each component = 500 extra rows; the ping guest is unchanged.
        let mut ping_manifest: toml::Table =
            toml::from_str(&fs::read_to_string(ping.join("plugin.toml"))?)?;
        let commands = ping_manifest
            .get_mut("commands")
            .and_then(toml::Value::as_array_mut)
            .context("ping commands")?;
        commands.extend(idle_commands(0..125));
        fs::write(
            package.join("plugin.toml"),
            toml::to_string(&ping_manifest)?,
        )?;
        let idle = plugins.join("services-test");
        fs::create_dir(&idle)?;
        let mut metadata: toml::Table = toml::from_str(IDLE_MANIFEST)?;
        metadata.insert(
            "commands".into(),
            toml::Value::Array(idle_commands(125..250).collect()),
        );
        metadata.insert("events".into(), toml::Value::Array(vec![]));
        metadata.insert("capabilities".into(), toml::Value::Array(vec![]));
        fs::write(idle.join("plugin.toml"), toml::to_string(&metadata)?)?;
        fs::write(idle.join("plugin.wasm"), IDLE_COMPONENT)?;
    } else {
        fs::copy(ping.join("plugin.toml"), package.join("plugin.toml"))?;
    }
    if let Some(files) = reviewed {
        fs::write(plugins.join("get_status.py"), &files.status)?;
        fs::write(plugins.join("hyperlink.py"), LINK)?;
        fs::write(plugins.join("LICENSE-hyperlink.txt"), NOTICE)?;
    }
    Ok(())
}

fn idle_commands(range: std::ops::Range<usize>) -> impl Iterator<Item = toml::Value> {
    range.map(|i| toml::Value::String(format!("bench_unused_{i:03}")))
}

pub struct Batch {
    pub name: &'static str,
    pub input: Vec<u8>,
    pub expected: Vec<Value>,
    responses: Vec<String>,
}

pub struct Workload {
    pub controls: Batch,
    pub commands: Vec<Batch>,
    pub script: PathBuf,
}

impl Workload {
    pub fn create(root: &Path, mixed: bool, cycles: usize) -> Result<Self> {
        let events: Vec<_> = EVENTS.lines().collect();
        let rpc: Vec<_> = RESPONSES.lines().map(str::to_owned).collect();
        let expected: Vec<Value> = EXPECTED
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        ensure!(
            (events.len(), rpc.len(), expected.len()) == (4, 5, 5),
            "fixture dimensions changed"
        );
        let make = |name, event: usize, span: std::ops::Range<usize>| Batch {
            name,
            input: format!("{}\n", events[event]).into_bytes(),
            expected: expected[span.clone()].to_vec(),
            responses: rpc[span].to_vec(),
        };
        let mut commands = Vec::new();
        if mixed {
            commands.push(make("get_status", 0, 0..2));
            commands.push(make("hyperlink", 1, 2..4));
        }
        commands.push(make("ping", 3, 4..5));
        let start = if mixed { 0 } else { 4 };
        let controls = Batch {
            name: "four-event control",
            input: EVENTS.as_bytes().to_vec(),
            expected: expected[start..].to_vec(),
            responses: rpc[start..].to_vec(),
        };
        let script = root.join("responses.ndjson");
        let mut file = io::BufWriter::new(fs::File::create(&script)?);
        let mut write_batch = |batch: &Batch| -> Result<()> {
            for row in &batch.responses {
                writeln!(file, "{row}")?;
            }
            Ok(())
        };
        write_batch(&controls)?;
        for _ in 0..cycles {
            for command in &commands {
                write_batch(command)?;
            }
        }
        write_batch(&controls)?;
        file.flush()?;
        Ok(Self {
            controls,
            commands,
            script,
        })
    }
}
