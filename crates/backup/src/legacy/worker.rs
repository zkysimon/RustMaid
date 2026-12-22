//! One local request per process. File contents, configuration and session
//! values never cross this pipe. The child has no SDK or account connections.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

const MAX_REQUEST: usize = 8 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Create {
        output: PathBuf,
        sources: Vec<PathBuf>,
    },
    Extract {
        archive: PathBuf,
        directory: PathBuf,
    },
    Rename {
        old: PathBuf,
        need_backup: bool,
        stamp: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    message: String,
    os_error: Option<i32>,
    missing: bool,
}

impl Operation {
    fn apply(self, root: &Path) -> Result<()> {
        match self {
            Self::Create { output, sources } => super::make_tar_gz(root, &output, &sources),
            Self::Extract { archive, directory } => super::un_tar_gz(root, &archive, &directory),
            Self::Rename {
                old,
                need_backup,
                stamp,
            } => super::rename(root, &old, need_backup, &stamp),
        }
    }

    pub fn run(&self, host: &Path, root: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() <= MAX_REQUEST,
            "too many local archive arguments"
        );
        let mut child = Command::new(host)
            .arg("--root")
            .arg(root)
            .arg("--local-files")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start the local file worker")?;
        let sent = child
            .stdin
            .take()
            .context("missing file worker input")?
            .write_all(&bytes);
        let output = child.wait_with_output()?;
        sent?;
        ensure!(
            output.status.success(),
            "local file worker exited without a receipt"
        );
        let failure: Option<Failure> =
            serde_json::from_slice(&output.stdout).context("invalid file worker receipt")?;
        if let Some(failure) = failure {
            if let Some(code) = failure.os_error {
                return Err(io::Error::from_raw_os_error(code)).context(failure.message);
            }
            if failure.missing {
                return Err(io::Error::new(io::ErrorKind::NotFound, failure.message).into());
            }
            bail!(failure.message);
        }
        Ok(())
    }
}

pub fn serve(root: &Path) -> Result<()> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_REQUEST as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_REQUEST, "oversized file worker request");
    let operation: Operation = serde_json::from_slice(&bytes)?;
    let failure = operation.apply(root).err().map(|err| {
        let io = err.downcast_ref::<io::Error>();
        Failure {
            message: format!("{err:#}"),
            os_error: io.and_then(io::Error::raw_os_error),
            missing: io.is_some_and(|e| e.kind() == io::ErrorKind::NotFound),
        }
    });
    serde_json::to_writer(io::stdout().lock(), &failure)?;
    Ok(())
}
