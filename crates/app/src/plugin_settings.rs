//! Owner-managed settings for installed plugins. The plugin chooses which keys to consume.

use std::path::Path;

use anyhow::{bail, ensure, Result};
use pagermaid_services::Services;
use serde_json::Value;

use crate::packages;
use std::collections::BTreeMap;

fn validate_setting_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= 128 && !key.chars().any(char::is_control),
        "invalid plugin setting key"
    );
    Ok(())
}

fn validate_settings(entries: &BTreeMap<String, String>) -> Result<()> {
    ensure!(entries.len() <= 64, "too many plugin settings");
    for (key, value) in entries {
        validate_setting_key(key)?;
        ensure!(value.len() <= 16 * 1024, "setting value is too large");
    }
    ensure!(
        entries
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            <= 128 * 1024,
        "settings byte quota exceeded"
    );
    Ok(())
}

pub(crate) fn execute(
    root: &Path,
    plugin: &str,
    key: &str,
    value: Option<&str>,
    unset: bool,
) -> Result<Value> {
    let directory = root.join("plugins");
    let package = packages::find(&directory, plugin)?;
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

        let old = plugins.join("clock");
        fs::create_dir(&old)?;
        fs::write(old.join("plugin.toml"), "obsolete")?;
        let services = Services::open(root.join("data"))?;
        assert_eq!(setting("legacy:clock", None, false)?, "first clock");
        assert!(setting("pm:clock", Some("rejected"), false).is_err());
        setting("clock", None, true)?;
        assert_eq!(services.plugin_setting("clock", "label")?, None);
        Ok(())
    }
}
