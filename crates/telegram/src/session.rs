use std::{io, path::Path};

use grammers_session::storages::SqliteSession;
use libsql::{Builder, OpenFlags};

use crate::{Result, TransportError};

/// SqliteSession initializes tables in any database with user_version = 0,
/// including old SDK session databases. Check existing files read-only first.
pub(crate) async fn open_session(path: &Path) -> Result<SqliteSession> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut create = tokio::fs::OpenOptions::new();
    create.write(true).create_new(true);
    #[cfg(unix)]
    create.mode(0o600);

    match create.open(path).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if tokio::fs::metadata(path).await?.len() != 0 {
                let db = Builder::new_local(path)
                    .flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .build()
                    .await?;
                let conn = db.connect()?;
                let mut stmt = conn
                    .prepare(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN
                     ('dc_home', 'dc_option', 'peer_info', 'update_state', 'channel_state')",
                    )
                    .await?;
                let row = stmt.query_row(()).await?;
                if row.get::<i32>(0)? != 5 {
                    return Err(TransportError::Invalid(
                        "This is not a grammers SQLite session. Select a separate session path for a new login",
                    ));
                }
            }
        }
        Err(error) => return Err(error.into()),
    }
    SqliteSession::open(path)
        .await
        .map_err(|e| TransportError::Session(Box::new(e)))
}

/// Retain an empty native database so a subsequent launch cannot reimport a logged-out
/// legacy session. SQLite commits the home DC, authorizations, peers and cursors together.
pub(crate) async fn clear_session(path: &Path) -> Result<()> {
    let db = Builder::new_local(path)
        .flags(OpenFlags::SQLITE_OPEN_READ_WRITE)
        .build()
        .await?;
    let conn = db.connect()?;
    let transaction = conn.transaction().await?;
    for statement in [
        "DELETE FROM dc_home",
        "DELETE FROM dc_option",
        "DELETE FROM peer_info",
        "DELETE FROM update_state",
        "DELETE FROM channel_state",
    ] {
        transaction.execute(statement, ()).await?;
    }
    transaction.commit().await?;
    Ok(())
}
