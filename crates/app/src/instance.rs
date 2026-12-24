use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use fs2::FileExt;

pub struct Instance {
    pub root: PathBuf,
    pub created_config: bool,
    _lock: File,
}

impl Instance {
    pub fn acquire(path: &Path) -> Result<Self> {
        fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
        let root = path
            .canonicalize()
            .context("resolve the instance directory")?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".pagermaid-rust.lock"))
            .context("open the instance lock")?;
        lock.try_lock_exclusive()
            .context("another process may already be using this RustMaid instance")?;
        pagermaid_backup::recover(&root).context("recover an interrupted local restore")?;
        Ok(Self {
            root,
            created_config: false,
            _lock: lock,
        })
    }

    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_initializer(path, || Ok(include_str!("../../../config.gen.yml").into()))
    }

    pub fn open_with_initializer(
        path: &Path,
        initialize: impl FnOnce() -> Result<String>,
    ) -> Result<Self> {
        let mut instance = Self::acquire(path)?;
        let root = &instance.root;
        let data = root.join("data");
        let mut private_data = fs::DirBuilder::new();
        private_data.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            private_data.mode(0o700);
        }
        private_data
            .create(&data)
            .context("create data directory")?;
        fs::create_dir_all(root.join("plugins")).context("create plugins directory")?;
        let config = data.join("config.yml");
        if !config.exists() {
            let old_config = root.join("config.yml");
            let contents = if old_config.is_file() {
                fs::read(&old_config).context("read existing root config.yml")?
            } else {
                initialize()?.into_bytes()
            };
            instance.created_config = create_config(&config, &contents)?;
        }
        Ok(instance)
    }

    pub fn has_legacy_plugins(&self) -> Result<bool> {
        Ok(crate::packages::discover(&self.root.join("plugins"))?
            .iter()
            .any(|package| package.enabled && package.family == crate::packages::Family::Legacy))
    }

    pub fn worker(&self, explicit: Option<&Path>) -> Result<PathBuf> {
        if let Some(path) = explicit {
            return path
                .canonicalize()
                .with_context(|| format!("legacy host {}", path.display()));
        }
        let exe = std::env::current_exe()?;
        let name = format!("pagermaid-legacy-host{}", std::env::consts::EXE_SUFFIX);
        let path = exe.with_file_name(name);
        anyhow::ensure!(path.is_file(),
            "Python plugins found in {}. Use the full RustMaid distribution (it includes the Python plugin worker), or set PAGERMAID_LEGACY_HOST to a matching worker.",
            self.root.join("plugins").display());
        Ok(path)
    }
}

fn create_config(path: &Path, bytes: &[u8]) -> Result<bool> {
    // Publish only after the complete configuration is flushed to disk.
    let parent = path.parent().context("missing config parent directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error).with_context(|| format!("publish {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_owner_and_existing_configuration() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.yml"), b"timezone: UTC\n").unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        assert!(instance.created_config);
        assert!(Instance::open(dir.path()).is_err());
        assert_eq!(
            fs::read(instance.root.join("data/config.yml")).unwrap(),
            b"timezone: UTC\n"
        );
        assert!(!instance.has_legacy_plugins().unwrap());
        fs::write(instance.root.join("plugins/old.py.disabled"), b"").unwrap();
        assert!(!instance.has_legacy_plugins().unwrap());
        fs::write(instance.root.join("plugins/old.py"), b"").unwrap();
        assert!(instance.has_legacy_plugins().unwrap());
        drop(instance);
        assert!(!Instance::open(dir.path()).unwrap().created_config);
    }

    #[test]
    fn migrated_configuration_never_prompts_for_credentials() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.yml"), b"application_language: en\n").unwrap();
        let instance =
            Instance::open_with_initializer(dir.path(), || panic!("migration prompted")).unwrap();
        assert!(instance.created_config);
        assert_eq!(
            fs::read_to_string(instance.root.join("data/config.yml")).unwrap(),
            "application_language: en\n"
        );
    }
}
