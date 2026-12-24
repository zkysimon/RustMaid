use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use rusqlite::{
    backup::{Backup, StepResult},
    OpenFlags,
};

use crate::{archive::Tree, paths};

const HEADER: &[u8] = b"SQLite format 3\0";
pub(crate) const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

pub(crate) fn managed(name: &str) -> bool {
    matches!(
        paths::identity(name).as_str(),
        "DATA/DATA.SQLITE"
            | "DATA/PAGERMAID.SESSION"
            | "DATA/PAGERMAID_PYROGRAM.SESSION"
            | "DATA/PAGERMAID_TELETHON.SESSION"
            | "DATA/PAGERMAID_UNIFIED.SESSION"
            | "DATA/PAGERMAID-RUST.SESSION"
    )
}

pub(crate) fn database(path: &Path) -> Result<bool> {
    let mut prefix = Vec::with_capacity(HEADER.len());
    File::open(path)?
        .take(HEADER.len() as u64)
        .read_to_end(&mut prefix)?;
    Ok(prefix == HEADER)
}

pub(crate) fn sidecar_of(name: &str) -> Option<(&str, &'static str)> {
    let (base, suffix) = name.rsplit_once('-')?;
    SIDECARS
        .into_iter()
        .find(|s| s[1..].eq_ignore_ascii_case(suffix))
        .map(|s| (base, s))
}

fn snapshot(source: &Path, output: &Path) -> Result<()> {
    let reader = pagermaid_sqlite::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    reader.busy_timeout(Duration::from_secs(5))?;
    reader.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    paths::private_file(output)?;
    let mut dest = pagermaid_sqlite::open_with_flags(output, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    dest.execute_batch("PRAGMA trusted_schema=OFF;")?;
    {
        // One SQLite read transaction supplies all committed pages, including
        // those in the WAL. BUSY/LOCKED fails without publishing an archive.
        let backup = Backup::new(&reader, &mut dest)?;
        ensure!(
            matches!(backup.step(-1)?, StepResult::Done),
            "database is busy"
        );
    }
    let mode: String = dest.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    ensure!(
        mode.eq_ignore_ascii_case("delete"),
        "snapshot is not standalone"
    );
    let check: String = dest.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(check == "ok", "SQLite snapshot failed integrity check");
    Ok(())
}

#[derive(Default)]
pub(crate) struct Images {
    pub(crate) snapshots: BTreeMap<String, PathBuf>,
    pub(crate) remove: BTreeSet<String>,
}

/// Only on a private copy, before the first SQLite reader (including session
/// conversion) opens it. Rebuild the transient index from the copied WAL.
pub(crate) fn clean_staged(
    resolve: impl Fn(&str) -> Result<PathBuf>,
    tree: &Tree,
    name: &str,
) -> Result<()> {
    for suffix in ["-shm", "-journal"] {
        let sidecar = format!("{name}{suffix}");
        if tree.files.contains_key(&sidecar) {
            let path = resolve(&sidecar)?;
            if suffix == "-journal" {
                // A hot rollback journal can name a master journal
                // elsewhere on disk. Leave recovery to its source.
                let mut first = [0];
                let n = File::open(&path)?.read(&mut first)?;
                ensure!(
                    n == 0 || first == [0],
                    "archived hot rollback journal for {name:?}"
                );
            }
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// On restore the source tree is private. SQLite rebuilds SHM from the
/// archived WAL; only the resulting standalone main file goes into service.
pub(crate) fn prepare(
    source: &Path,
    tree: &mut Tree,
    scratch: &Path,
    live: Option<&Path>,
) -> Result<Images> {
    prepare_from(|name| Ok(source.join(name)), tree, scratch, live)
}

pub(crate) fn prepare_from(
    resolve: impl Fn(&str) -> Result<PathBuf>,
    tree: &mut Tree,
    scratch: &Path,
    live: Option<&Path>,
) -> Result<Images> {
    let mut databases = BTreeSet::new();
    let mut result = Images::default();
    for name in tree
        .files
        .keys()
        .filter(|n| tree.scope == paths::Scope::Assets || n.as_str() != "config.yml")
    {
        let is_database = database(&resolve(name)?)
            .with_context(|| format!("inspect database header {name:?}"))?;
        ensure!(
            is_database || !managed(name),
            "invalid managed database: {name:?}"
        );
        if is_database {
            databases.insert(name.clone());
        } else if let Some(root) = live {
            // A plugin can change an arbitrary file from SQLite to an opaque
            // format. Retire the outgoing database's sidecars in that case too.
            if paths::inspect(root, name)?.is_some_and(|m| m.is_file())
                && database(&root.join(name))?
            {
                for suffix in SIDECARS {
                    let sidecar = format!("{name}{suffix}");
                    if !tree.files.contains_key(&sidecar) && !tree.dirs.contains(&sidecar) {
                        result.remove.insert(sidecar);
                    }
                }
            }
        }
    }
    for name in tree.dirs.iter().chain(tree.files.keys()) {
        ensure!(
            !managed(name) || databases.contains(name),
            "expected a regular database: {name:?}"
        );
        let Some((main, suffix)) = sidecar_of(name) else {
            continue;
        };
        if tree.scope.validate(main, false).is_err() || paths::live_file(main) {
            continue;
        }
        tree.check_spelling(main)?;
        if databases.contains(main) {
            if live.is_none() {
                let mut expected = resolve(main)?.into_os_string();
                expected.push(suffix);
                ensure!(
                    resolve(name)? == Path::new(&expected),
                    "SQLite companion belongs to another source"
                );
            }
            ensure!(
                name.ends_with(suffix)
                    && tree.files.contains_key(name)
                    && !databases.contains(name),
                "invalid SQLite sidecar: {name:?}"
            );
        } else {
            ensure!(!managed(main), "orphaned managed SQLite sidecar: {name:?}");
            if let Some(root) = live.filter(|_| !tree.files.contains_key(main)) {
                if paths::inspect(root, main)?.is_some_and(|meta| meta.is_file()) {
                    ensure!(
                        !database(&root.join(main))?,
                        "SQLite sidecar supplied without its database: {name:?}"
                    );
                }
            }
        }
    }

    for (index, name) in databases.into_iter().enumerate() {
        if live.is_some() {
            clean_staged(&resolve, tree, &name)?;
        } else {
            // An explicitly selected main file still reads its adjacent WAL.
            // Validate companions even when they weren't requested as members.
            let main = resolve(&name)?;
            if tree.scope == paths::Scope::Assets {
                paths::require_single_link(&main)?;
            }
            for suffix in SIDECARS {
                let mut sidecar = main.as_os_str().to_owned();
                sidecar.push(suffix);
                let path = Path::new(&sidecar);
                if let Some(meta) = paths::metadata(path)? {
                    ensure!(meta.is_file(), "invalid SQLite companion: {name:?}");
                    if tree.scope == paths::Scope::Assets {
                        paths::require_single_link(path)?;
                    }
                }
            }
        }
        let destination = scratch.join(index.to_string());
        snapshot(&resolve(&name)?, &destination)
            .with_context(|| format!("snapshot database {name:?}"))?;
        for suffix in SIDECARS {
            let sidecar = format!("{name}{suffix}");
            tree.files.remove(&sidecar);
            result.remove.insert(sidecar);
        }
        result.snapshots.insert(name, destination);
    }
    Ok(result)
}
