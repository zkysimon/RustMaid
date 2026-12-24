use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use crate::{invalid, Services};

fn check_scope(plugin: &str, key: &str) -> Result<()> {
    if plugin.is_empty() || key.is_empty() {
        return Err(invalid("Plugin and key must be nonempty."));
    }
    Ok(())
}

fn settings_for(db: &Connection, plugin: &str) -> Result<BTreeMap<String, String>> {
    let mut stmt = db.prepare("SELECT key, value FROM pm_plugin_settings WHERE plugin=?1")?;
    let rows = stmt.query_map([plugin], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()?)
}

fn change_setting(db: &Connection, plugin: &str, key: &str, value: Option<&str>) -> Result<()> {
    if let Some(value) = value {
        db.execute(
            "INSERT INTO pm_plugin_settings VALUES (?1, ?2, ?3)
             ON CONFLICT(plugin, key) DO UPDATE SET value=excluded.value",
            params![plugin, key, value],
        )?;
    } else {
        db.execute(
            "DELETE FROM pm_plugin_settings WHERE plugin=?1 AND key=?2",
            params![plugin, key],
        )?;
    }
    Ok(())
}

impl Services {
    /// Plugin-specific settings are intentionally scoped separately from account YAML.
    pub fn plugin_setting(&self, plugin: &str, key: &str) -> Result<Option<String>> {
        check_scope(plugin, key)?;
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT value FROM pm_plugin_settings WHERE plugin=?1 AND key=?2",
                    params![plugin, key],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    /// Read one plugin's guest configuration in a single snapshot.
    pub fn plugin_settings(&self, plugin: &str) -> Result<BTreeMap<String, String>> {
        if plugin.is_empty() {
            return Err(invalid("Plugin must be nonempty."));
        }
        self.read(|db| settings_for(db, plugin))
    }

    pub fn set_plugin_setting(&self, plugin: &str, key: &str, value: Option<&str>) -> Result<()> {
        check_scope(plugin, key)?;
        self.write(|db| change_setting(db, plugin, key, value))
    }

    /// Check a host's quota against the complete proposed map under the write
    /// transaction. A rejected write leaves the previous value intact.
    pub fn set_plugin_setting_checked(
        &self,
        plugin: &str,
        key: &str,
        value: &str,
        validate: impl FnOnce(&BTreeMap<String, String>) -> Result<()>,
    ) -> Result<()> {
        check_scope(plugin, key)?;
        self.write(|db| {
            change_setting(db, plugin, key, Some(value))?;
            validate(&settings_for(db, plugin)?)
        })
    }
}
