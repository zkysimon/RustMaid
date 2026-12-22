use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use crate::{files, invalid, Services};

fn read_map(path: &Path) -> Result<Map<String, Value>> {
    let Some(bytes) = files::read(path)? else {
        return Ok(Map::new());
    };
    serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
        .with_context(|| format!("expected a plugin mapping in {}", path.display()))
}

fn add_dialects(result: &mut BTreeMap<String, String>, source: &Map<String, Value>) {
    for (name, value) in source {
        if let Some(dialect @ ("modify" | "pyro")) = value.as_str() {
            result.insert(name.to_owned(), dialect.to_owned());
        }
    }
}

impl Services {
    /// Resolve the same precedence as the legacy SDK loader. Package discovery
    /// and enabled/disabled filenames are owned by the application.
    pub fn plugin_dialects(&self) -> Result<BTreeMap<String, String>> {
        self.read(|_| {
            let mut result = BTreeMap::new();
            for file in ["plugin_origins.json", "plugin_dialects.json"] {
                match read_map(&self.0.dir.join(file)) {
                    Ok(map) => add_dialects(&mut result, &map),
                    // The legacy loader ignores a malformed optional dialect
                    // file and can still use the other file and YAML overrides.
                    Err(e) if e.is::<serde_json::Error>() => continue,
                    Err(e) => return Err(e),
                }
            }
            if let Some(overrides) = self
                .config()?
                .get("plugin_dialects")
                .and_then(Value::as_object)
            {
                add_dialects(&mut result, overrides);
            }
            Ok(result)
        })
    }

    /// Change a recorded package dialect. Existing YAML overrides retain precedence.
    pub fn set_plugin_dialect(&self, plugin: &str, dialect: Option<&str>) -> Result<()> {
        if plugin.trim().is_empty() || dialect.is_some_and(|d| !matches!(d, "pyro" | "modify")) {
            return Err(invalid(
                "Expected a plugin name and the pyro or modify dialect.",
            ));
        }
        self.write(|_| {
            let path = self.0.dir.join("plugin_dialects.json");
            let mut stored = read_map(&path)?;
            let changed = if let Some(dialect) = dialect {
                let value = Value::String(dialect.to_owned());
                stored.insert(plugin.to_owned(), value.clone()) != Some(value)
            } else {
                stored.remove(plugin).is_some()
            };
            if changed {
                files::publish(&path, &serde_json::to_vec(&stored)?)?;
            }
            Ok(())
        })
    }
}
