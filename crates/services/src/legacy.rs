//! Adopt the live SqliteDict in place. Opaque plugin values stay in the table
//! in their original encoding. Only decode known application keys into their
//! expected primitive Rust types. No Python interpreter is involved.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use pagermaid_router::{default_prefixes, validate_prefixes};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Serialize};

use crate::{mirrors, Services};

pub(crate) const PREFIX_KEY: &str = "pagermaid.command_prefixes";
pub(crate) const SUDO_LIST: &str = "sudo_list";
pub(crate) const SUDO_ENABLE: &str = "sudo_enable";
pub(crate) const IGNORE_KEY: &str = "ignore_groups.sub";

pub(crate) fn migrate(db: &mut Connection, dir: &Path) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'pm_services_schema')",
        [], |r| r.get(0)
    )?;
    if exists {
        let versions: Vec<i64> = tx
            .prepare("SELECT version FROM pm_services_schema")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ensure!(
            versions == [1],
            "unsupported RustMaid service schema {versions:?}"
        );
    } else {
        tx.execute_batch(include_str!("schema.sql"))?;
        // A legacy table with this name can be shared in place. A view or a
        // virtual table must never be used as an authorization store.
        let kind: String = tx.query_row(
            "SELECT type FROM pragma_table_list WHERE schema='main' AND name='unnamed'",
            [],
            |r| r.get(0),
        )?;
        ensure!(kind == "table", "expected a SqliteDict table named unnamed");
        let primary_key: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('unnamed')
            WHERE name='key' AND pk=1)",
            [],
            |r| r.get(0),
        )?;
        ensure!(primary_key, "invalid SqliteDict primary key");
        tx.prepare("SELECT key, value FROM unnamed LIMIT 0")?;
        mirrors::initialize(&tx, dir)?;
        tx.execute("INSERT INTO pm_services_schema VALUES (1)", [])?;
    }
    tx.execute_batch(crate::restart::SCHEMA)?;
    tx.execute_batch(crate::update_receipt::SCHEMA)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn raw(db: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    Ok(db
        .query_row("SELECT value FROM unnamed WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

pub(crate) fn put_raw(db: &Connection, key: &str, value: &[u8]) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO unnamed (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn get<T: DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>> {
    raw(db, key)?
        .map(|bytes| {
            serde_pickle::from_slice(&bytes, Default::default())
                .with_context(|| format!("invalid SqliteDict value for {key}"))
        })
        .transpose()
}

pub(crate) fn put<T: Serialize>(db: &Connection, key: &str, value: &T) -> Result<()> {
    let bytes = serde_pickle::to_vec(value, Default::default())?;
    put_raw(db, key, &bytes)
}

pub(crate) fn prefixes(db: &Connection) -> Result<Vec<String>> {
    let Some(bytes) = raw(db, PREFIX_KEY)? else {
        return Ok(default_prefixes());
    };
    // Match the legacy fallback, leaving the original bytes available for
    // inspection until the owner explicitly changes or resets the setting.
    let saved: Option<Vec<String>> = serde_pickle::from_slice(&bytes, Default::default()).ok();
    Ok(saved
        .and_then(|values| validate_prefixes(&values).ok())
        .unwrap_or_else(default_prefixes))
}

pub(crate) fn change_prefixes(
    db: &Connection,
    action: &str,
    values: &[String],
) -> Result<Vec<String>> {
    let current = prefixes(db)?;
    let next = pagermaid_router::update_prefixes(&current, action, values)
        .map_err(|e| crate::invalid(e.to_string()))?;
    if next != current || matches!(action, "set" | "reset") {
        // Legacy code (and plugins reading SqliteDict directly) observes a
        // tuple after a prefix update or reset. Vec serializes as a Python list.
        let tuple = serde_pickle::Value::Tuple(
            next.iter()
                .cloned()
                .map(serde_pickle::Value::String)
                .collect(),
        );
        put_raw(
            db,
            PREFIX_KEY,
            &serde_pickle::value_to_vec(&tuple, Default::default())?,
        )?;
    }
    Ok(next)
}

impl Services {
    pub fn prefixes(&self) -> Result<Vec<String>> {
        self.read(prefixes)
    }

    pub fn update_prefixes(&self, action: &str, values: &[String]) -> Result<Vec<String>> {
        self.write(|db| change_prefixes(db, action, values))
    }

    /// Trusted compatibility-host API. Values are original Python pickle bytes.
    /// Never expose access to this shared namespace to untrusted native guests.
    pub fn legacy_get_raw(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.read(|db| raw(db, key))
    }

    pub fn legacy_put_raw(&self, key: &str, value: &[u8]) -> Result<()> {
        self.write(|db| put_raw(db, key, value))
    }

    pub fn legacy_delete(&self, key: &str) -> Result<bool> {
        self.write(|db| Ok(db.execute("DELETE FROM unnamed WHERE key=?1", [key])? != 0))
    }
}
