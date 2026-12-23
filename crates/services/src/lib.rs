//! Instance services used by both the live account and replay entry points.
//!
//! Open the instance's **data directory** once with [`Services::open`]. Register
//! [`builtin_registrations`] with the router alongside the plugin registrations.
//! [`Services::router_config`] reads one consistent routing configuration.
//! [`Services::handle`] is also usable without a host router. All I/O is
//! synchronous. Async servers can move a clone into a blocking worker.

mod clock;
mod commands;
mod config;
pub mod diagnostics;
mod files;
pub mod i18n;
mod legacy;
mod mirrors;
mod permissions;
mod plugin;
pub mod restart;
pub mod update_receipt;
mod storage;
mod sysinfo;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, TransactionBehavior};

pub use commands::{
    builtin_registrations, command_example_prefix, localized_builtin_registrations, StatusSnapshot,
    SudoReplyRequired,
};
pub use pagermaid_router::Registration;
pub use permissions::{
    eligible_message as accepts_builtin_event, permission_for, CommandRules, RuleQuery,
};
pub use storage::{now_ms, Timer};

/// Monotonic origin for chat status. The native host initializes this on entry
/// to main; standalone services initialize it on their first open.
pub static PROCESS_STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

struct Database {
    connection: Connection,
    files: mirrors::Monitor,
}

struct Inner {
    db: Mutex<Database>,
    dir: PathBuf,
    config: Mutex<config::ConfigFile>,
    routing: Mutex<Option<permissions::RoutingSnapshot>>,
}

#[derive(Clone)]
pub struct Services(Arc<Inner>);

/// A configuration or command validation error safe to show to its caller.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InvalidInput(String);

fn invalid(message: impl Into<String>) -> anyhow::Error {
    InvalidInput(message.into()).into()
}

impl Services {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        LazyLock::force(&PROCESS_STARTED);
        let dir = data_dir.as_ref();
        std::fs::create_dir_all(dir).context("create RustMaid data directory")?;
        let dir = dir
            .canonicalize()
            .context("resolve RustMaid data directory")?;
        let config = config::ConfigFile::load(&dir)?;
        let mut db =
            pagermaid_sqlite::open(dir.join("data.sqlite")).context("open data/data.sqlite")?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")?;
        legacy::migrate(&mut db, &dir)?;
        let mut files = mirrors::Monitor::default();
        files.reconcile(&mut db, &dir, true)?;
        Ok(Self(Arc::new(Inner {
            db: Mutex::new(Database {
                connection: db,
                files,
            }),
            config: Mutex::new(config),
            dir,
            routing: Mutex::new(None),
        })))
    }

    /// Ordinary SQLite operations pass None. Routing can check file metadata
    /// for passive packets or compare complete file contents for commands.
    fn transaction<T>(
        &self,
        behavior: TransactionBehavior,
        check_mirrors: Option<bool>,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let mut db = self
            .0
            .db
            .lock()
            .map_err(|_| anyhow!("service database lock poisoned"))?;
        let Database { connection, files } = &mut *db;
        if let Some(strict) = check_mirrors {
            files.reconcile(connection, &self.0.dir, strict)?;
        }
        let writing = matches!(behavior, TransactionBehavior::Immediate);
        let tx = connection.transaction_with_behavior(behavior)?;
        let result = f(&tx)?;
        tx.commit()?;
        if writing && check_mirrors.is_some() {
            files.reconcile(connection, &self.0.dir, false)?;
        }
        Ok(result)
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transaction(TransactionBehavior::Deferred, None, f)
    }

    fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transaction(TransactionBehavior::Immediate, None, f)
    }

    /// Alias and Casbin mutations must import external edits before applying a
    /// change and publish the compatibility file after the SQLite commit.
    fn write_mirrored<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transaction(TransactionBehavior::Immediate, Some(true), f)
    }
}
