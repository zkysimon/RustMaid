use std::{
    net::{IpAddr, Ipv6Addr},
    path::Path,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{types::ValueRef, Connection, OpenFlags, Row};

use super::{default_address, Layout, Record};

const CARDINALITY: &str = "Expected exactly one session and schema version";
const SCHEMA: &str = "Unrecognized or ambiguous SQLite session schema";
const VERSION: &str = "Unsupported SQLite session version";
const ENDPOINT: &str = "Invalid session endpoint";

fn invalid_sqlite(_: rusqlite::Error) -> anyhow::Error {
    // SQLite diagnostics can quote data from an untrusted schema.
    anyhow!("Invalid SQLite session file")
}

pub(super) fn open_readonly(path: &Path) -> Result<Connection> {
    ensure!(path.is_file(), "Expected a regular SQLite session file");
    let path = path
        .canonicalize()
        .map_err(|_| anyhow!("Cannot open SQLite session file"))?;
    let db = pagermaid_sqlite::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| anyhow!("Cannot open SQLite session file"))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")
        .map_err(invalid_sqlite)?;
    Ok(db)
}

fn at_most_one<T>(
    db: &Connection,
    sql: &str,
    duplicate: &'static str,
    decode: impl FnOnce(&Row<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut stmt = db.prepare(sql).map_err(invalid_sqlite)?;
    let mut rows = stmt.query([]).map_err(invalid_sqlite)?;
    let item = rows.next().map_err(invalid_sqlite)?.map(decode);
    ensure!(rows.next().map_err(invalid_sqlite)?.is_none(), duplicate);
    item.transpose()
}

fn one<T>(db: &Connection, sql: &str, decode: impl FnOnce(&Row<'_>) -> Result<T>) -> Result<T> {
    at_most_one(db, sql, CARDINALITY, decode)?.context(CARDINALITY)
}

fn layout(db: &Connection) -> Result<(Layout, i64)> {
    let version_table: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='version')",
            [],
            |row| row.get(0),
        )
        .map_err(invalid_sqlite)?;
    ensure!(version_table, SCHEMA);
    let (layout, maximum) = at_most_one(
        db,
        "PRAGMA table_info(version)",
        SCHEMA,
        |row| match field(row, "name")? {
            ValueRef::Text(b"number") => Ok((Layout::Pyro, 7)),
            ValueRef::Text(b"version") => Ok((Layout::Modify, 8)),
            _ => bail!(SCHEMA),
        },
    )?
    .context(SCHEMA)?;
    let version = one(db, "SELECT * FROM version LIMIT 2", |row| {
        row.get::<_, i64>(0).map_err(|_| anyhow!(VERSION))
    })?;
    ensure!((1..=maximum).contains(&version), VERSION);
    Ok((layout, version))
}

pub(super) fn detect(path: &Path) -> Option<Layout> {
    let db = open_readonly(path).ok()?;
    Some(layout(&db).ok()?.0)
}

fn field<'r>(row: &'r Row<'_>, name: &str) -> Result<ValueRef<'r>> {
    row.get_ref(name).map_err(invalid_sqlite)
}

fn auth_fields(row: &Row<'_>) -> Result<(i64, Vec<u8>)> {
    let dc_id = field(row, "dc_id")?
        .as_i64()
        .ok()
        .filter(|id| (1..=255).contains(id))
        .context("Invalid session data center")?;
    let key = field(row, "auth_key")?
        .as_blob()
        .ok()
        .filter(|key| key.len() == 256 && key.iter().any(|&byte| byte != 0))
        .context("Missing or invalid session authorization")?;
    Ok((dc_id, key.to_vec()))
}

fn endpoint(row: &Row<'_>) -> Result<(String, i64)> {
    let port = field(row, "port")?
        .as_i64()
        .ok()
        .filter(|port| (1..=65535).contains(port))
        .context(ENDPOINT)?;
    let text = field(row, "server_address")?
        .as_str()
        .ok()
        .context(ENDPOINT)?;
    let address = if let Some((ip, scope)) = text.split_once('%') {
        // Python's ipaddress accepts a nonempty scope on an IPv6 address.
        ensure!(!scope.is_empty() && !scope.contains(['%', '/']), ENDPOINT);
        let ip = ip.parse::<Ipv6Addr>().ok().context(ENDPOINT)?;
        format!("{ip}%{scope}")
    } else {
        text.parse::<IpAddr>().ok().context(ENDPOINT)?.to_string()
    };
    Ok((address, port))
}

fn known_endpoint(address: &str) -> Option<(i64, bool)> {
    match address {
        "2001:b28:f23d:f001::e" => Some((1, true)),
        "2001:67c:4e8:f002::e" => Some((2, true)),
        "2001:b28:f23d:f003::e" => Some((3, true)),
        "2001:67c:4e8:f002::a" => Some((2, false)),
        _ => {
            for dc in [1, 2, 3, 4, 5, 121, 203] {
                for test in [true, false] {
                    if default_address(dc, test) == Some(address) {
                        return Some((dc, test));
                    }
                }
            }
            None
        }
    }
}

pub(super) fn telethon_record(db: &Connection) -> Result<Record> {
    let (dc_id, auth_key, mut address, port) = one(
        db,
        "SELECT dc_id, server_address, port, auth_key FROM sessions LIMIT 2",
        |row| {
            let (dc_id, key) = auth_fields(row)?;
            let (address, port) = endpoint(row)?;
            Ok((dc_id, key, address, port))
        },
    )?;
    // Only Telethon's entity zero identifies the owner. The rest are peers.
    let user_id = at_most_one(
        db,
        "SELECT hash FROM entities WHERE id=0 LIMIT 2",
        "Ambiguous Telethon account ID",
        |row| {
            let id: Option<i64> = row
                .get(0)
                .map_err(|_| anyhow!("Invalid cached session account ID"))?;
            ensure!(
                id.is_none_or(|id| id > 0),
                "Invalid cached session account ID"
            );
            Ok(id)
        },
    )?
    .flatten();

    // DC 121 is ambiguous even at a known address. Both networks use ports 80 and 443.
    let mut test_mode = None;
    if dc_id != 121 {
        if let Some((known_dc, test)) = known_endpoint(&address) {
            ensure!(
                dc_id == known_dc,
                "Session data center disagrees with its endpoint"
            );
            test_mode = Some(test);
            if default_address(dc_id, test) == Some(address.as_str()) {
                address.clear();
            }
        }
    }
    Ok(Record {
        dc_id,
        api_id: None,
        test_mode,
        auth_key,
        date: 0,
        user_id,
        is_bot: None,
        server_address_str: address,
        port,
        imported: true,
    })
}

fn pyro_flag(value: ValueRef<'_>, imported: bool) -> Result<Option<bool>> {
    // The historical membership test accepts SQLite REAL 0.0 and 1.0 as well.
    match value {
        ValueRef::Integer(0) | ValueRef::Real(0.0) => Ok(Some(false)),
        ValueRef::Integer(1) | ValueRef::Real(1.0) => Ok(Some(true)),
        ValueRef::Null if imported => Ok(None),
        _ => bail!("Invalid Pyrogram session flags"),
    }
}

fn pyro_record(db: &Connection, version: i64) -> Result<Record> {
    let imported: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='pagermaid_session_origin')",
        [], |row| row.get(0)
    ).map_err(invalid_sqlite)?;
    if imported {
        let valid = one(
            db,
            "SELECT profile FROM pagermaid_session_origin LIMIT 2",
            |row| Ok(row.get_ref(0).map_err(invalid_sqlite)? == ValueRef::Text(b"modify")),
        )?;
        ensure!(valid, "Invalid session origin");
    }
    db.execute_batch(
        "SELECT id, access_hash, type, phone_number, last_update_on FROM peers LIMIT 0",
    )
    .map_err(invalid_sqlite)?;
    if version >= 4 {
        db.execute_batch("SELECT id, username FROM usernames LIMIT 0")
            .map_err(invalid_sqlite)?;
    }
    if version >= 5 {
        db.execute_batch("SELECT id, pts, qts, date, seq FROM update_state LIMIT 0")
            .map_err(invalid_sqlite)?;
    }
    one(db, "SELECT * FROM sessions LIMIT 2", |row| {
        let (dc_id, auth_key) = auth_fields(row)?;
        let user_id = field(row, "user_id")?
            .as_i64_or_null()
            .ok()
            .context("Missing or invalid Pyrogram account ID")?;
        ensure!(
            user_id.map_or(imported, |id| id > 0),
            "Missing or invalid Pyrogram account ID"
        );
        let test_mode = pyro_flag(field(row, "test_mode")?, imported)?;
        let is_bot = pyro_flag(field(row, "is_bot")?, imported)?;
        let api_id = if version >= 3 {
            let id = field(row, "api_id")?
                .as_i64_or_null()
                .ok()
                .context("Invalid Pyrogram API ID")?;
            ensure!(
                id.is_none_or(|id| (0..=0x7fff_ffff).contains(&id)),
                "Invalid Pyrogram API ID"
            );
            id
        } else {
            None
        };
        let date = field(row, "date")?
            .as_i64()
            .ok()
            .context("Invalid Pyrogram session date")?;
        let (server_address_str, port) = if version >= 7 {
            endpoint(row)?
        } else {
            let test = test_mode.unwrap_or(false);
            ensure!(
                default_address(dc_id, test).is_some(),
                "No endpoint for this historical session data center"
            );
            (String::new(), if test { 80 } else { 443 })
        };
        Ok(Record {
            dc_id,
            api_id,
            test_mode,
            auth_key,
            date,
            user_id,
            is_bot,
            server_address_str,
            port,
            imported,
        })
    })
}

pub(super) fn from_file(path: &Path, expected: Layout) -> Result<Record> {
    let db = open_readonly(path)?;
    let (layout, version) = layout(&db)?;
    let record = match layout {
        Layout::Pyro => pyro_record(&db, version)?,
        Layout::Modify => telethon_record(&db)?,
    };
    if layout != expected {
        match expected {
            Layout::Pyro => bail!("Expected a Pyrogram session"),
            Layout::Modify => bail!("Expected a Telethon session"),
        }
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::PathBuf;
    use tempfile::{tempdir, TempDir};

    const KEY: [u8; 256] = [0x42; 256];
    const OWNER: i64 = 5_000_000_007;

    fn fixture() -> Result<(TempDir, PathBuf, Connection)> {
        let dir = tempdir()?;
        let path = dir.path().join("local #1.session");
        let db = pagermaid_sqlite::open(&path)?;
        Ok((dir, path, db))
    }

    fn pyro(db: &Connection, version: i64) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE version(number);
             CREATE TABLE sessions(dc_id, test_mode, auth_key, date, user_id, is_bot);
             CREATE TABLE peers(id, access_hash, type, phone_number, last_update_on);",
        )?;
        db.execute("INSERT INTO version VALUES (?)", [version])?;
        db.execute(
            "INSERT INTO sessions VALUES (2, ?, ?, -123, ?, 0)",
            params![version % 2, KEY.as_slice(), OWNER],
        )?;
        if version >= 3 {
            db.execute_batch(
                "ALTER TABLE sessions ADD COLUMN api_id; UPDATE sessions SET api_id=12345",
            )?;
        }
        if version >= 4 {
            db.execute_batch("CREATE TABLE usernames(id, username)")?;
        }
        if version >= 5 {
            db.execute_batch("CREATE TABLE update_state(id, pts, qts, date, seq)")?;
        }
        if version >= 7 {
            db.execute_batch(
                "ALTER TABLE sessions ADD COLUMN server_address;
                 ALTER TABLE sessions ADD COLUMN port;
                 UPDATE sessions SET server_address='2001:0DB8::42', port=8443",
            )?;
        }
        Ok(())
    }

    fn modify(db: &Connection) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE version(version);
             INSERT INTO version VALUES (1);
             CREATE TABLE sessions(dc_id, server_address, port, auth_key);
             CREATE TABLE entities(id, hash);
             INSERT INTO entities VALUES (71, 19);",
        )?;
        db.execute(
            "INSERT INTO sessions VALUES (2, '149.154.167.51', 80, ?)",
            [KEY.as_slice()],
        )?;
        Ok(())
    }

    #[test]
    fn detection_checks_only_the_single_typed_version() -> Result<()> {
        let (dir, path, db) = fixture()?;
        let missing = dir.path().join("missing");
        assert_eq!(detect(&missing), None);
        assert!(!missing.exists());
        assert_eq!(detect(dir.path()), None);
        std::fs::write(&missing, b"not sqlite")?;
        assert_eq!(detect(&missing), None);
        assert_eq!(detect(&path), None);

        db.execute_batch("CREATE TABLE version(number)")?;
        assert_eq!(detect(&path), None);
        db.execute_batch("INSERT INTO version VALUES (7)")?;
        assert_eq!(detect(&path), Some(Layout::Pyro));
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute_batch("INSERT INTO version VALUES (7)")?;
        assert_eq!(detect(&path), None);
        db.execute_batch("DELETE FROM version; INSERT INTO version VALUES (NULL)")?;
        for value in ["NULL", "'7'", "7.0", "0", "-1", "8", "x'07'"] {
            db.execute_batch(&format!("UPDATE version SET number={value}"))?;
            assert_eq!(detect(&path), None, "{value}");
        }
        db.execute_batch(
            "DROP TABLE version; CREATE TABLE version(version); INSERT INTO version VALUES (8)",
        )?;
        assert_eq!(detect(&path), Some(Layout::Modify));
        assert!(from_file(&path, Layout::Modify).is_err());
        db.execute_batch("UPDATE version SET version=9")?;
        assert_eq!(detect(&path), None);
        for columns in [
            "version DEFAULT 7, number DEFAULT 7",
            "number DEFAULT 7, extra",
            "Number DEFAULT 7",
            "other DEFAULT 7",
        ] {
            db.execute_batch(&format!("DROP TABLE version; CREATE TABLE version({columns}); INSERT INTO version DEFAULT VALUES"))?;
            assert_eq!(detect(&path), None, "{columns}");
        }
        db.execute_batch("DROP TABLE version; CREATE VIEW version AS SELECT 7 AS number")?;
        assert_eq!(detect(&path), None);
        Ok(())
    }

    #[test]
    fn pyro_versions_read_the_fields_and_require_their_own_cache_schema() -> Result<()> {
        for version in 1..=7 {
            let (_dir, path, db) = fixture()?;
            pyro(&db, version)?;
            assert_eq!(detect(&path), Some(Layout::Pyro));
            let record = from_file(&path, Layout::Pyro)?;
            let test = version % 2 == 1;
            assert_eq!(record.dc_id, 2);
            assert_eq!(record.api_id, (version >= 3).then_some(12345));
            assert_eq!(record.test_mode, Some(test));
            assert!(record.auth_key == KEY);
            assert_eq!(record.date, -123);
            assert_eq!(record.user_id, Some(OWNER));
            assert_eq!(record.is_bot, Some(false));
            assert!(!record.imported);
            if version == 7 {
                assert_eq!(record.server_address_str, "2001:db8::42");
                assert_eq!(record.port, 8443);
            } else {
                assert!(record.server_address_str.is_empty());
                assert_eq!(record.port, if test { 80 } else { 443 });
            }
            assert!(from_file(&path, Layout::Modify).is_err());
            db.execute_batch(match version {
                1..=3 => "ALTER TABLE peers RENAME COLUMN last_update_on TO wrong",
                4 => "ALTER TABLE usernames RENAME COLUMN username TO wrong",
                _ => "ALTER TABLE update_state RENAME COLUMN seq TO wrong",
            })?;
            assert!(from_file(&path, Layout::Pyro).is_err());
            assert_eq!(detect(&path), Some(Layout::Pyro));
        }
        Ok(())
    }

    #[test]
    fn marked_pyro_origin_permits_independently_unknown_fields() -> Result<()> {
        let (_dir, path, db) = fixture()?;
        pyro(&db, 7)?;
        db.execute_batch(
            "UPDATE sessions SET user_id=NULL, test_mode=NULL, is_bot=NULL, api_id=NULL",
        )?;
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute_batch("CREATE TABLE pagermaid_session_origin(profile)")?;
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute_batch("INSERT INTO pagermaid_session_origin VALUES ('Modify')")?;
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute_batch("UPDATE pagermaid_session_origin SET profile='modify'")?;
        let record = from_file(&path, Layout::Pyro)?;
        assert!(record.imported);
        assert_eq!(
            (
                record.api_id,
                record.test_mode,
                record.user_id,
                record.is_bot
            ),
            (None, None, None, None)
        );
        db.execute("UPDATE sessions SET user_id=?", [OWNER])?;
        db.execute_batch("UPDATE version SET number=6")?;
        let record = from_file(&path, Layout::Pyro)?;
        assert_eq!(
            (record.user_id, record.test_mode, record.is_bot),
            (Some(OWNER), None, None)
        );
        assert!(record.server_address_str.is_empty());
        assert_eq!(record.port, 443);
        db.execute_batch("UPDATE sessions SET dc_id=99")?;
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute_batch(
            "UPDATE sessions SET dc_id=2; INSERT INTO pagermaid_session_origin VALUES ('modify')",
        )?;
        assert!(from_file(&path, Layout::Pyro).is_err());
        Ok(())
    }

    #[test]
    fn pyro_rejects_invalid_storage_types_and_incomplete_or_duplicate_authorizations() -> Result<()>
    {
        let (_dir, path, db) = fixture()?;
        pyro(&db, 7)?;
        for assignment in [
            "dc_id='2'",
            "dc_id=0",
            "dc_id=256",
            "auth_key=NULL",
            "auth_key=CAST(auth_key AS TEXT)",
            "auth_key=substr(auth_key,1,255)",
            "auth_key=zeroblob(256)",
            "user_id=NULL",
            "user_id=0",
            "user_id=1.0",
            "test_mode=NULL",
            "test_mode=2",
            "is_bot=NULL",
            "is_bot='0'",
            "api_id=-1",
            "api_id=2147483648",
            "api_id='1'",
            "date=NULL",
            "date=7.0",
            "port=0",
            "port=65536",
            "port='80'",
            "server_address='telegram.invalid'",
            "server_address='192.0.2.1%eth0'",
            "server_address='fe80::1%'",
            "server_address='fe80::1%a%b'",
        ] {
            db.execute_batch("SAVEPOINT invalid_row")?;
            db.execute_batch(&format!("UPDATE sessions SET {assignment}"))?;
            assert!(pyro_record(&db, 7).is_err(), "{assignment}");
            db.execute_batch("ROLLBACK TO invalid_row; RELEASE invalid_row")?;
        }
        db.execute_batch("UPDATE sessions SET test_mode=0.0, is_bot=1.0, api_id=0, server_address='149.154.167.51'")?;
        let record = from_file(&path, Layout::Pyro)?;
        assert_eq!(
            (record.test_mode, record.is_bot, record.api_id),
            (Some(false), Some(true), Some(0))
        );
        assert_eq!(record.server_address_str, "149.154.167.51");
        db.execute_batch("INSERT INTO sessions SELECT * FROM sessions")?;
        assert_eq!(
            from_file(&path, Layout::Pyro).err().unwrap().to_string(),
            CARDINALITY
        );
        db.execute_batch("DELETE FROM sessions")?;
        assert_eq!(
            from_file(&path, Layout::Pyro).err().unwrap().to_string(),
            CARDINALITY
        );
        Ok(())
    }

    #[test]
    fn telethon_versions_read_only_the_self_marker_for_owner() -> Result<()> {
        let (_dir, path, db) = fixture()?;
        modify(&db)?;
        for version in 1..=8 {
            db.execute("UPDATE version SET version=?", [version])?;
            assert_eq!(detect(&path), Some(Layout::Modify));
            let record = from_file(&path, Layout::Modify)?;
            assert!(record.imported);
            assert!(record.auth_key == KEY);
            assert_eq!(record.dc_id, 2);
            assert_eq!(record.date, 0);
            assert_eq!(
                (record.api_id, record.is_bot, record.user_id),
                (None, None, None)
            );
        }
        assert!(from_file(&path, Layout::Pyro).is_err());
        db.execute("INSERT INTO entities VALUES (0, ?)", [OWNER])?;
        assert_eq!(from_file(&path, Layout::Modify)?.user_id, Some(OWNER));
        db.execute_batch("UPDATE entities SET hash=NULL WHERE id=0")?;
        assert_eq!(from_file(&path, Layout::Modify)?.user_id, None);
        for invalid in ["-1", "0", "1.0", "'1'"] {
            db.execute_batch(&format!("UPDATE entities SET hash={invalid} WHERE id=0"))?;
            assert!(from_file(&path, Layout::Modify).is_err());
        }
        db.execute_batch("UPDATE entities SET hash=1; INSERT INTO entities VALUES (0,1)")?;
        assert_eq!(
            from_file(&path, Layout::Modify).err().unwrap().to_string(),
            "Ambiguous Telethon account ID"
        );
        db.execute_batch("DELETE FROM entities; INSERT INTO sessions SELECT * FROM sessions")?;
        assert!(from_file(&path, Layout::Modify).is_err());
        db.execute_batch("DELETE FROM sessions")?;
        assert!(from_file(&path, Layout::Modify).is_err());
        Ok(())
    }

    #[test]
    fn telethon_mode_depends_on_the_canonical_address_and_dc() -> Result<()> {
        let (_dir, path, db) = fixture()?;
        modify(&db)?;
        for (dc, address, port, mode, stored) in [
            (1, "149.154.175.10", 443, Some(true), ""),
            (2, "149.154.167.40", 443, Some(true), ""),
            (3, "149.154.175.117", 80, Some(true), ""),
            (1, "149.154.175.53", 80, Some(false), ""),
            (2, "149.154.167.51", 65535, Some(false), ""),
            (3, "149.154.175.100", 443, Some(false), ""),
            (4, "149.154.167.91", 80, Some(false), ""),
            (5, "91.108.56.130", 443, Some(false), ""),
            (203, "91.105.192.100", 443, Some(false), ""),
            (
                1,
                "2001:b28:f23d:f001::e",
                443,
                Some(true),
                "2001:b28:f23d:f001::e",
            ),
            (
                2,
                "2001:067C:04E8:F002::000E",
                80,
                Some(true),
                "2001:67c:4e8:f002::e",
            ),
            (
                3,
                "2001:b28:f23d:f003::e",
                80,
                Some(true),
                "2001:b28:f23d:f003::e",
            ),
            (
                2,
                "2001:67c:4e8:f002::a",
                80,
                Some(false),
                "2001:67c:4e8:f002::a",
            ),
            (5, "192.0.2.8", 80, None, "192.0.2.8"),
            (255, "fe80::000a%local", 1234, None, "fe80::a%local"),
            (121, "95.213.217.195", 443, None, "95.213.217.195"),
            (121, "149.154.167.40", 80, None, "149.154.167.40"),
            (
                121,
                "2001:67c:4e8:f002::a",
                443,
                None,
                "2001:67c:4e8:f002::a",
            ),
        ] {
            db.execute(
                "UPDATE sessions SET dc_id=?, server_address=?, port=?",
                params![dc, address, port],
            )?;
            let record = from_file(&path, Layout::Modify)?;
            assert_eq!(record.port, port);
            assert_eq!(record.test_mode, mode);
            assert_eq!(record.server_address_str, stored);
        }
        for address in [
            "149.154.167.51",
            "95.213.217.195",
            "2001:67c:4e8:f002::e",
            "2001:67c:4e8:f002::a",
        ] {
            db.execute("UPDATE sessions SET dc_id=1, server_address=?", [address])?;
            assert!(from_file(&path, Layout::Modify).is_err());
        }
        Ok(())
    }

    #[test]
    fn readonly_snapshot_includes_committed_wal_and_stays_on_that_commit() -> Result<()> {
        let (_dir, path, writer) = fixture()?;
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")?;
        modify(&writer)?;
        writer.execute_batch("INSERT INTO entities VALUES (0, 10)")?;
        let reader = open_readonly(&path)?;
        assert!(!reader.is_autocommit());
        assert_eq!(
            reader.query_row("PRAGMA trusted_schema", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            reader.query_row("PRAGMA query_only", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert_eq!(telethon_record(&reader)?.user_id, Some(10));
        writer.execute_batch("UPDATE entities SET hash=20 WHERE id=0")?;
        assert_eq!(telethon_record(&reader)?.user_id, Some(10));
        assert_eq!(from_file(&path, Layout::Modify)?.user_id, Some(20));
        assert!(reader.execute("DELETE FROM entities", []).is_err());
        Ok(())
    }
}
