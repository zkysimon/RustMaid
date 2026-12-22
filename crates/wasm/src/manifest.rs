use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub const API_VERSION: &str = "1.0.0";
pub const MANIFEST_FILE: &str = "plugin.toml";
pub const COMPONENT_FILE: &str = "plugin.wasm";
const MAX_MANIFEST_BYTES: usize = 32 * 1024;
pub(crate) const MAX_COMPONENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    Reply,
    Edit,
    Send,
    Delete,
    Kv,
    Settings,
    Timers,
    RawEvent,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reply => "reply",
            Self::Edit => "edit",
            Self::Send => "send",
            Self::Delete => "delete",
            Self::Kv => "kv",
            Self::Settings => "settings",
            Self::Timers => "timers",
            Self::RawEvent => "raw-event",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    pub id: String,
    pub version: String,
    pub api_version: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
}

impl Metadata {
    /// Inspect and validate registration data without compiling guest code.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let directory = package_directory(path.as_ref())?;
        Self::from_directory(&directory)
    }

    pub(crate) fn from_directory(directory: &Path) -> Result<Self> {
        let bytes = read_package_file(directory, MANIFEST_FILE, MAX_MANIFEST_BYTES)?;
        let manifest: Self =
            toml::from_str(std::str::from_utf8(&bytes)?).context("invalid plugin.toml")?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        let id = self.id.as_bytes();
        ensure!(
            id.first().is_some_and(u8::is_ascii_lowercase)
                && id.len() <= 64
                && id.iter().all(|c| c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'_' | b'-')),
            "invalid plugin id {:?} (expected a lowercase ASCII name)",
            self.id
        );
        semver::Version::parse(&self.version).context("invalid plugin version")?;
        ensure!(
            self.api_version == API_VERSION,
            "unsupported plugin API version {:?}",
            self.api_version
        );
        for (items, label) in [(&self.commands, "command"), (&self.events, "event")] {
            ensure!(items.len() <= 128, "too many {label} registrations");
            let mut seen = BTreeSet::new();
            for value in items {
                ensure!(
                    !value.is_empty()
                        && value.len() <= 128
                        && !value
                            .chars()
                            .any(|c| c.is_whitespace() || c.is_control() || c == ':'),
                    "invalid {label} {value:?}"
                );
                ensure!(seen.insert(value), "duplicate {label} {value:?}");
            }
        }
        let unique: BTreeSet<_> = self.capabilities.iter().collect();
        ensure!(
            unique.len() == self.capabilities.len(),
            "duplicate capability"
        );
        Ok(())
    }

    pub fn subscribes_to(&self, kind: &str) -> bool {
        let kind = canonical_kind(kind);
        self.events.iter().any(|event| match canonical_kind(event) {
            "*" | "raw" => true,
            "messages" => matches!(kind, "message" | "edited"),
            name => name == kind,
        })
    }
}

pub(crate) fn canonical_kind(kind: &str) -> &str {
    match kind {
        "new" | "new_message" => "message",
        "edit" | "edited_message" => "edited",
        other => other,
    }
}

pub(crate) fn package_directory(path: &Path) -> Result<PathBuf> {
    let path = if path.is_dir() {
        path
    } else {
        ensure!(
            path.file_name().is_some_and(|s| s == MANIFEST_FILE),
            "expected a package directory or plugin.toml"
        );
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    path.canonicalize()
        .with_context(|| format!("open package directory {}", path.display()))
}

pub(crate) fn read_package_file(directory: &Path, name: &str, limit: usize) -> Result<Vec<u8>> {
    let path = directory
        .join(name)
        .canonicalize()
        .with_context(|| format!("locate {} in {}", name, directory.display()))?;
    ensure!(
        path.starts_with(directory),
        "{name} resolves outside its package directory"
    );
    // Inspect the type before open, since opening a FIFO can block.
    ensure!(path.metadata()?.is_file(), "{name} must be a regular file");
    let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.len() <= limit as u64,
        "{name} must be a regular file of at most {limit} bytes"
    );
    let mut bytes = Vec::with_capacity(info.len() as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "{name} exceeds {limit} bytes");
    Ok(bytes)
}
