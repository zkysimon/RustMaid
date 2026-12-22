//! Mirror the device field consumed by the legacy shutil.disk_usage call.
use pyo3::{exceptions::PyModuleNotFoundError, prelude::*};
use std::path::PathBuf;

pub(super) fn partition_devices(py: Python<'_>) -> PyResult<Vec<PathBuf>> {
    match py.import("psutil") {
        Ok(psutil) => psutil
            .call_method0("disk_partitions")?
            .try_iter()?
            .map(|part| part?.getattr("device")?.extract())
            .collect(),
        Err(err)
            if err.is_instance_of::<PyModuleNotFoundError>(py)
                && err.value(py).getattr("name")?.eq("psutil")? =>
        {
            native_devices()
        }
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn native_devices() -> PyResult<Vec<PathBuf>> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut devices = Vec::new();
    for letter in b'A'..=b'Z' {
        if mask & (1 << (letter - b'A')) == 0 {
            continue;
        }
        let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        // DRIVE_REMOVABLE, DRIVE_FIXED and DRIVE_CDROM are physical devices.
        if matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 5) {
            devices.push(PathBuf::from(format!("{}:\\", char::from(letter))));
        }
    }
    Ok(devices)
}

#[cfg(target_os = "linux")]
fn native_devices() -> PyResult<Vec<PathBuf>> {
    use std::{fs, path::Path};
    let mtab = Path::new("/etc/mtab");
    let mounts = if mtab.is_file() {
        mtab
    } else {
        Path::new("/proc/self/mounts")
    };
    Ok(mount_devices(
        &fs::read_to_string("/proc/filesystems")?,
        &fs::read(mounts)?,
    ))
}

#[cfg(target_os = "linux")]
fn mount_devices(types: &str, mounts: &[u8]) -> Vec<PathBuf> {
    use std::{collections::HashSet, ffi::OsString, os::unix::ffi::OsStringExt};
    let physical: HashSet<_> = types
        .lines()
        .map(str::trim)
        .filter_map(|line| match line.strip_prefix("nodev") {
            Some(name) if name.trim() == "zfs" => Some("zfs"),
            Some(_) => None,
            None => Some(line),
        })
        .collect();
    let mut devices = Vec::new();
    for line in mounts.split(|b| *b == b'\n') {
        let mut fields = line
            .split(|b| b.is_ascii_whitespace())
            .filter(|s| !s.is_empty());
        let (Some(device), Some(_mount), Some(kind)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if device == b"none" || !std::str::from_utf8(kind).is_ok_and(|kind| physical.contains(kind))
        {
            continue;
        }
        // /proc encodes whitespace and backslashes in mount fields as octal.
        let mut path = Vec::with_capacity(device.len());
        let mut remaining = device;
        while let Some((&byte, tail)) = remaining.split_first() {
            if byte == b'\\' {
                if let [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', rest @ ..] = tail {
                    path.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                    remaining = rest;
                    continue;
                }
            }
            path.push(byte);
            remaining = tail;
        }
        devices.push(PathBuf::from(OsString::from_vec(path)));
    }
    devices
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn physical_mounts_preserve_order_and_decode_device_names() {
    let mounts = br"/dev/a\040b /one ext4 rw 0 0
none /two ext4 rw 0 0
tmpfs /three tmpfs rw 0 0
pool/data /four zfs rw 0 0
/dev/a\040b /five ext4 rw 0 0
";
    let devices = mount_devices("nodev\ttmpfs\n\text4\nnodev\tzfs\n", mounts);
    assert_eq!(
        devices,
        [
            PathBuf::from("/dev/a b"),
            PathBuf::from("pool/data"),
            PathBuf::from("/dev/a b")
        ]
    );
}

#[cfg(not(any(target_os = "linux", windows)))]
fn native_devices() -> PyResult<Vec<PathBuf>> {
    Err(PyModuleNotFoundError::new_err(
        "psutil is required to enumerate partitions on this platform",
    ))
}
