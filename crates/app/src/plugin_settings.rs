//! Instance CLI for settings exposed by a locally installed native plugin.

use std::path::Path;

use anyhow::{bail, ensure, Result};
use pagermaid_services::Services;
use pagermaid_wasm::{validate_setting_key, validate_settings, Capability, Metadata};
use serde_json::Value;

use crate::packages::{self, Family};

pub(crate) fn execute(
    root: &Path,
    plugin: &str,
    key: &str,
    value: Option<&str>,
    unset: bool,
) -> Result<Value> {
    let package = packages::find(&root.join("plugins"), plugin)?;
    ensure!(
        package.family == Family::Native,
        "settings require a native plugin"
    );
    let manifest = Metadata::load(&package.path)?;
    ensure!(
        manifest.id == package.name,
        "installed directory and manifest plugin IDs differ"
    );
    ensure!(
        manifest.capabilities.contains(&Capability::Settings),
        "plugin {:?} does not declare the settings capability",
        manifest.id
    );
    validate_setting_key(key)?;

    let services = Services::open(root.join("data"))?;
    match (value, unset) {
        (Some(_), true) => bail!("cannot set a value and unset it together"),
        (Some(value), false) => {
            services.set_plugin_setting_checked(&manifest.id, key, value, validate_settings)?;
        }
        (None, true) => services.set_plugin_setting(&manifest.id, key, None)?,
        (None, false) => {
            return Ok(services
                .plugin_setting(&manifest.id, key)?
                .map_or(Value::Null, Value::String));
        }
    }
    Ok(Value::Null)
}
