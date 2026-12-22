//! Sharing policy for original distribution files. Local installation and
//! receipt verification can still use the complete distribution.
use std::{fmt, sync::LazyLock};

use anyhow::Result;
use regex::bytes::Regex;

/// Safe to display in the originating chat without revealing a member name.
#[derive(Debug)]
pub(crate) struct PrivatePackageFile;

impl fmt::Display for PrivatePackageFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sharing refused because the package contains a log, account session, or credential file.")
    }
}

impl std::error::Error for PrivatePackageFile {}

fn private_filename(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", &path));
    let directory = parent.rsplit('/').next().unwrap_or_default();
    // Recognize rotated logs and backups of sessions as well as the live files.
    let mut name = leaf;
    while let Some((stem, extension)) = name.rsplit_once('.') {
        let rotated = extension.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && extension.bytes().all(|b| b.is_ascii_digit() || b == b'-');
        if !rotated
            && !matches!(
                extension,
                "tar" | "zip" | "gz" | "xz" | "bz2" | "zst" | "bak" | "backup" | "old"
            )
        {
            break;
        }
        name = stem;
    }
    let log = name.ends_with(".log")
        || name.ends_with(".log.txt")
        || matches!(name, "log.txt" | "watchdog-restarts.jsonl");
    let session = [
        ".session",
        ".session-wal",
        ".session-shm",
        ".session-journal",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix));
    let environment = name.ends_with(".env")
        || name
            .strip_prefix(".env.")
            .is_some_and(|profile| !matches!(profile, "example" | "sample" | "template" | "dist"));
    let credential = matches!(
        name,
        ".netrc"
            | "_netrc"
            | ".pypirc"
            | ".git-credentials"
            | "credentials.json"
            | "application_default_credentials.json"
            | "service-account.json"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | "id_ecdsa_sk"
            | "id_ed25519_sk"
            | "privkey.pem"
            | "api.key"
            | "signing.key"
            | "secret.key"
            | "private.key"
            | "tls.key"
            | "server.key"
            | "client.key"
            | "deploy.key"
    ) || [".p12", ".pfx", ".ppk", ".keytab"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
        || matches!(
            (directory, name),
            (".aws", "credentials") | (".kube", "config")
        );
    log || session || environment || credential
}

pub(super) fn check_file(path: &str, bytes: &[u8]) -> Result<()> {
    // A PEM/PGP block can also be embedded in a script or JSON credential.
    // Require armored contents so public certificates and code which merely
    // mentions a private-key header can still be shared.
    static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
        let nl = r"(?:\r?\n|\\n|\\r\\n)";
        let label = r"(?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?";
        let metadata = r"(?:[A-Za-z-]+:[^\r\n\\]*)?";
        Regex::new(&format!(
            r"-----BEGIN {label}-----{nl}(?:{metadata}{nl})*(?:[A-Za-z0-9+/=]+{nl})+-----END {label}-----"
        )).expect("valid private-key block pattern")
    });
    if private_filename(path) || PRIVATE_KEY.is_match(bytes) {
        Err(PrivatePackageFile.into())
    } else {
        Ok(())
    }
}
