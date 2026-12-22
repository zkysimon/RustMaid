use std::io::Read;

use anyhow::{ensure, Context, Result};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use tar::{Archive, Builder, EntryType, Header};

use super::{
    artifact::{validate_members, validate_path, Members, MAX_MEMBERS, MAX_PATH},
    LIMIT,
};

// Includes tar headers, long names, block padding and the two end markers.
const MAX_TAR: usize = LIMIT + 8 * 1024 * 1024;

pub(super) fn pack(members: &Members) -> Result<Vec<u8>> {
    validate_members(members)?;
    let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut tar_size = 1024;
    for (name, body) in members {
        let bytes = body.as_deref().unwrap_or_default();
        // GNU long names have their own header and padded body.
        tar_size += 512 + bytes.len().next_multiple_of(512);
        if name.len() >= 100 {
            tar_size += 512 + (name.len() + 1).next_multiple_of(512);
        }
        ensure!(
            tar_size <= MAX_TAR,
            "package archive metadata exceeds the size limit"
        );
        let mut header = Header::new_gnu();
        let directory = body.is_none();
        header.set_entry_type(if directory {
            EntryType::Directory
        } else {
            EntryType::Regular
        });
        header.set_mode(if directory { 0o755 } else { 0o644 });
        header.set_size(bytes.len() as u64);
        header.set_mtime(0);
        builder.append_data(&mut header, name, bytes)?;
    }
    let bytes = builder.into_inner()?.finish()?;
    ensure!(bytes.len() <= LIMIT, "compressed package exceeds 16 MiB");
    Ok(bytes)
}

/// Parse into bounded memory only. No tar path, mode, link or other metadata is
/// ever applied to the filesystem. The caller stages an independently approved offer.
pub(super) fn unpack(bytes: &[u8]) -> Result<Members> {
    ensure!(
        (1..=LIMIT).contains(&bytes.len()),
        "expected a package document of up to 16 MiB"
    );
    let mut decoder = GzDecoder::new(bytes);
    let mut tar = Vec::new();
    decoder
        .by_ref()
        .take(MAX_TAR as u64 + 1)
        .read_to_end(&mut tar)?;
    ensure!(
        tar.len() <= MAX_TAR,
        "expanded package exceeds the size limit"
    );
    ensure!(
        decoder.into_inner().is_empty(),
        "unexpected data after compressed package"
    );
    check_headers(&tar)?;

    let mut archive = Archive::new(tar.as_slice());
    let mut members = Members::new();
    let mut remaining = LIMIT;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        ensure!(
            kind.is_file() || kind.is_dir(),
            "expected a regular package member"
        );
        ensure!(
            entry.link_name_bytes().is_none(),
            "unexpected package link target"
        );
        let path = entry.path_bytes();
        let name = std::str::from_utf8(&path).context("package member is not UTF-8")?;
        let name = if kind.is_dir() {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        validate_path(name)?;
        let name = name.to_owned();
        ensure!(
            members.len() < MAX_MEMBERS && !members.contains_key(&name),
            "duplicate or excessive package members"
        );
        let size = usize::try_from(entry.size())?;
        remaining = remaining
            .checked_sub(size)
            .context("package exceeds 16 MiB")?;
        let body = if kind.is_dir() {
            ensure!(size == 0, "nonempty tar directory record");
            None
        } else {
            let mut body = Vec::with_capacity(size);
            entry.read_to_end(&mut body)?;
            ensure!(body.len() == size, "truncated package file");
            Some(body)
        };
        members.insert(name, body);
    }
    // A tar writer can omit records for nonempty parent directories.
    let paths: Vec<_> = members.keys().cloned().collect();
    for path in &paths {
        let mut current = path.as_str();
        while let Some((parent, _)) = current.rsplit_once('/') {
            if members.contains_key(parent) {
                break;
            }
            ensure!(members.len() < MAX_MEMBERS, "too many package directories");
            members.insert(parent.to_owned(), None);
            current = parent;
        }
    }
    validate_members(&members)?;
    Ok(members)
}

// Inspect raw headers before tar collects GNU/PAX extension records internally.
// A sparse file, link or big metadata record is rejected even when no regular
// member follows. Also require a complete tar terminator and zero-only padding.
fn check_headers(tar: &[u8]) -> Result<()> {
    let mut archive = Archive::new(tar);
    let mut pending_extension = false;
    for (index, entry) in archive.entries()?.raw(true).enumerate() {
        let mut entry = entry?;
        ensure!(index < 2 * MAX_MEMBERS, "too many tar headers");
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
            ensure!(
                !pending_extension && entry.size() <= 2 * MAX_PATH as u64,
                "unexpected tar extension record"
            );
            if kind.is_pax_local_extensions() {
                // The raw and extended views must agree on every file boundary.
                // Attributes affecting size, sparse layout or links are unnecessary.
                for attribute in entry.pax_extensions()?.context("missing PAX metadata")? {
                    ensure!(
                        matches!(
                            attribute?.key()?,
                            "path"
                                | "mtime"
                                | "atime"
                                | "ctime"
                                | "uid"
                                | "gid"
                                | "uname"
                                | "gname"
                        ),
                        "unsupported PAX package attribute"
                    );
                }
            }
            pending_extension = true;
        } else {
            ensure!(
                (kind.is_file() || kind.is_dir()) && entry.size() <= LIMIT as u64,
                "unsupported package member"
            );
            pending_extension = false;
        }
    }
    let tail = archive.into_inner();
    ensure!(
        !pending_extension
            && tail.len() >= 512
            && tail.len().is_multiple_of(512)
            && tail.iter().all(|&b| b == 0),
        "invalid tar terminator or trailing package data"
    );
    Ok(())
}
