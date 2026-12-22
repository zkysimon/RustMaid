use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::mpsc::{sync_channel, SyncSender},
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

const ROTATE_AT: u64 = 8 * 1024 * 1024;

/// Disk and terminal writes run independently of the account's event loop.
pub struct Journal {
    sender: Option<SyncSender<String>>,
    worker: Option<JoinHandle<()>>,
}

impl Journal {
    pub fn open(root: &Path) -> Result<Self> {
        let path = root.join("data/pagermaid.log.txt");
        let (sender, input) = sync_channel::<String>(256);
        let worker = thread::Builder::new()
            .name("pagermaid-journal".into())
            .spawn(move || {
                for entry in input {
                    eprintln!("{entry}");
                    if let Err(e) = append(&path, &entry) {
                        eprintln!("writing runtime log: {e}");
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
        })
    }

    pub fn record(&self, message: impl AsRef<str>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let clean: String = message
            .as_ref()
            .chars()
            .take(2048)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(format!("[{now}] {clean}"));
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn append(path: &Path, entry: &str) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::other("log destination is not a regular file"))
        }
        Ok(meta) if meta.len() >= ROTATE_AT => fs::rename(path, path.with_extension("txt.1"))?,
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => (),
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{entry}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn written_entries_are_readable_by_the_existing_web_log_reader() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("data")).unwrap();
        let journal = Journal::open(root.path()).unwrap();
        journal.record("link\nclosed");
        drop(journal);
        assert!(pagermaid_web::instance_log_tail(root.path(), 1)
            .await
            .unwrap()
            .contains("link closed"));
    }
}
