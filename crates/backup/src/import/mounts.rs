//! Docker can expose two host directories as sibling mounts even when one
//! actually lives inside the other. Compare paths relative to the filesystem
//! root, without walking unrelated parts of the old project.

use std::{
    ffi::OsString,
    fs,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Result};

// mountinfo quotes whitespace and backslashes as octal byte escapes.
fn unescape(mut bytes: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(bytes.len());
    while let Some((&first, rest)) = bytes.split_first() {
        if let [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = bytes {
            path.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
            bytes = tail;
        } else {
            path.push(first);
            bytes = rest;
        }
    }
    OsString::from_vec(path).into()
}

fn backing_path<'a>(mounts: &'a [u8], path: &Path) -> Option<(&'a [u8], PathBuf)> {
    mounts
        .split(|&c| c == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&c| c == b' ');
            let device = fields.nth(2)?;
            let root = fields.next()?;
            let mountpoint = unescape(fields.next()?);
            let relative = path.strip_prefix(&mountpoint).ok()?;
            Some((
                mountpoint.as_os_str().len(),
                device,
                unescape(root).join(relative),
            ))
        })
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, dev, path)| (dev, path))
}

fn disjoint(mounts: &[u8], root: &Path, source: &Path) -> bool {
    let paths = |dir: &Path| {
        ["", "data", "plugins"]
            .into_iter()
            .filter_map(|name| backing_path(mounts, &dir.join(name)))
            .collect::<Vec<_>>()
    };
    let inputs = paths(source);
    paths(root).iter().all(|(dev, dest)| {
        inputs
            .iter()
            .all(|(other, src)| dev != other || (!dest.starts_with(src) && !src.starts_with(dest)))
    })
}

pub(super) fn check(root: &Path, source: &Path) -> Result<()> {
    // On hosts without procfs the caller still compares directory device/inode
    // identities and canonical paths.
    if let Ok(mounts) = fs::read("/proc/self/mountinfo") {
        ensure!(
            disjoint(&mounts, root, source),
            "source and destination mounts overlap"
        );
    }
    Ok(())
}

#[test]
fn nested_bind_mounts_and_distinct_sibling_volumes() {
    let mounts = br"1 0 0:1 / / rw - overlay overlay rw
2 1 8:2 /host/old\040name /legacy ro - ext4 /dev/sda2 ro
3 1 8:2 /host/old\040name/other/subdir /nested rw - ext4 /dev/sda2 rw
4 1 8:2 /host/old\040name2 /new rw - ext4 /dev/sda2 rw
5 1 8:2 /host/old\040name /app/data rw - ext4 /dev/sda2 rw
6 1 8:3 /host/old\040name /other rw - ext4 /dev/sda3 rw";
    let legacy = Path::new("/legacy");
    assert!(!disjoint(mounts, Path::new("/nested"), legacy));
    assert!(!disjoint(mounts, legacy, Path::new("/nested")));
    assert!(!disjoint(mounts, Path::new("/app"), legacy));
    assert!(disjoint(mounts, Path::new("/new"), legacy));
    assert!(disjoint(mounts, Path::new("/other"), legacy));
}
