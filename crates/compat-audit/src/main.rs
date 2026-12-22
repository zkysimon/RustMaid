mod baseline;
mod declarations;
mod oracle;
mod report;
mod worker;

use std::{
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};

#[derive(Parser)]
#[command(
    version,
    about = "Measure v1.5.14 API shapes or archived listener declarations in the real legacy worker"
)]
struct Args {
    /// Worker executable. Defaults to pagermaid-legacy-host beside this binary.
    #[arg(long, env = "PAGERMAID_LEGACY_HOST")]
    legacy_host: Option<PathBuf>,
    /// Select the separate declaration audit using the four pinned local catalog ZIPs.
    #[arg(long, value_name = "PATH")]
    archives: Option<PathBuf>,
    /// Local Git checkout containing the pinned 12727dc2ca29 measurement sources.
    #[arg(long, default_value = ".")]
    reference_repo: PathBuf,
    /// Write the JSON report here. Defaults to stdout. Summaries go to stderr.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Maximum time for discovery, both probes and clean worker shutdown.
    #[arg(long, default_value = "120", value_parser = clap::value_parser!(u64).range(1..))]
    timeout_seconds: u64,
}

fn audit(args: &Args) -> Result<(Value, bool)> {
    let executable = match &args.legacy_host {
        Some(path) => path.clone(),
        None => std::env::current_exe()?.with_file_name(format!(
            "pagermaid-legacy-host{}",
            std::env::consts::EXE_SUFFIX
        )),
    };
    let executable = executable
        .canonicalize()
        .with_context(|| format!("locate legacy worker {}", executable.display()))?;
    let timeout = Duration::from_secs(args.timeout_seconds);
    if let Some(archives) = &args.archives {
        return declarations::audit(&executable, &args.reference_repo, archives, timeout);
    }
    let references = baseline::load()?;
    let run = worker::measure(&executable, &references, &args.reference_repo, timeout)?;
    report::compare(&references, run)
}

fn write_report(path: Option<&Path>, value: &Value) -> Result<()> {
    fn write(output: impl Write, value: &Value) -> Result<()> {
        let mut writer = BufWriter::new(output);
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }
    if let Some(path) = path {
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        write(file.as_file_mut(), value)?;
        file.persist(path)?;
        eprintln!("Report written to {}", path.display());
    } else {
        write(&mut io::stdout().lock(), value)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    let (mut document, exit_code) = match audit(&args) {
        Ok((report, matched)) => (report, u8::from(!matched)),
        Err(error) => {
            eprintln!("Compatibility audit failed: {error:#}");
            (
                json!({"status":"tool_error", "error":format!("{error:#}")}),
                2,
            )
        }
    };
    document["schema_version"] = json!(1);
    document["exit_code"] = json!(exit_code);
    document["measurement_complete"] = json!(exit_code != 2);
    if let Some(archives) = &args.archives {
        document["audit"] = json!("archived_declaration_bindings");
        document["fixture"] = json!({
            "purpose":"Developer acceptance only", "product_glue":false,
            "entry":"pagermaid-legacy-host --root <private scratch instance>",
            "plugins":["compat_probe_modify.py","compat_probe_pyro.py"],
            "python_sources":["crates/compat-audit/fixtures/declaration_plugin.py",
                "crates/compat-audit/fixtures/declarations.py","crates/compat-audit/fixtures/sitecustomize.py"],
            "reference_repo":args.reference_repo, "reference_commit":oracle::COMMIT,
            "static_inventory_oracle":oracle::DECORATORS, "modify_forwarding_reference_as_data":oracle::MODIFY_LISTENER,
            "archives_directory":archives, "expected_declarations":{"pyro":186,"modify":335}
        });
        document["not_checked"] = json!([
            "Published argument values, plugin bodies, callback execution and event dispatch",
            "Runtime option handling and routing semantics",
            "The separate raw import and callable surface audit"
        ]);
    } else {
        document["fixture"] = json!({
            "purpose": "Developer acceptance only",
            "product_glue": false,
            "plugins": ["compat_probe_modify.py", "compat_probe_pyro.py"],
            "python_sources": [
                "crates/compat-audit/fixtures/plugin.py",
                "crates/compat-audit/fixtures/measure.py",
                "crates/compat-audit/fixtures/sitecustomize.py",
                format!("git:{}:{}", oracle::COMMIT, oracle::DESCRIPTORS.path)
            ],
            "descriptor_oracle": {"git_commit":oracle::COMMIT, "path":oracle::DESCRIPTORS.path, "git_blob":oracle::DESCRIPTORS.blob,
                "reference_repo":args.reference_repo},
            "inputs": ["tests/unified/catalog/{pyro,modify}-v1.5.14.json", "tests/unified/surface_v1514.json.gz"],
            "entry": "pagermaid-legacy-host --root <private scratch instance>",
            "mode": "Production plugins/ discovery with data/plugin_dialects.json, then inspection on the worker event loop"
        });
        document["not_checked"] = json!([
            "Execution of published plugin bodies or callbacks, including the separate mixed-plugin replay",
            "The 521 archived decorator declarations, call binding across changed signatures, and arbitrary invocation behavior",
            "Account login, transport, remote services, authentication, event routing and app-level CLI behavior",
            "Third-party plugin dependencies and APIs outside the frozen target sets"
        ]);
    }
    if let Err(error) = write_report(args.report.as_deref(), &document) {
        eprintln!("Could not write audit report: {error:#}");
        return ExitCode::from(2);
    }
    ExitCode::from(exit_code)
}
