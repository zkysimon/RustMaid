use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{ensure, Context, Result};

pub const COMMIT: &str = "12727dc2ca29df4e5285cf7760dfc30bf6e02c86";
#[derive(Clone, Copy, serde::Serialize)]
pub struct Source {
    pub path: &'static str,
    pub blob: &'static str,
    bytes: usize,
}

pub const DESCRIPTORS: Source = Source {
    path: "tests/compat/legacy_api.py",
    blob: "1a7b771a38b28558ddf5815986e72a9d7938c606",
    bytes: 15755,
};
pub const DECORATORS: Source = Source {
    path: "tests/legacy_plugins/decorator_audit.py",
    blob: "1b262bfef3f70c83bf49ec02ca1578924175b897",
    bytes: 23036,
};
pub const MODIFY_LISTENER: Source = Source {
    path: "pagermaid_compat/modify/listener.py",
    blob: "99c7c963cac73e8f7e6ff074a199b3f94fa61a78",
    bytes: 8108,
};

/// git cat-file --batch can exit successfully for a missing object. Verify the
/// header and exact byte count in addition to the process status.
pub fn read(repo: &Path, source: Source) -> Result<Vec<u8>> {
    let Source {
        path,
        blob,
        bytes: size,
    } = source;
    let mut child = Command::new("git")
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start Git to read a pinned local audit source")?;
    let sent = writeln!(
        child.stdin.take().context("open Git stdin")?,
        "{COMMIT}:{path}"
    );
    let output = child
        .wait_with_output()
        .context("read git cat-file output")?;
    ensure!(
        output.status.success(),
        "git cat-file in {} exited with {}: {}",
        repo.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    sent.context("send pinned object name to git cat-file")?;
    let header = format!("{blob} blob {size}\n");
    let bytes = output.stdout.strip_prefix(header.as_bytes()).and_then(|body| body.strip_suffix(b"\n"))
        .with_context(|| format!("expected pinned audit source {COMMIT}:{path} (blob {blob}) in {}; git returned {:?}",
            repo.display(), String::from_utf8_lossy(output.stdout.split(|b| *b == b'\n').next().unwrap_or_default())))?;
    ensure!(
        bytes.len() == size,
        "truncated audit source from git cat-file"
    );
    Ok(bytes.to_vec())
}
