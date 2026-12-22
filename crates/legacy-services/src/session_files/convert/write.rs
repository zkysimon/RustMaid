#[cfg(windows)]
#[path = "windows.rs"]
mod windows;

use std::{fs, io, path::Path};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, types::ToSqlOutput::Borrowed, Connection, OpenFlags, TransactionBehavior};

use super::{
    read::{from_file, open_readonly, telethon_record},
    Layout, Record,
};

const CHANNEL_MARK: i64 = -1_000_000_000_000;
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

// The pinned Telethon adds tmp_auth_key to sessions when it upgrades v7 to v8.
const TELETHON_SCHEMA: &str = "
    CREATE TABLE version (version INTEGER PRIMARY KEY);
    CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, server_address TEXT,
                           port INTEGER, auth_key BLOB, takeout_id INTEGER);
    CREATE TABLE entities (id INTEGER PRIMARY KEY, hash INTEGER NOT NULL,
                           username TEXT, phone INTEGER, name TEXT, date INTEGER);
    CREATE TABLE sent_files (md5_digest BLOB, file_size INTEGER, type INTEGER,
                             id INTEGER, hash INTEGER, PRIMARY KEY(md5_digest, file_size, type));
    CREATE TABLE update_state (id INTEGER PRIMARY KEY, pts INTEGER, qts INTEGER,
                               date INTEGER, seq INTEGER);";

fn entry(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_sidecars(path: &Path, existing_db: bool) -> io::Result<()> {
    for suffix in SIDECARS {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        if entry(Path::new(&sidecar))?.is_some_and(|meta| !existing_db || !meta.is_file()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Session destination has a SQLite sidecar",
            ));
        }
    }
    Ok(())
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Anchor relative paths and resolve directory links, but leave the leaf for
// lstat, SQLite NOFOLLOW and exclusive publication.
fn destination(path: &Path) -> io::Result<std::path::PathBuf> {
    match path.file_name() {
        Some(name) => Ok(parent(path).canonicalize()?.join(name)),
        None => path.canonicalize(),
    }
}

#[cfg(not(windows))]
fn private_directory(parent: &Path) -> io::Result<tempfile::TempDir> {
    let mut scratch = tempfile::Builder::new();
    scratch.prefix(".pagermaid-convert-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(fs::Permissions::from_mode(0o700));
    }
    scratch.tempdir_in(parent)
}

fn publish_new(dest: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if entry(dest)?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Session destination already exists",
        )
        .into());
    }
    check_sidecars(dest, false)?;

    // Keep the database and its temporary rollback journal together on the
    // destination filesystem. An error drops the whole staging directory.
    let directory = parent(dest);
    #[cfg(windows)]
    let (_scratch, staged) = windows::stage(directory)?;
    #[cfg(not(windows))]
    let (_scratch, staged) = {
        let scratch = private_directory(directory)?;
        let staged = tempfile::NamedTempFile::new_in(scratch.path())?;
        (scratch, staged)
    };
    build(staged.path())?;
    staged.as_file().sync_all()?;
    check_sidecars(dest, false)?;
    staged.persist_noclobber(dest).map_err(|err| err.error)?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

fn open_writer(path: &Path) -> Result<Connection> {
    // Neither branch needs CREATE. In particular a disappearing pre-existing
    // destination must never turn into a new empty database.
    let db = pagermaid_sqlite::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    Ok(db)
}

fn copy_telethon_cache(source: &Path, dest: &Connection, record: &Record) -> Result<()> {
    let reader = open_readonly(source)?;
    let current = telethon_record(&reader)?;
    ensure!(
        current.auth_key == record.auth_key
            && current.dc_id == record.dc_id
            && current.port == record.port
            && current.address()? == record.address()?,
        "The source authorization changed during migration"
    );

    let has_date: bool = reader.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name = ?)",
        ["entities", "date"],
        |r| r.get(0),
    )?;
    let mut entities = reader.prepare(if has_date {
        "SELECT id, hash, username, phone, coalesce(date, 0) FROM entities WHERE id != 0"
    } else {
        "SELECT id, hash, username, phone, 0 FROM entities WHERE id != 0"
    })?;
    let mut peer = dest.prepare(
        "INSERT INTO peers(id, access_hash, type, phone_number, last_update_on) VALUES (?, ?, ?, ?, ?)",
    )?;
    let mut alias = dest.prepare("INSERT INTO usernames(id, username) VALUES (?, ?)")?;
    let mut rows = entities.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let kind = if id > 0 {
            "user"
        } else if id < CHANNEL_MARK {
            "channel"
        } else {
            "group"
        };
        peer.execute(params![
            id,
            Borrowed(row.get_ref(1)?),
            kind,
            Borrowed(row.get_ref(3)?),
            Borrowed(row.get_ref(4)?)
        ])?;
        if let Some(username) = row.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()) {
            alias.execute(params![id, username])?;
        }
    }

    let has_states: bool = reader.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = ? AND name = ?)",
        ["table", "update_state"],
        |r| r.get(0),
    )?;
    if has_states {
        let mut states = reader.prepare("SELECT id, pts, qts, date, seq FROM update_state")?;
        let mut write = dest
            .prepare("INSERT INTO update_state(id, pts, qts, date, seq) VALUES (?, ?, ?, ?, ?)")?;
        let mut rows = states.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let marked = if id > 0 {
                CHANNEL_MARK
                    .checked_sub(id)
                    .context("Channel state ID is out of range")?
            } else {
                id
            };
            // Telethon may write a fractional timestamp. Preserve SQLite's
            // original value for every state field, including NULL.
            write.execute(params![
                marked,
                Borrowed(row.get_ref(1)?),
                Borrowed(row.get_ref(2)?),
                Borrowed(row.get_ref(3)?),
                Borrowed(row.get_ref(4)?)
            ])?;
        }
    }
    Ok(())
}

pub(super) fn pyrogram_file(
    dest: &Path,
    record: &Record,
    telethon_source: Option<&Path>,
    sdk_schema: &str,
) -> Result<()> {
    let dest = destination(dest)?;
    publish_new(&dest, |staged| {
        let mut db = open_writer(staged)?;
        let tx = db.transaction()?;
        tx.execute_batch(sdk_schema)?;
        tx.execute("INSERT INTO version(number) VALUES (?)", [7])?;
        tx.execute(
            "INSERT INTO sessions(dc_id, server_address, port, api_id, test_mode, auth_key, date, user_id, is_bot)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                record.dc_id, record.address()?, record.port, record.api_id, record.test_mode,
                record.auth_key, record.date, record.user_id, record.is_bot,
            ],
        )?;
        if record.imported || telethon_source.is_some() {
            tx.execute_batch("CREATE TABLE pagermaid_session_origin (profile TEXT PRIMARY KEY)")?;
            tx.execute(
                "INSERT INTO pagermaid_session_origin(profile) VALUES (?)",
                ["modify"],
            )?;
        }
        if let Some(path) = telethon_source {
            copy_telethon_cache(path, &tx, record)?;
        }
        tx.commit()?;
        drop(db);
        from_file(staged, Layout::Pyro)?;
        Ok(())
    })
}

// An existing database can have a wider mode than a new temporary file. Wait
// until all CREATEs succeed so a schema collision also preserves permissions.
// SQLite may already have opened a journal/WAL using the original mode.
#[cfg(unix)]
fn restrict_existing(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    for suffix in std::iter::once("").chain(SIDECARS) {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let Some(meta) = entry(Path::new(&name))? else {
            ensure!(!suffix.is_empty(), "Session destination disappeared");
            continue;
        };
        ensure!(meta.is_file(), "Expected a regular SQLite file");
        if meta.mode() & 0o077 != 0 {
            // chmod through a private hard link. Following a replaced
            // destination name could change a different file's mode, and
            // closing an extra database fd would release SQLite's POSIX locks.
            let scratch = private_directory(parent(path))?;
            let pinned = scratch.path().join("file");
            fs::hard_link(&name, &pinned)?;
            let check = pinned.symlink_metadata()?;
            ensure!(
                check.is_file() && check.dev() == meta.dev() && check.ino() == meta.ino(),
                "Session destination changed during conversion"
            );
            fs::set_permissions(&pinned, fs::Permissions::from_mode(meta.mode() & 0o600))?;
        }
    }
    Ok(())
}

pub(super) fn telethon_file(dest: &Path, record: &Record) -> Result<()> {
    let dest = destination(dest)?;
    let existing = entry(&dest)?;
    let write = |path: &Path| -> Result<()> {
        let mut db = open_writer(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(TELETHON_SCHEMA)?;
        let address = record.address()?;
        #[cfg(unix)]
        if existing.is_some() {
            restrict_existing(path)?;
        }
        tx.execute("INSERT INTO version(version) VALUES (?)", [7])?;
        tx.execute(
            "INSERT INTO sessions(dc_id, server_address, port, auth_key) VALUES (?, ?, ?, ?)",
            params![record.dc_id, address, record.port, record.auth_key],
        )?;
        if let Some(owner) = record.user_id.filter(|id| *id != 0) {
            tx.execute(
                "INSERT INTO entities(id, hash) VALUES (?, ?)",
                params![0, owner],
            )?;
        }
        tx.commit()?;
        Ok(())
    };
    match existing {
        Some(ref meta) if meta.is_file() => {
            check_sidecars(&dest, true)?;
            write(&dest)
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Expected a regular session destination",
        )
        .into()),
        None => publish_new(&dest, write),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::prelude::*;

    pub(super) fn record() -> Record {
        Record {
            dc_id: 2,
            api_id: Some(123),
            test_mode: None,
            auth_key: vec![0x51; 256],
            date: 12345,
            user_id: Some(4_500_000_001),
            is_bot: None,
            server_address_str: "2001:db8::42".into(),
            port: 8443,
            imported: true,
        }
    }

    fn assert_occupied(result: Result<()>) {
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>().unwrap().kind(),
            io::ErrorKind::AlreadyExists,
        );
    }

    #[test]
    fn sqlite_destinations_are_exclusive_and_sidecars_survive() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let dest = scratch.path().join("export.session");
        let record = record();

        for suffix in SIDECARS {
            let path = scratch.path().join(format!("export.session{suffix}"));
            fs::write(&path, b"orphan")?;
            assert_occupied(pyrogram_file(&dest, &record, None, ""));
            assert_occupied(telethon_file(&dest, &record));
            assert!(!dest.exists());
            assert_eq!(fs::read(&path)?, b"orphan");
            fs::remove_file(path)?;
        }

        let mut invalid = record;
        invalid.dc_id = 0;
        invalid.server_address_str.clear();
        assert!(telethon_file(&dest, &invalid).is_err());
        assert_eq!(fs::read_dir(scratch.path())?.count(), 0);

        // Competing creation after the initial existence check.
        assert_occupied(publish_new(&dest, |_| {
            fs::write(&dest, b"winner")?;
            Ok(())
        }));
        assert_occupied(pyrogram_file(&dest, &invalid, None, ""));
        assert_eq!(fs::read(&dest)?, b"winner");
        assert_eq!(fs::read_dir(scratch.path())?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_remain_unmodified() -> Result<()> {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir()?;
        let dest = scratch.path().join("export.session");
        let missing = scratch.path().join("absent");
        let record = record();
        for link in [&dest, &scratch.path().join("export.session-wal")] {
            symlink(&missing, link)?;
            assert_occupied(pyrogram_file(&dest, &record, None, ""));
            assert_occupied(telethon_file(&dest, &record));
            assert_eq!(fs::read_link(link)?, missing);
            assert!(!missing.exists());
            fs::remove_file(link)?;
        }
        Ok(())
    }

    #[test]
    fn telethon_existing_files_initialize_transactionally() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let blank = scratch.path().join("blank.session");
        let record = record();
        fs::write(&blank, [])?;
        telethon_file(&blank, &record)?;
        let db = open_readonly(&blank)?;
        assert_eq!(
            db.query_row("SELECT version FROM version", [], |r| r.get::<_, i64>(0))?,
            7
        );
        let saved = telethon_record(&db)?;
        assert!(saved.auth_key == record.auth_key);
        assert_eq!(saved.user_id, record.user_id);
        assert_eq!(saved.address()?, record.address()?);
        assert_eq!(saved.port, record.port);

        let other = scratch.path().join("unrelated.sqlite");
        let active = pagermaid_sqlite::open(&other)?;
        active.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")?;
        active.execute("CREATE TABLE other(v TEXT)", [])?;
        active.execute("INSERT INTO other(v) VALUES (?)", ["keep"])?;
        assert!(scratch.path().join("unrelated.sqlite-wal").is_file());
        telethon_file(&other, &record)?;
        let db = open_readonly(&other)?;
        assert_eq!(
            db.query_row("SELECT v FROM other", [], |r| r.get::<_, String>(0))?,
            "keep"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in [
                "unrelated.sqlite",
                "unrelated.sqlite-wal",
                "unrelated.sqlite-shm",
            ] {
                assert_eq!(
                    fs::metadata(scratch.path().join(name))?
                        .permissions()
                        .mode()
                        & 0o077,
                    0
                );
            }
        }

        let collision = scratch.path().join("collision.sqlite");
        pagermaid_sqlite::open(&collision)?
            .execute("CREATE TABLE update_state(keep INTEGER)", [])?;
        let before = fs::read(&collision)?;
        let permissions = fs::metadata(&collision)?.permissions();
        assert!(telethon_file(&collision, &record).is_err());
        assert!(fs::read(&collision)? == before);
        assert_eq!(fs::metadata(&collision)?.permissions(), permissions);
        Ok(())
    }

    #[test]
    fn migration_uses_the_pinned_schema_and_telethon_can_upgrade_v7() {
        crate::run_embedded_test(|py| {
            let schema: String = py
                .import("pyrogram.storage.sqlite_storage")?
                .getattr("SCHEMA")?
                .extract()?;
            let scratch = tempfile::tempdir()?;
            let source = scratch.path().join("telethon.session");
            let record = record();
            telethon_file(&source, &record).unwrap();
            let session = py
                .import("telethon.sessions")?
                .call_method1("SQLiteSession", (source.to_str().unwrap(),))?;
            session.call_method0("close")?;
            exercise_cache(scratch.path(), &source, &schema).unwrap();

            let workdir = py
                .import("pathlib")?
                .call_method1("Path", (scratch.path(),))?;
            let storage = py
                .import("pyrogram.storage")?
                .call_method1("SQLiteStorage", ("converted", workdir))?;
            let run = py.import("asyncio")?.getattr("run")?;
            run.call1((storage.call_method0("open")?,))?;
            let peer =
                run.call1((storage.call_method1("get_peer_by_id", (CHANNEL_MARK - 17,))?,))?;
            assert_eq!(peer.getattr("channel_id")?.extract::<i64>()?, 17);
            assert_eq!(
                run.call1((storage.call_method0("date")?,))?
                    .extract::<i64>()?,
                12345
            );
            run.call1((storage.call_method0("close")?,))?;
            Ok(())
        });
    }

    fn exercise_cache(directory: &Path, source: &Path, schema: &str) -> Result<()> {
        let db = open_writer(source)?;
        assert_eq!(
            db.query_row("SELECT version FROM version", [], |r| r.get::<_, i64>(0))?,
            8
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")?;
        for (id, name, phone, date) in [
            (11, "u'ser", Some(123456_i64), Some(111)),
            (CHANNEL_MARK, "", None, None),
            (CHANNEL_MARK - 17, "channel", None, Some(333)),
        ] {
            db.execute(
                "INSERT INTO entities(id, hash, username, phone, date) VALUES (?, ?, ?, ?, ?)",
                params![id, -55, name, phone, date],
            )?;
        }
        for id in [0, 17, -37] {
            db.execute(
                "INSERT INTO update_state(id, pts, qts, date, seq) VALUES (?, ?, ?, ?, ?)",
                params![id, 5, Option::<i64>::None, 17.5, 2],
            )?;
        }
        let mut record = telethon_record(&db)?;
        record.date = 12345;
        let before = fs::read(source)?;
        let wal = directory.join("telethon.session-wal");
        let wal_before = fs::read(&wal)?;
        let dest = directory.join("converted.session");
        pyrogram_file(&dest, &record, Some(source), schema)?;
        assert!(fs::read(source)? == before && fs::read(&wal)? == wal_before);
        drop(db);
        let output = from_file(&dest, Layout::Pyro)?;
        assert!(output.auth_key == record.auth_key && output.imported);
        assert_eq!(
            (output.api_id, output.test_mode, output.is_bot),
            (None, None, None)
        );
        assert_eq!((output.user_id, output.date), (record.user_id, 12345));
        assert_eq!(
            (output.address()?, output.port),
            (record.address()?, record.port)
        );

        let db = open_readonly(&dest)?;
        let mut query = db.prepare("SELECT id, type, phone_number, last_update_on FROM peers WHERE access_hash = ? ORDER BY id")?;
        let peers: Vec<(i64, String, Option<String>, i64)> = query
            .query_map([-55], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        drop(query);
        assert_eq!(
            peers,
            [
                (CHANNEL_MARK - 17, "channel".into(), None, 333),
                (CHANNEL_MARK, "group".into(), None, 0),
                (11, "user".into(), Some("123456".into()), 111),
            ]
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM peers", [], |r| r.get::<_, i64>(0))?,
            3
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM usernames", [], |r| r.get::<_, i64>(0))?,
            2
        );
        assert_eq!(
            db.query_row("SELECT username FROM usernames WHERE id = ?", [11], |r| {
                r.get::<_, String>(0)
            })?,
            "u'ser"
        );
        let states = db.prepare("SELECT id FROM update_state WHERE pts = ? AND qts IS NULL AND date = ? AND seq = ? ORDER BY id")?
            .query_map(params![5, 17.5, 2], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(states, [CHANNEL_MARK - 17, -37, 0]);
        drop(db);

        // Historical schemas omitted the entity date and update_state table.
        let db = open_writer(source)?;
        db.execute_batch("ALTER TABLE entities DROP COLUMN date; DROP TABLE update_state")?;
        db.execute("UPDATE version SET version = ?", [3])?;
        drop(db);
        let old = directory.join("historical.session");
        pyrogram_file(&old, &record, Some(source), schema)?;
        let db = open_readonly(&old)?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM peers WHERE last_update_on = ?",
                [0],
                |r| r.get::<_, i64>(0)
            )?,
            3
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM update_state", [], |r| r
                .get::<_, i64>(0))?,
            0
        );

        let reexport = directory.join("imported-without-source.session");
        record.user_id = None;
        pyrogram_file(&reexport, &record, None, schema)?;
        let restored = from_file(&reexport, Layout::Pyro)?;
        assert!(restored.imported && restored.user_id.is_none() && restored.is_bot.is_none());

        let failed = directory.join("failed-exports");
        fs::create_dir(&failed)?;
        let refused = failed.join("refused.session");
        for (dc, address, port, key) in [
            (
                3,
                record.address()?,
                record.port,
                record.auth_key.as_slice(),
            ),
            (2, "2001:db8::99", record.port, record.auth_key.as_slice()),
            (2, record.address()?, 80, record.auth_key.as_slice()),
            (2, record.address()?, record.port, &[0x63; 256][..]),
        ] {
            open_writer(source)?.execute(
                "UPDATE sessions SET dc_id = ?, server_address = ?, port = ?, auth_key = ?",
                params![dc, address, port, key],
            )?;
            let err = pyrogram_file(&refused, &record, Some(source), schema).unwrap_err();
            assert_eq!(
                err.to_string(),
                "The source authorization changed during migration"
            );
            assert!(!refused.exists());
        }
        record.api_id = Some(-1);
        assert!(pyrogram_file(&refused, &record, None, schema).is_err());
        assert_eq!(fs::read_dir(failed)?.count(), 0);
        Ok(())
    }
}
