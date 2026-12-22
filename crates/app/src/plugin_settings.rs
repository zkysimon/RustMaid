//! Owner-managed settings for installed plugins. The plugin chooses which keys to consume.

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
    let directory = root.join("plugins");
    let package = packages::find(&directory, plugin)?;
    if plugin != package.name {
        // A compatibility selector cannot write the winning package's settings
        // through a shadowed installation with different permissions.
        let selected = packages::find(&directory, &package.name)?;
        ensure!(
            selected.path == package.path,
            "settings belong to the selected package {:?}",
            package.name
        );
    }
    if package.family == Family::Native {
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
    }
    let scope = &package.name;
    validate_setting_key(key)?;

    let services = Services::open(root.join("data"))?;
    match (value, unset) {
        (Some(_), true) => bail!("cannot set a value and unset it together"),
        (Some(value), false) => {
            services.set_plugin_setting_checked(scope, key, value, validate_settings)?;
        }
        (None, true) => services.set_plugin_setting(scope, key, None)?,
        (None, false) => {
            return Ok(services
                .plugin_setting(scope, key)?
                .map_or(Value::Null, Value::String));
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn settings_quota_is_independent_for_each_installed_package() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let plugins = root.join("plugins");
        fs::create_dir_all(plugins.join("calendar"))?;
        fs::write(plugins.join("calendar/__init__.py"), "")?;
        fs::write(plugins.join("clock.py"), "")?;
        let services = Services::open(root.join("data"))?;
        for i in 0..64 {
            services.set_plugin_setting("clock", &format!("key-{i}"), Some("keep"))?;
        }
        assert!(execute(root, "clock", "extra", Some("rejected"), false).is_err());
        assert_eq!(execute(root, "clock", "extra", None, false)?, Value::Null);
        execute(root, "calendar", "extra", Some("accepted"), false)?;
        assert_eq!(execute(root, "calendar", "extra", None, false)?, "accepted");
        assert_eq!(services.plugin_settings("clock")?.len(), 64);
        Ok(())
    }

    #[test]
    fn settings_follow_the_selected_package_across_name_collisions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let plugins = root.join("plugins");
        fs::create_dir(&plugins)?;
        fs::write(plugins.join("clock.py.disabled"), "# manually installed")?;
        let setting =
            |name: &str, value: Option<&str>, unset| execute(root, name, "label", value, unset);
        setting("clock", Some("first clock"), false)?;
        assert!(setting("clock", Some(&"x".repeat(16 * 1024 + 1)), false).is_err());
        assert_eq!(setting("clock", None, false)?, "first clock");

        let native = plugins.join("clock");
        fs::create_dir(&native)?;
        let manifest = native.join("plugin.toml");
        let metadata = include_str!("../../wasm/tests/fixtures/services/plugin.toml")
            .replace("services-test", "clock");
        fs::write(&manifest, &metadata)?;
        let services = Services::open(root.join("data"))?;
        assert_eq!(
            services.plugin_setting("clock", "label")?.as_deref(),
            Some("first clock")
        );
        assert_eq!(setting("clock", None, false)?, "first clock");
        setting("clock", Some("second clock"), false)?;
        assert_eq!(setting("pm:clock", None, false)?, "second clock");
        assert!(setting("legacy:clock", Some("wrong owner"), false).is_err());

        fs::write(&manifest, metadata.replace(r#""settings", "#, ""))?;
        assert!(setting("clock", Some("unauthorized"), false).is_err());
        assert!(setting("legacy:clock", None, true).is_err());
        fs::remove_file(manifest)?;
        assert_eq!(setting("clock", None, false)?, "second clock");
        setting("clock", None, true)?;
        assert_eq!(services.plugin_setting("clock", "label")?, None);
        Ok(())
    }
}
