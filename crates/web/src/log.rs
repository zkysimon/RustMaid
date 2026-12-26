use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_LINES: usize = 1_000;

/// Read data/pagermaid.log.txt beneath the selected instance. A missing log is empty.
/// Positive counts select the last lines, zero selects the bounded tail, and negative
/// counts skip lines from the start. Each read is limited to 256 KiB and 1,000 lines.
pub async fn instance_log_tail(root: &Path, count: i64) -> io::Result<String> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || read(&root, Some(count))).await?
}

/// Owner exports use the document limit instead of the Web page size.
pub async fn instance_log_export(root: &Path) -> io::Result<String> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || read(&root, None)).await?
}

fn read(root: &Path, count: Option<i64>) -> io::Result<String> {
    let root = Dir::open_ambient_dir(root, ambient_authority())?;
    let data = root.open_dir_nofollow("data")?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // Opening a FIFO must not block before the regular-file check.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = match data.open_with("pagermaid.log.txt", &options) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular log file",
        ));
    }

    let size = metadata.len().min(if count.is_some() {
        MAX_BYTES
    } else {
        16 * 1024 * 1024
    });
    if count.unwrap_or_default() >= 0 {
        file.seek(SeekFrom::Start(metadata.len() - size))?;
    }
    // Pin the length even if the writer continues appending during this read.
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let Some(count) = count else { return Ok(text) };
    let lines = text.split_inclusive('\n');
    if count < 0 {
        let skip = usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX);
        return Ok(lines.skip(skip).take(MAX_LINES).collect());
    }
    let limit = if count == 0 {
        MAX_LINES
    } else {
        count.min(MAX_LINES as i64) as usize
    };
    let size: usize = lines.rev().take(limit).map(str::len).sum();
    Ok(text[text.len() - size..].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn selected_instance_log_preserves_line_counts_and_bounds_io() {
        let instance = tempfile::tempdir().unwrap();
        let data = instance.path().join("data");
        fs::create_dir(&data).unwrap();
        let log = data.join("pagermaid.log.txt");
        assert!(instance_log_tail(instance.path(), 1)
            .await
            .unwrap()
            .is_empty());
        fs::write(&log, "first\rsecond\r\nlast").unwrap();
        assert_eq!(
            instance_log_tail(instance.path(), 2).await.unwrap(),
            "second\nlast"
        );
        assert_eq!(
            instance_log_tail(instance.path(), -1).await.unwrap(),
            "second\nlast"
        );
        assert!(instance_log_tail(instance.path(), i64::MIN)
            .await
            .unwrap()
            .is_empty());
        fs::write(&log, "x\n".repeat(MAX_LINES + 20)).unwrap();
        assert_eq!(
            instance_log_export(instance.path())
                .await
                .unwrap()
                .lines()
                .count(),
            MAX_LINES + 20
        );
        assert_eq!(
            instance_log_tail(instance.path(), i64::MAX)
                .await
                .unwrap()
                .lines()
                .count(),
            MAX_LINES
        );
        fs::write(&log, "x".repeat(MAX_BYTES as usize + 20)).unwrap();
        assert_eq!(
            instance_log_tail(instance.path(), 0).await.unwrap().len(),
            MAX_BYTES as usize
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_reader_rejects_symlinked_files_and_directories() {
        use std::os::unix::fs::symlink;
        let instance = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let data = instance.path().join("data");
        let log = outside.path().join("pagermaid.log.txt");
        fs::write(&log, "outside").unwrap();
        symlink(outside.path(), &data).unwrap();
        assert!(instance_log_tail(instance.path(), 1).await.is_err());
        fs::remove_file(&data).unwrap();
        fs::create_dir(&data).unwrap();
        symlink(&log, data.join("pagermaid.log.txt")).unwrap();
        assert!(instance_log_tail(instance.path(), 1).await.is_err());
    }
}
