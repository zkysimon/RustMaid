use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::{invalid, Services};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Timer {
    pub plugin: String,
    pub key: String,
    pub due_ms: i64,
}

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

pub fn now_ms() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

impl Services {
    /// The host supplies the authenticated plugin identity separately from its key.
    pub fn kv_get(&self, plugin: &str, key: &str) -> Result<Option<String>> {
        check_scope(plugin, key)?;
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT value FROM pm_kv WHERE plugin=?1 AND key=?2",
                    params![plugin, key],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    pub fn kv_put(&self, plugin: &str, key: &str, value: &str) -> Result<()> {
        check_scope(plugin, key)?;
        self.write(|db| {
            db.execute(
                "INSERT INTO pm_kv VALUES (?1, ?2, ?3)
                ON CONFLICT(plugin, key) DO UPDATE SET value=excluded.value",
                params![plugin, key, value],
            )?;
            Ok(())
        })
    }

    pub fn kv_delete(&self, plugin: &str, key: &str) -> Result<bool> {
        check_scope(plugin, key)?;
        self.write(|db| {
            Ok(db.execute(
                "DELETE FROM pm_kv WHERE plugin=?1 AND key=?2",
                params![plugin, key],
            )? != 0)
        })
    }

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

    pub fn timer_set(&self, plugin: &str, key: &str, delay_ms: u64) -> Result<()> {
        let delay = i64::try_from(delay_ms).context("timer delay out of range")?;
        let due = now_ms()?
            .checked_add(delay)
            .context("timer deadline out of range")?;
        self.timer_set_at(plugin, key, due)
    }

    pub fn timer_set_at(&self, plugin: &str, key: &str, due_ms: i64) -> Result<()> {
        check_scope(plugin, key)?;
        self.write(|db| {
            db.execute(
                "INSERT INTO pm_timers VALUES (?1, ?2, ?3)
                ON CONFLICT(plugin, key) DO UPDATE SET due_ms=excluded.due_ms",
                params![plugin, key, due_ms],
            )?;
            Ok(())
        })
    }

    pub fn timer_cancel(&self, plugin: &str, key: &str) -> Result<bool> {
        check_scope(plugin, key)?;
        self.write(|db| {
            Ok(db.execute(
                "DELETE FROM pm_timers WHERE plugin=?1 AND key=?2",
                params![plugin, key],
            )? != 0)
        })
    }

    /// Atomically remove and return due timers in deterministic deadline order.
    /// Delivery is at-most-once, even across independent processes. A crash after
    /// the commit may drop a callback. Never replay an unknown Telegram send.
    pub fn take_due(&self, through_ms: i64, limit: usize) -> Result<Vec<Timer>> {
        let limit = i64::try_from(limit).context("timer limit out of range")?;
        self.write(|db| {
            let mut stmt = db.prepare(
                "SELECT plugin, key, due_ms FROM pm_timers WHERE due_ms<=?1
                ORDER BY due_ms, plugin, key LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![through_ms, limit], |r| {
                Ok(Timer {
                    plugin: r.get(0)?,
                    key: r.get(1)?,
                    due_ms: r.get(2)?,
                })
            })?;
            let timers: Vec<Timer> = rows.collect::<rusqlite::Result<_>>()?;
            for timer in &timers {
                db.execute(
                    "DELETE FROM pm_timers WHERE plugin=?1 AND key=?2",
                    params![timer.plugin, timer.key],
                )?;
            }
            Ok(timers)
        })
    }
}
