use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use reqwest::{header, redirect, Client, Response, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub(crate) const REPOSITORY: &str = "zkysimon/RustMaid";
const MANIFEST: &str = "SHA256SUMS";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;
const MAX_JSON: u64 = 8 * 1024 * 1024;

pub(crate) fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn supported_tag(tag: &str) -> bool {
    if let Some(short) = tag.strip_prefix("build-") {
        return hex(short, 12);
    }
    tag.starts_with('v')
        && tag.len() > 1
        && tag.len() <= 100
        && !tag.contains("..")
        && !tag.ends_with('.')
        && tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))
}

#[derive(Clone, Copy)]
pub(crate) struct Target(pub(crate) &'static str);

impl Target {
    pub(crate) fn host() -> Result<Self> {
        let triple = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "gnu") => "x86_64-unknown-linux-gnu",
            ("linux", "aarch64") if cfg!(target_env = "gnu") => "aarch64-unknown-linux-gnu",
            ("windows", "x86_64") if cfg!(target_env = "msvc") => "x86_64-pc-windows-msvc",
            ("windows", "aarch64") if cfg!(target_env = "msvc") => "aarch64-pc-windows-msvc",
            _ => bail!("no official RustMaid binary release for this platform or C runtime"),
        };
        Ok(Self(triple))
    }

    pub(crate) fn windows(self) -> bool {
        self.0.ends_with("-windows-msvc")
    }
    /// The updater only consumes the complete, officially distributed Linux
    /// package. Keep host detection separate: it is also used to inspect
    /// existing managed slots and must not break rollback on other platforms.
    pub(crate) fn package_name(self) -> Result<&'static str> {
        match self.0 {
            "x86_64-unknown-linux-gnu" => Ok("rustmaid-linux-amd64.tar.gz"),
            "aarch64-unknown-linux-gnu" => Ok("rustmaid-linux-arm64.tar.gz"),
            _ => bail!("no official unified RustMaid package for this platform"),
        }
    }
    pub(crate) fn binary(self, legacy: bool) -> &'static str {
        match (self.windows(), legacy) {
            (false, false) => "bin/rustmaid",
            (true, false) => "bin/rustmaid.exe",
            (false, true) => "bin/pagermaid-legacy-host",
            (true, true) => "bin/pagermaid-legacy-host.exe",
        }
    }
    pub(crate) fn supports_wheel(self, name: &str) -> bool {
        // The packager emits normal GIL-enabled CPython wheels. Wheel tag
        // components may be dot-compressed (e.g. py2.py3 or manylinux variants).
        let Some(stem) = name.strip_suffix(".whl") else {
            return false;
        };
        let mut tags = stem.rsplit('-');
        let (Some(platforms), Some(abis), Some(pythons)) = (tags.next(), tags.next(), tags.next())
        else {
            return false;
        };
        let minor = if self.windows() { 13 } else { 10 };
        let cp = format!("cp3{minor}");
        let py = format!("py3{minor}");
        pythons.split('.').any(|python| {
            abis.split('.').any(|abi| {
                let language = match abi {
                    "none" => python == "py3" || python == py || python == cp,
                    "abi3" => python
                        .strip_prefix("cp3")
                        .and_then(|n| n.parse::<u32>().ok())
                        .is_some_and(|n| (2..=minor).contains(&n)),
                    _ => abi == cp && python == cp,
                };
                language
                    && platforms.split('.').any(|platform| {
                        if platform == "any" {
                            return abi == "none";
                        }
                        if self.windows() {
                            return platform
                                == if self.0.starts_with("x86_64") {
                                    "win_amd64"
                                } else {
                                    "win_arm64"
                                };
                        }
                        let arch = if self.0.starts_with("x86_64") {
                            "_x86_64"
                        } else {
                            "_aarch64"
                        };
                        platform.strip_suffix(arch).is_some_and(|os| {
                            matches!(
                                os,
                                "linux" | "manylinux1" | "manylinux2010" | "manylinux2014"
                            ) || os
                                .strip_prefix("manylinux_")
                                .and_then(|v| v.split_once('_'))
                                .is_some_and(|(a, b)| {
                                    a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok()
                                })
                        })
                    })
            })
        })
    }
    pub(crate) fn abi(self) -> &'static str {
        match self.0 {
            "x86_64-unknown-linux-gnu" => "cpython-310 linux-x86_64",
            "aarch64-unknown-linux-gnu" => "cpython-310 linux-aarch64",
            "x86_64-pc-windows-msvc" => "cpython-313 win-amd64",
            "aarch64-pc-windows-msvc" => "cpython-313 win-arm64",
            _ => unreachable!("known release target"),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Release {
    #[serde(rename = "tag_name")]
    pub(crate) tag: String,
    draft: bool,
    target_commitish: String,
    published_at: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    state: String,
    digest: Option<String>,
}

impl Release {
    fn asset(&self, name: &str, limit: u64) -> Result<&Asset> {
        let mut matches = self.assets.iter().filter(|a| a.name == name);
        let asset = matches
            .next()
            .with_context(|| format!("official release is missing {name}"))?;
        ensure!(matches.next().is_none(), "duplicate release asset {name}");
        ensure!(
            asset.state == "uploaded" && (1..=limit).contains(&asset.size),
            "incomplete or oversized release asset {name}"
        );
        if let Some(digest) = &asset.digest {
            ensure!(
                digest.strip_prefix("sha256:").is_some_and(|d| hex(d, 64)),
                "invalid GitHub asset digest for {name}"
            );
        }
        Ok(asset)
    }
}

impl Asset {
    fn verify(&self, hash: &str) -> Result<()> {
        if let Some(digest) = &self.digest {
            ensure!(
                digest.strip_prefix("sha256:") == Some(hash),
                "GitHub SHA-256 mismatch for {}",
                self.name
            );
        }
        Ok(())
    }
}

// GitHub's release API reports UTC timestamps in YYYY-MM-DDTHH:MM:SSZ.
// Validate calendar values before using their canonical lexical order. Missing
// or malformed timestamps on eligible entries make the feed unorderable.
fn valid_publication(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19) || c.is_ascii_digit())
    {
        return false;
    }
    let n = |a, b| s[a..b].parse::<u32>().unwrap();
    let (year, month, day) = (n(0, 4), n(5, 7), n(8, 10));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    };
    year != 0 && (1..=days).contains(&day) && n(11, 13) < 24 && n(14, 16) < 60 && n(17, 19) < 60
}

pub(crate) struct Github {
    client: Client,
    #[cfg(test)]
    fixture: Option<std::net::SocketAddr>,
}

fn cdn(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
        )
}

fn client(https_only: bool) -> Result<Client> {
    Ok(Client::builder()
        .https_only(https_only)
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .referer(false)
        .user_agent("RustMaid-release-updater")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(45))
        .timeout(Duration::from_secs(300))
        .redirect(redirect::Policy::custom(|attempt| {
            let from_asset = attempt.previous().first().is_some_and(|url| {
                url.scheme() == "https"
                    && url.host_str() == Some("github.com")
                    && url
                        .path()
                        .starts_with("/zkysimon/RustMaid/releases/download/")
            });
            if from_asset && attempt.previous().len() <= 3 && cdn(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()?)
}

impl Github {
    pub(crate) fn official() -> Result<Self> {
        Ok(Self {
            client: client(true)?,
            #[cfg(test)]
            fixture: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn loopback(addr: std::net::SocketAddr) -> Self {
        assert!(addr.ip().is_loopback());
        Self {
            client: client(false).unwrap(),
            fixture: Some(addr),
        }
    }

    fn origin(&self, api: bool) -> String {
        #[cfg(test)]
        if let Some(addr) = self.fixture {
            return format!("http://{addr}");
        }
        if api {
            "https://api.github.com".into()
        } else {
            "https://github.com".into()
        }
    }

    async fn get(&self, url: String, api: bool) -> Result<Response> {
        let accept = if api {
            "application/vnd.github+json"
        } else {
            "application/octet-stream"
        };
        let response = self
            .client
            .get(url)
            .header(header::ACCEPT, accept)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("contact GitHub Releases")?;
        ensure!(
            response.status() == reqwest::StatusCode::OK,
            "GitHub Releases returned HTTP {}",
            response.status()
        );
        Ok(response)
    }

    async fn json<T: serde::de::DeserializeOwned>(&self, resource: &str) -> Result<T> {
        let url = format!("{}/repos/{REPOSITORY}/{resource}", self.origin(true));
        let bytes = limited(self.get(url, true).await?, MAX_JSON).await?;
        serde_json::from_slice(&bytes).context("invalid GitHub release metadata")
    }

    pub(crate) async fn latest(&self) -> Result<Release> {
        // /latest omits main prereleases. Preserve eligibility for historical
        // build tags and explicit version releases, but GitHub list order does
        // not guarantee publication order. Inspect the bounded complete feed.
        let mut best: Option<Release> = None;
        let mut seen = BTreeSet::new();
        for page in 1..=20 {
            let releases: Vec<Release> = self
                .json(&format!("releases?per_page=30&page={page}"))
                .await?;
            ensure!(releases.len() <= 30, "invalid GitHub release page");
            let last = releases.len() < 30;
            for release in releases
                .into_iter()
                .filter(|r| !r.draft && supported_tag(&r.tag))
            {
                ensure!(
                    seen.insert(release.tag.clone()),
                    "duplicate tag in GitHub release listing"
                );
                ensure!(
                    release
                        .published_at
                        .as_deref()
                        .is_some_and(valid_publication),
                    "eligible GitHub release lacks a valid publication timestamp"
                );
                // A tag breaks equal-time ties deterministically, independently
                // of server order. Content/commit/asset validation remains later.
                if best.as_ref().is_none_or(|old| {
                    (&release.published_at, &release.tag) > (&old.published_at, &old.tag)
                }) {
                    best = Some(release);
                }
            }
            if last {
                return best.context("no published build or version release from RustMaid");
            }
        }
        bail!("GitHub release listing exceeded the bounded scan; refusing to guess")
    }

    /// Refuse automatic downgrade or branch switches. The compare route uses
    /// verified exact commit IDs and a single page because only ancestry is
    /// needed; it is never a source of downloadable URLs.
    pub(crate) async fn ensure_forward(&self, running: &str, candidate: &str) -> Result<()> {
        ensure!(
            hex(running, 40) && hex(candidate, 40),
            "invalid release comparison commits"
        );
        if running == candidate {
            return Ok(());
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
        }
        #[derive(Deserialize)]
        struct Comparison {
            status: String,
            ahead_by: u64,
            behind_by: u64,
            base_commit: Commit,
            merge_base_commit: Commit,
        }
        let comparison: Comparison = self
            .json(&format!(
                "compare/{running}...{candidate}?per_page=1&page=1"
            ))
            .await?;
        ensure!(
            comparison.status == "ahead" && comparison.ahead_by > 0 && comparison.behind_by == 0
                && comparison.base_commit.sha == running && comparison.merge_base_commit.sha == running,
            "published release does not descend from the running commit; refusing automatic downgrade or branch switch"
        );
        Ok(())
    }

    pub(crate) async fn commit(&self, release: &Release) -> Result<String> {
        #[derive(Deserialize)]
        struct Object {
            #[serde(rename = "type")]
            kind: String,
            sha: String,
        }
        #[derive(Deserialize)]
        struct Ref {
            #[serde(rename = "ref")]
            name: String,
            object: Object,
        }
        #[derive(Deserialize)]
        struct Tag {
            object: Object,
        }
        let tag = &release.tag;
        let reference: Ref = self.json(&format!("git/ref/tags/{tag}")).await?;
        ensure!(
            reference.name == format!("refs/tags/{tag}"),
            "GitHub returned a different tag"
        );
        let mut object = reference.object;
        for _ in 0..8 {
            ensure!(hex(&object.sha, 40), "invalid GitHub Git object ID");
            match object.kind.as_str() {
                "commit" => {
                    if let Some(short) = tag.strip_prefix("build-") {
                        ensure!(
                            object.sha.starts_with(short),
                            "build tag and Git commit differ"
                        );
                    }
                    if hex(&release.target_commitish, 40) {
                        ensure!(
                            object.sha == release.target_commitish,
                            "release target and Git tag commit differ"
                        );
                    }
                    return Ok(object.sha);
                }
                "tag" => {
                    object = self
                        .json::<Tag>(&format!("git/tags/{}", object.sha))
                        .await?
                        .object
                }
                _ => bail!("release tag does not name a Git commit"),
            }
        }
        bail!("too many annotated tags in GitHub release")
    }

    async fn download(&self, release: &Release, asset: &Asset) -> Result<Response> {
        // Intentionally construct the official URL; never follow URLs supplied in release JSON.
        let url = format!(
            "{}/{REPOSITORY}/releases/download/{}/{}",
            self.origin(false),
            release.tag,
            asset.name
        );
        let response = self.get(url, false).await?;
        ensure!(
            response.content_length().is_none_or(|n| n == asset.size),
            "incorrect download size for {}",
            asset.name
        );
        Ok(response)
    }

    pub(crate) async fn manifest(&self, release: &Release) -> Result<BTreeMap<String, String>> {
        let asset = release.asset(MANIFEST, MAX_MANIFEST)?;
        let bytes = limited(self.download(release, asset).await?, asset.size).await?;
        ensure!(bytes.len() as u64 == asset.size, "truncated SHA256SUMS");
        asset.verify(&format!("{:x}", Sha256::digest(&bytes)))?;
        checksums(&bytes)
    }

    pub(crate) async fn archive(
        &self,
        release: &Release,
        manifest: &BTreeMap<String, String>,
        name: &str,
        path: &Path,
    ) -> Result<()> {
        let expected = manifest
            .get(name)
            .with_context(|| format!("missing SHA256SUMS entry for {name}"))?;
        let asset = release.asset(name, MAX_ARCHIVE)?;
        asset.verify(expected)?;
        let mut response = self.download(release, asset).await?;
        let mut out = tokio::fs::File::create_new(path).await?;
        let mut hash = Sha256::new();
        let mut size = 0;
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            size += bytes.len() as u64;
            ensure!(size <= asset.size, "oversized download for {name}");
            hash.update(&bytes);
            out.write_all(&bytes).await?;
        }
        ensure!(size == asset.size, "truncated download for {name}");
        ensure!(
            format!("{:x}", hash.finalize()) == *expected,
            "SHA256SUMS mismatch for {name}"
        );
        out.flush().await?;
        Ok(())
    }
}

async fn limited(mut response: Response, limit: u64) -> Result<Vec<u8>> {
    ensure!(
        response.content_length().is_none_or(|n| n <= limit),
        "oversized GitHub response"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            bytes.len() as u64 + chunk.len() as u64 <= limit,
            "oversized GitHub response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn checksums(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut entries = BTreeMap::new();
    for line in std::str::from_utf8(bytes)?.lines() {
        let (digest, rest) = line.split_once(' ').context("malformed SHA256SUMS entry")?;
        let name = rest
            .strip_prefix([' ', '*'])
            .context("invalid SHA256SUMS separator")?;
        ensure!(
            hex(digest, 64)
                && !name.is_empty()
                && name.len() <= 150
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "invalid SHA256SUMS entry"
        );
        ensure!(
            entries.insert(name.to_owned(), digest.to_owned()).is_none(),
            "duplicate SHA256SUMS entry"
        );
    }
    ensure!(!entries.is_empty(), "empty SHA256SUMS");
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_official_https_asset_hosts_accept_a_redirect() {
        for url in [
            "https://release-assets.githubusercontent.com/asset?signature=redacted",
            "https://objects.githubusercontent.com/asset",
        ] {
            assert!(cdn(&Url::parse(url).unwrap()));
        }
        for url in [
            "https://example.invalid/asset",
            "http://release-assets.githubusercontent.com/asset",
            "https://release-assets.githubusercontent.com.example.invalid/asset",
            "https://objects.githubusercontent.com:8443/asset",
            "https://user@release-assets.githubusercontent.com/asset",
        ] {
            assert!(!cdn(&Url::parse(url).unwrap()));
        }
    }

    #[test]
    fn rejects_ambiguous_or_unusable_checksums() {
        let hash = "a".repeat(64);
        for contents in [
            String::new(),
            format!("{hash}  core\n{hash} *core\n"),
            format!("{hash}  ../core\n"),
            format!("{hash} core\n"),
            "broken  core\n".into(),
        ] {
            assert!(checksums(contents.as_bytes()).is_err());
        }
        assert_eq!(
            checksums(format!("{hash} *core\r\n").as_bytes()).unwrap()["core"],
            hash
        );
    }
}
