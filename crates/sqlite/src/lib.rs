//! The Telegram session uses libsql and the synchronous stores use rusqlite.
//! Both link the same SQLite. libsql must configure serialized mode before
//! the first connection from either API initializes SQLite process-wide.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};

pub fn initialize() -> Result<()> {
    // The synchronous constructor calls libsql's own guarded initialization.
    // A file-backed Builder defers this step until connect. This does not
    // require a Tokio runtime and does not leave a database or connection open.
    #[allow(deprecated)]
    let database = libsql::Database::open_in_memory()
        .context("initialize shared SQLite in serialized mode")?;
    drop(database);
    Ok(())
}

pub fn open(path: impl AsRef<Path>) -> Result<Connection> {
    initialize()?;
    Ok(Connection::open(path)?)
}

pub fn open_with_flags(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Connection> {
    initialize()?;
    Ok(Connection::open_with_flags(path, flags)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sync_store_and_account_database_can_open_in_either_order() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().join("instance.sqlite");
        let sync = open(&path)?;
        sync.execute_batch("CREATE TABLE probe (v INTEGER); INSERT INTO probe VALUES (7)")?;
        let db = libsql::Builder::new_local(&path).build().await?;
        let conn = db.connect()?;
        let mut rows = conn.query("SELECT v FROM probe", ()).await?;
        assert_eq!(rows.next().await?.unwrap().get::<i64>(0)?, 7);
        drop(rows);
        conn.execute("INSERT INTO probe VALUES (11)", ()).await?;
        let backup_reader = open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(
            backup_reader.query_row("SELECT sum(v) FROM probe", [], |r| r.get::<_, i64>(0))?,
            18
        );
        Ok(())
    }
}
