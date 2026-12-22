//! Stage an explicitly selected local attachment and its legacy manifests.
//! Installing bytes never imports the file or asks the host to reload.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use pyo3::types::PyBytes;
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeSet,
    io::{ErrorKind, Read, Write},
    path::Component,
};

use super::*;

pub(super) fn read_file(dir: &Dir, name: &str) -> PyResult<Option<Vec<u8>>> {
    match dir.symlink_metadata(name) {
        Ok(meta) if !meta.is_file() => {
            return Err(PyValueError::new_err(format!(
                "expected a regular file at {name:?}"
            )))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        _ => (),
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(PyValueError::new_err(
            "expected a regular plugin or manifest",
        ));
    }
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(PyValueError::new_err(
            "plugin or manifest exceeds the catalog file limit",
        ));
    }
    Ok(Some(bytes))
}

pub(super) fn map(bytes: Option<&[u8]>) -> PyResult<Map<String, Value>> {
    bytes
        .map(|data| serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data)))
        .transpose()
        .map(|v| v.unwrap_or_default())
        .map_err(|e| PyValueError::new_err(e.to_string()))
}

pub(super) struct Change<'a> {
    dir: &'a Dir,
    name: String,
    temp: cap_tempfile::TempDir,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}
impl<'a> Change<'a> {
    pub(super) fn stage(
        edits: &mut Vec<Self>,
        dir: &'a Dir,
        name: &str,
        before: Option<Vec<u8>>,
        after: Option<Vec<u8>>,
    ) -> PyResult<()> {
        if before == after {
            return Ok(());
        }
        let temp = cap_tempfile::TempDir::new_in(dir)?;
        let perms = if before.is_some() {
            Some(dir.symlink_metadata(name)?.permissions())
        } else {
            None
        };
        for (filename, content) in [("original", &before), ("next", &after)] {
            if let Some(bytes) = content {
                let mut dest = temp.create(filename)?;
                dest.write_all(bytes)?;
                if let Some(perms) = &perms {
                    dest.set_permissions(perms.clone())?;
                }
                dest.sync_all()?;
            }
        }
        edits.push(Self {
            dir,
            name: name.to_owned(),
            temp,
            before,
            after,
        });
        Ok(())
    }

    fn publish(&self, undo: bool) -> PyResult<()> {
        let (expected, new, source) = if undo {
            (&self.after, &self.before, "original")
        } else {
            (&self.before, &self.after, "next")
        };
        if &read_file(self.dir, &self.name)? != expected {
            return Err(PyRuntimeError::new_err(format!(
                "{} changed during attachment publication",
                self.name
            )));
        }
        match (expected, new) {
            (None, Some(_)) => self.temp.hard_link(source, self.dir, &self.name)?,
            (Some(_), Some(_)) => self.temp.rename(source, self.dir, &self.name)?,
            (Some(_), None) => self.dir.remove_file(&self.name)?,
            _ => (),
        }
        Ok(())
    }
}
pub(super) fn commit(mut edits: Vec<Change<'_>>) -> PyResult<()> {
    for index in 0..edits.len() {
        if let Err(error) = edits[index].publish(false) {
            let mut failures = Vec::new();
            for applied in edits.drain(..index).rev() {
                if let Err(e) = applied.publish(true) {
                    if applied.before.is_some() {
                        // A newer edit or filesystem failure can block restoration.
                        // Keep its independent original, labelled beside the target.
                        if let Ok(mut label) = applied.temp.create("destination") {
                            let _ = label.write_all(applied.name.as_bytes());
                        }
                        let _ = applied.temp.into_dir();
                    }
                    failures.push(format!("{} ({e})", applied.name));
                }
            }
            if !failures.is_empty() {
                return Err(PyRuntimeError::new_err(format!(
                    "attachment failed ({error}); rollback failed: {}",
                    failures.join(", ")
                )));
            }
            return Err(error);
        }
    }
    Ok(())
}

// Parse imports rather than executing an attachment. An explicit loader-map
// choice still takes precedence. Neutral or ambiguous code uses the caller's dialect.
fn detected(py: Python<'_>, bytes: &[u8], path: &Path, fallback: &str) -> PyResult<String> {
    let ast = py.import("ast")?;
    let tree = ast.call_method1("parse", (PyBytes::new(py, bytes), path))?;
    let mut sdk = BTreeSet::new();
    let mut api = BTreeSet::new();
    for node in ast.call_method1("walk", (tree,))?.try_iter()? {
        let node = node?;
        match node.get_type().name()?.to_str()? {
            "Import" | "ImportFrom" => {
                if node
                    .getattr("level")
                    .ok()
                    .and_then(|n| n.extract::<u32>().ok())
                    .unwrap_or(0)
                    != 0
                {
                    continue;
                }
                let parent = node
                    .getattr("module")
                    .ok()
                    .and_then(|s| s.extract::<String>().ok());
                for alias in node.getattr("names")?.try_iter()? {
                    let name = alias?.getattr("name")?.extract::<String>()?;
                    let full = parent
                        .as_ref()
                        .map_or(name.clone(), |base| format!("{base}.{name}"));
                    match full.split('.').next() {
                        Some("pyrogram") => {
                            sdk.insert("pyro");
                        }
                        Some("telethon") => {
                            sdk.insert("modify");
                        }
                        _ => (),
                    }
                    match full.as_str() {
                        "pagermaid.listener.raw_listener" => {
                            api.insert("pyro");
                        }
                        "pagermaid.listener.config"
                        | "pagermaid.utils.obtain_message"
                        | "pagermaid.utils.attach_log" => {
                            api.insert("modify");
                        }
                        _ => (),
                    }
                }
            }
            "Attribute" => match node.getattr("attr")?.extract::<String>()?.as_str() {
                "reply_to_message" | "reply_text" | "on_message" | "from_user" => {
                    api.insert("pyro");
                }
                "get_reply_message" | "raw_text" | "respond" | "chat_id" => {
                    api.insert("modify");
                }
                _ => (),
            },
            _ => (),
        }
    }
    for evidence in [sdk, api] {
        if evidence.len() == 1 {
            return Ok(evidence.into_iter().next().unwrap().to_owned());
        }
    }
    Ok(fallback.to_owned())
}

#[pyfunction(pass_module)]
pub(super) fn install_attachment(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    filename: PathBuf,
    dialect: &str,
) -> PyResult<String> {
    if !matches!(dialect, "pyro" | "modify") {
        return Err(PyValueError::new_err("expected pyro or modify"));
    }
    let state = instance(module)?;
    let absolute;
    let relative = if filename.is_absolute() {
        // Normalize the drive/extended path spelling, retaining the leaf so
        // that the no-follow open still rejects a symbolic-link attachment.
        let parent = filename
            .parent()
            .ok_or_else(|| PyValueError::new_err("missing attachment directory"))?;
        absolute = parent.canonicalize()?.join(
            filename
                .file_name()
                .ok_or_else(|| PyValueError::new_err("missing attachment filename"))?,
        );
        absolute
            .strip_prefix(&state.root)
            .map_err(|_| PyValueError::new_err("select an attachment inside this instance"))?
    } else {
        filename.as_path()
    };
    let mut parts = relative.components().peekable();
    let root = Dir::open_ambient_dir(&state.root, ambient_authority())?;
    let mut parent = root.try_clone()?;
    let basename = loop {
        match parts.next() {
            Some(Component::CurDir) => continue,
            Some(Component::Normal(part)) if parts.peek().is_some() => {
                parent = parent.open_dir_nofollow(part)?
            }
            Some(Component::Normal(part)) => {
                break part
                    .to_str()
                    .ok_or_else(|| PyValueError::new_err("expected UTF-8 plugin filename"))?
            }
            _ => {
                return Err(PyValueError::new_err(
                    "expected an instance-relative plugin file",
                ))
            }
        }
    };
    let enabled = !basename.ends_with(".disabled");
    let name = basename
        .strip_suffix(".disabled")
        .unwrap_or(basename)
        .strip_suffix(".py")
        .filter(|n| models::valid_name(n))
        .ok_or_else(|| PyValueError::new_err("expected a .py or .py.disabled plugin filename"))?;
    let bytes = read_file(&parent, basename)?
        .ok_or_else(|| pyo3::exceptions::PyFileNotFoundError::new_err(filename.to_owned()))?;
    let derived = detected(module.py(), &bytes, &filename, dialect)?;
    state.local()?; // Ensure the canonical directories exist and are ordinary.
    let plugins = root.open_dir_nofollow("plugins")?;
    let data = root.open_dir_nofollow("data")?;
    let active = format!("{name}.py");
    let disabled = format!("{name}.py.disabled");
    let active_before = read_file(&plugins, &active)?;
    let off_before = read_file(&plugins, &disabled)?;
    if active_before.is_some() && off_before.is_some() {
        return Err(PyValueError::new_err(
            "both enabled and disabled plugin files exist",
        ));
    }
    let manifests = [
        (&plugins, "version.json"),
        (&data, "plugin_dialects.json"),
        (&data, "plugin_catalog_sources.json"),
        (&data, "plugin_origins.json"),
    ];
    let mut originals = Vec::new();
    let mut docs = Vec::new();
    for (dir, file) in manifests {
        let original = read_file(dir, file)?;
        docs.push(map(original.as_deref())?);
        originals.push(original);
    }
    let origin = docs[2].get(name);
    let existing = active_before.as_ref().or(off_before.as_ref());
    if let Some(record) = origin {
        serde_json::from_value::<pagermaid_catalog::Origin>(record.clone())
            .map_err(|e| PyValueError::new_err(format!("invalid plugin origin: {e}")))?;
    }
    if existing.is_some()
        && (origin.is_some_and(|o| o.get("url").is_some())
            || (origin.is_none() && existing.is_some_and(|prior| prior != &bytes)))
    {
        return Err(PyValueError::new_err("an existing plugin owns this filename; remove it explicitly before replacing it with an attachment"));
    }
    let manual = docs[1]
        .get(name)
        .cloned()
        .filter(|v| Some(v) != origin.and_then(|o| o.get("managed_loader_dialect")))
        .or_else(|| origin.and_then(|o| o.get("prior_loader_override")).cloned())
        .or_else(|| docs[3].get(name).cloned());
    let override_ = module
        .getattr("Config")?
        .getattr("PLUGIN_DIALECTS")?
        .call_method1("get", (name,))?
        .extract::<Option<String>>()?;
    let loader = override_
        .as_deref()
        .or(manual.as_ref().and_then(Value::as_str))
        .filter(|d| matches!(*d, "pyro" | "modify"))
        .unwrap_or(&derived);
    let mut recorded = json!({"dialect":derived,"managed_loader_dialect":loader});
    if let Some(prior) = &manual {
        recorded["prior_loader_override"] = prior.clone();
    }
    docs[0].remove(name);
    docs[1].insert(name.to_owned(), json!(loader));
    docs[2].insert(name.to_owned(), recorded);
    docs[3].remove(name);
    let mut edits = Vec::new();
    Change::stage(
        &mut edits,
        &plugins,
        &active,
        active_before,
        enabled.then(|| bytes.clone()),
    )?;
    Change::stage(
        &mut edits,
        &plugins,
        &disabled,
        off_before,
        (!enabled).then(|| bytes.clone()),
    )?;
    for (((dir, file), before), next) in manifests.into_iter().zip(originals).zip(docs) {
        if map(before.as_deref())? != next {
            let encoded = serde_json::to_vec_pretty(&next)
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
            Change::stage(&mut edits, dir, file, before, Some(encoded))?;
        }
    }
    let incoming = state.root.join(relative).canonicalize()?;
    let dest = state.root.join("plugins").join(basename);
    if !dest.canonicalize().is_ok_and(|p| p == incoming) {
        Change::stage(&mut edits, &parent, basename, Some(bytes), None)?;
    }
    commit(edits)?;
    this.call_method0("load_local_plugins")?;
    Ok(name.to_owned())
}
