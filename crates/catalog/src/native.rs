use std::collections::BTreeSet;

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    content_sha256,
    feed::{self, child_url, has_native_hash_fields, parse_directory, read_list, read_response},
    valid_name, Catalog,
};

// Match the native runtime's package limits before allocating either response.
const MANIFEST_LIMIT: usize = 32 * 1024;
const WASM_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NativeRemote {
    pub name: String,
    pub version: String,
    pub description: String,
    /// Normalized URL of the directory containing list.json.
    pub source: String,
    #[serde(skip)]
    files: PackageFiles,
}

/// Package formats actually present in one candidate index.
#[derive(Debug)]
pub struct SourceProbe {
    pub native: Vec<NativeRemote>,
    pub historical: bool,
}

// Bind the index's digests to its package even if a caller edits the public metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
struct PackageFiles {
    directory: Url,
    version: String,
    manifest_sha256: String,
    wasm_sha256: String,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    version: String,
    des: Option<String>,
    #[serde(rename = "des-short", alias = "des_short")]
    des_short: Option<String>,
    manifest_sha256: String,
    wasm_sha256: String,
}

fn valid_id(name: &str) -> bool {
    name.len() <= 64
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        && valid_name(name)
}

async fn entries(client: &Client, source: &Url) -> Result<SourceProbe> {
    let response = client.get(child_url(source, &["list.json"])).send().await?;
    let rows = read_list(response).await?;
    let mut historical = false;
    let mut entries = Vec::new();
    let mut names = BTreeSet::new();
    for value in rows {
        if !has_native_hash_fields(&value) {
            // Historical versions are numbers or numeric strings. A semver row
            // claiming a native package must supply both digests.
            ensure!(
                !value
                    .get("version")
                    .and_then(Value::as_str)
                    .is_some_and(|s| semver::Version::parse(s).is_ok()),
                "native catalog entry lacks SHA-256 digests"
            );
            historical = historical || feed::Row::historical(value).is_some();
            continue;
        }
        let row: Row = serde_json::from_value(value).context("invalid native catalog entry")?;
        ensure!(
            valid_id(&row.name),
            "invalid native plugin name {:?}",
            row.name
        );
        semver::Version::parse(&row.version).context("invalid native plugin version")?;
        for hash in [&row.manifest_sha256, &row.wasm_sha256] {
            ensure!(
                hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid SHA-256 digest for native plugin {:?}",
                row.name
            );
        }
        ensure!(
            names.insert(row.name.clone()),
            "duplicate native plugin {:?}",
            row.name
        );
        let files = PackageFiles {
            directory: child_url(source, &[&row.name, ""]),
            version: row.version.clone(),
            manifest_sha256: row.manifest_sha256,
            wasm_sha256: row.wasm_sha256,
        };
        entries.push(NativeRemote {
            name: row.name,
            version: row.version,
            description: row
                .des
                .filter(|s| !s.is_empty())
                .or(row.des_short)
                .unwrap_or_default(),
            source: source.to_string(),
            files,
        });
    }
    ensure!(
        historical || !entries.is_empty(),
        "empty or unsupported catalog index"
    );
    Ok(SourceProbe {
        native: entries,
        historical,
    })
}

async fn verified_file(
    client: &Client,
    directory: &Url,
    file: &str,
    limit: usize,
    expected: &str,
) -> Result<Vec<u8>> {
    let response = client.get(child_url(directory, &[file])).send().await?;
    let bytes = read_response(response, limit)
        .await
        .with_context(|| format!("read {file}"))?;
    ensure!(
        expected.eq_ignore_ascii_case(&content_sha256(&bytes)),
        "{file} SHA-256 mismatch"
    );
    Ok(bytes)
}

impl Catalog {
    /// Explicitly configured native source URLs, in priority order without duplicates.
    pub fn native_sources(&self) -> Vec<String> {
        self.inner
            .native_sources
            .iter()
            .flatten()
            .map(Url::to_string)
            .collect()
    }

    /// Inspect only this candidate URL. Classify both formats from the same list.json
    /// response, including for a mixed feed. An empty or invalid index is an error.
    pub async fn probe_source(&self, url: &str) -> Result<SourceProbe> {
        let source = parse_directory(url)?;
        entries(&self.remote_client().await?, &source)
            .await
            .with_context(|| format!("read plugin catalog {source}"))
    }

    /// A valid historical index can contain zero native entries.
    pub async fn probe_native_source(&self, url: &str) -> Result<Vec<NativeRemote>> {
        Ok(self.probe_source(url).await?.native)
    }

    /// Read only the instance's native sources. An unavailable source is an error
    /// so a caller cannot mistake a partial listing for a missing package.
    pub async fn native_list(&self) -> Result<Vec<NativeRemote>> {
        let mut listing = Vec::new();
        for source in &self.inner.native_sources {
            let source = source
                .as_ref()
                .map_err(|e| anyhow!("invalid native catalog source: {e:#}"))?;
            let packages = entries(&self.remote_client().await?, source)
                .await
                .with_context(|| format!("read native catalog {source}"))?;
            ensure!(
                !packages.native.is_empty(),
                "no native packages in configured catalog {source}"
            );
            listing.extend(packages.native);
        }
        Ok(listing)
    }

    /// Download the pinned manifest and component from the selected configured source.
    pub async fn native_download(&self, remote: &NativeRemote) -> Result<(Vec<u8>, Vec<u8>)> {
        let source = self
            .inner
            .native_sources
            .iter()
            .flatten()
            .find(|url| url.as_str() == remote.source)
            .context("native catalog source is not configured for this instance")?;
        let files = &remote.files;
        ensure!(
            valid_id(&remote.name)
                && child_url(source, &[&remote.name, ""]) == files.directory
                && files.version == remote.version,
            "native package identity differs from the selected catalog entry"
        );
        let client = self.remote_client().await?;
        let manifest = verified_file(
            &client,
            &files.directory,
            "plugin.toml",
            MANIFEST_LIMIT,
            &files.manifest_sha256,
        )
        .await?;
        #[derive(Deserialize)]
        struct Identity {
            id: String,
            version: String,
        }
        let identity: Identity =
            toml::from_str(std::str::from_utf8(&manifest)?).context("invalid plugin.toml")?;
        ensure!(
            identity.id == remote.name && identity.version == remote.version,
            "plugin.toml identity differs from the catalog entry"
        );
        let wasm = verified_file(
            &client,
            &files.directory,
            "plugin.wasm",
            WASM_LIMIT,
            &files.wasm_sha256,
        )
        .await?;
        Ok((manifest, wasm))
    }
}
