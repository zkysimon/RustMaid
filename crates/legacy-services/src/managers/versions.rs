//! The legacy writable version_map can include pins for files absent from disk.
use std::collections::BTreeSet;
use std::io::ErrorKind;

use super::*;
use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use serde_json::{Map, Value};

fn directory(module: &Bound<'_, PyModule>) -> PyResult<Dir> {
    let dir = Dir::open_ambient_dir(&instance(module)?.root, ambient_authority())?;
    match dir.create_dir("plugins") {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
        _ => (),
    }
    Ok(dir.open_dir_nofollow("plugins")?)
}

pub(super) fn enabled(module: &Bound<'_, PyModule>, name: &str) -> PyResult<bool> {
    file_exists(module, name, ".py")
}

pub(super) fn file_exists(
    module: &Bound<'_, PyModule>,
    name: &str,
    extension: &str,
) -> PyResult<bool> {
    if !models::valid_name(name) {
        return Ok(false);
    }
    match directory(module)?.symlink_metadata(format!("{name}{extension}")) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

const NAME: &str = "version.json";

fn read(dir: &Dir) -> PyResult<Map<String, Value>> {
    attachment::map(attachment::read_file(dir, NAME)?.as_deref())
}

fn publish(dir: &Dir, expected: &Map<String, Value>, updated: &Map<String, Value>) -> PyResult<()> {
    let before = attachment::read_file(dir, NAME)?;
    if &attachment::map(before.as_deref())? != expected {
        return Err(PyRuntimeError::new_err(
            "plugin versions changed during publication",
        ));
    }
    let mut changes = Vec::new();
    let serialized =
        serde_json::to_vec_pretty(updated).map_err(|e| PyValueError::new_err(e.to_string()))?;
    attachment::Change::stage(&mut changes, dir, NAME, before, Some(serialized))?;
    attachment::commit(changes)
}

fn value(py: Python<'_>, map: &Map<String, Value>) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("json")?
        .call_method1("loads", (Value::Object(map.clone()).to_string(),))?
        .unbind())
}

fn json_map(dict: &Bound<'_, PyAny>) -> PyResult<Map<String, Value>> {
    let text: String = dict
        .py()
        .import("json")?
        .call_method1("dumps", (dict,))?
        .extract()?;
    serde_json::from_str(&text).map_err(|e| PyValueError::new_err(e.to_string()))
}

fn remember(this: &Bound<'_, PyAny>, map: &Map<String, Value>) -> PyResult<()> {
    let db = value(this.py(), map)?;
    let current = this.getattr("version_map")?;
    current.call_method0("clear")?;
    current.call_method1("update", (db.bind(this.py()),))?;
    this.setattr("_loaded_versions", db)
}

#[pyfunction(pass_module)]
pub(super) fn load_local_version_map(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
) -> PyResult<()> {
    remember(this, &read(&directory(module)?)?)
}

#[pyfunction(pass_module)]
pub(super) fn save_local_version_map(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let original = json_map(&this.getattr("_loaded_versions")?)?;
    let desired = json_map(&this.getattr("version_map")?)?;
    let dir = directory(module)?;
    let current = read(&dir)?;
    let mut updated = current.clone();
    for key in original
        .keys()
        .chain(desired.keys())
        .collect::<BTreeSet<_>>()
    {
        if original.get(key) == desired.get(key) {
            continue;
        }
        if current.get(key) != original.get(key) && current.get(key) != desired.get(key) {
            return Err(PyRuntimeError::new_err(format!(
                "concurrent version change for {key}"
            )));
        }
        if let Some(v) = desired.get(key) {
            if !models::valid_name(key)
                || v.as_f64()
                    .or_else(|| v.as_str()?.parse::<f64>().ok())
                    .is_none_or(|n| !n.is_finite())
            {
                return Err(PyValueError::new_err("invalid plugin name or version"));
            }
            updated.insert(key.clone(), v.clone());
        } else {
            updated.remove(key);
        }
    }
    publish(&dir, &current, &updated)?;
    remember(this, &updated)
}

#[pyfunction(pass_module)]
pub(super) fn set_local_version(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
    version: f64,
) -> PyResult<()> {
    if !models::valid_name(name) || !version.is_finite() {
        return Err(PyValueError::new_err("invalid plugin name or version"));
    }
    let dir = directory(module)?;
    let old = read(&dir)?;
    let mut updated = old.clone();
    updated.insert(name.to_owned(), Value::from(version));
    publish(&dir, &old, &updated)?;
    remember(this, &updated)
}

#[pyfunction]
pub(super) fn get_local_version(this: &Bound<'_, PyAny>, name: &str) -> PyResult<Option<f64>> {
    let value = this.getattr("version_map")?.call_method1("get", (name,))?;
    if !value.is_truthy()? {
        return Ok(None);
    }
    Ok(Some(
        this.py()
            .import("builtins")?
            .call_method1("float", (value,))?
            .extract()?,
    ))
}

#[pyfunction]
pub(super) fn get_plugin_install_status(this: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    this.getattr("version_map")?.contains(name)
}

#[pyfunction(pass_module)]
pub(super) fn get_plugin_load_status(module: &Bound<'_, PyModule>, name: &str) -> PyResult<bool> {
    enabled(module, name)
}
