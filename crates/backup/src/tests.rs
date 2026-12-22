use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use tar::{Archive, Builder, EntryType, Header};

use super::*;

fn write(root: &Path, name: &str, contents: &[u8]) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn gzip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut tar = Builder::new(GzEncoder::new(
        File::create(path).unwrap(),
        Compression::fast(),
    ));
    for (name, bytes) in entries {
        let mut header = Header::new_gnu();
        header.set_mode(0o600);
        header.set_mtime(321);
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, name, *bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap();
}

fn regular_files(archive: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut tar = Archive::new(GzDecoder::new(File::open(archive).unwrap()));
    let mut files = BTreeMap::new();
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.header().entry_type().is_file() {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            files.insert(
                String::from_utf8(entry.path_bytes().into_owned()).unwrap(),
                bytes,
            );
        }
    }
    files
}

#[test]
fn configuration_plugins_and_local_assets_round_trip_without_process_files() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let dest = fixture.path().join("dest");
    let archive = source.join("snapshot.tar.gz");
    write(&source, "config.yml", b"old config\n");
    write(&source, "plugins/sample/asset.wasm", b"\0asm");
    write(&source, "plugins/old.py.disabled", b"fixture");
    write(&source, "data/redis.json", b"opaque local export");
    write(&source, "data/pagermaid-rust.lock", b"data lock");
    write(&source, "data/.pagermaid-session.lock", b"legacy lock");
    write(&source, "data/watchdog-restarts.jsonl", b"current process");
    write(&source, ".pagermaid-rust.lock", b"root lock");
    write(&source, "other/account.txt", b"out of scope");
    fs::create_dir_all(source.join("plugins/empty")).unwrap();
    create(&source, &archive).unwrap();
    let files = regular_files(&archive);
    assert_eq!(files.len(), 4);
    assert!(!files.contains_key("data/.pagermaid-session.lock"));
    write(&dest, "data/config.yml", b"current");
    write(&dest, "data/keep", b"unrelated");
    write(&dest, "data/pagermaid-rust.lock", b"held");
    write(&dest, ".pagermaid-rust.lock", b"held root");
    let lock_path = dest.join(".pagermaid-rust.lock");
    let lock = File::options()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock.try_lock().unwrap();
    restore(&dest, &archive).unwrap();
    assert!(File::options()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap()
        .try_lock()
        .is_err());
    drop(lock);
    assert_eq!(fs::read(dest.join("config.yml")).unwrap(), b"old config\n");
    assert_eq!(
        fs::read(dest.join("data/config.yml")).unwrap(),
        b"old config\n"
    );
    assert_eq!(
        fs::read(dest.join("plugins/sample/asset.wasm")).unwrap(),
        b"\0asm"
    );
    assert_eq!(
        fs::read(dest.join("plugins/old.py.disabled")).unwrap(),
        b"fixture"
    );
    assert_eq!(
        fs::read(dest.join("data/redis.json")).unwrap(),
        b"opaque local export"
    );
    assert_eq!(fs::read(dest.join("data/keep")).unwrap(), b"unrelated");
    assert_eq!(
        fs::read(dest.join("data/pagermaid-rust.lock")).unwrap(),
        b"held"
    );
    assert_eq!(
        fs::read(dest.join(".pagermaid-rust.lock")).unwrap(),
        b"held root"
    );
    assert!(dest.join("plugins/empty").is_dir());
    assert!(!dest.join(paths::WORK).exists());
    assert!(create(&dest, &dest.join(".pagermaid-rust.lock")).is_err());
    assert!(create(&dest, &dest.join("data/config.yml")).is_err());
    assert_eq!(
        fs::read(dest.join(".pagermaid-rust.lock")).unwrap(),
        b"held root"
    );

    gzip(
        &archive,
        &[
            ("config.yml", b"old"),
            ("data/config.yml", b"new"),
            ("data/watchdog-restarts.jsonl", b"foreign"),
        ],
    );
    restore(&dest, &archive).unwrap();
    assert_eq!(fs::read(dest.join("data/config.yml")).unwrap(), b"new");
    assert!(!dest.join("data/watchdog-restarts.jsonl").exists());
}

#[test]
fn sqlite_backup_reads_committed_pages_and_normalizes_historical_wal() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let dest = fixture.path().join("dest");
    fs::create_dir_all(source.join("plugins")).unwrap();
    let db_path = source.join("plugins/theme.store");
    let db = pagermaid_sqlite::open(&db_path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                      CREATE TABLE fixture (v TEXT);
                      INSERT INTO fixture VALUES ('committed');",
    )
    .unwrap();
    let main = fs::read(&db_path).unwrap();
    let wal = fs::read(source.join("plugins/theme.store-wal")).unwrap();
    assert!(!wal.is_empty());
    let legacy = fixture.path().join("legacy.tar.gz");
    gzip(
        &legacy,
        &[
            ("plugins/theme.store", &main),
            ("plugins/theme.store-wal", &wal),
            ("plugins/theme.store-shm", b"transient"),
        ],
    );
    db.execute_batch("BEGIN IMMEDIATE; INSERT INTO fixture VALUES ('uncommitted');")
        .unwrap();
    let archive = fixture.path().join("new.tar.gz");
    write(&source, "plugins/list.sqlite", b"non-DB asset");
    write(&source, "plugins/list.sqlite-wal", b"ordinary companion");
    create(&source, &archive).unwrap();
    db.execute_batch("ROLLBACK").unwrap();
    drop(db);
    let files = regular_files(&archive);
    assert!(files.contains_key("plugins/theme.store"));
    assert!(!files.contains_key("plugins/theme.store-wal"));
    assert!(!files.contains_key("plugins/theme.store-shm"));
    assert_eq!(files["plugins/list.sqlite-wal"], b"ordinary companion");
    for input in [&legacy, &archive] {
        write(&dest, "plugins/theme.store", b"old main");
        for suffix in ["-wal", "-shm", "-journal"] {
            write(
                &dest,
                &format!("plugins/theme.store{suffix}"),
                b"stale sidecar",
            );
        }
        restore(&dest, input).unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!dest.join(format!("plugins/theme.store{suffix}")).exists());
        }
        let restored = pagermaid_sqlite::open(dest.join("plugins/theme.store")).unwrap();
        assert_eq!(
            restored
                .query_row("SELECT group_concat(v) FROM fixture", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "committed"
        );
        assert_eq!(
            restored
                .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
    }
}

#[test]
fn restoring_an_opaque_asset_retires_a_previous_databases_sidecars() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("instance");
    fs::create_dir_all(root.join("plugins")).unwrap();
    let conn = pagermaid_sqlite::open(root.join("plugins/state")).unwrap();
    conn.execute_batch("CREATE TABLE fixture(v)").unwrap();
    drop(conn);
    write(&root, "plugins/state-wal", b"old WAL");
    write(&root, "plugins/state-shm", b"old SHM");
    let archive = fixture.path().join("opaque.tar.gz");
    gzip(
        &archive,
        &[
            ("plugins/state", b"asset"),
            ("plugins/state-wal", b"saved companion"),
        ],
    );
    restore(&root, &archive).unwrap();
    assert_eq!(fs::read(root.join("plugins/state")).unwrap(), b"asset");
    assert_eq!(
        fs::read(root.join("plugins/state-wal")).unwrap(),
        b"saved companion"
    );
    assert!(!root.join("plugins/state-shm").exists());
}

#[test]
fn invalid_database_or_archive_keeps_the_previous_files_and_archive() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("instance");
    let archive = fixture.path().join("backup.tar.gz");
    write(&root, "data/config.yml", b"live config");
    fs::write(&archive, b"previous archive").unwrap();
    write(&root, "data/data.sqlite", b"bad main");
    assert!(create(&root, &archive).is_err());
    assert_eq!(fs::read(&archive).unwrap(), b"previous archive");
    for name in [
        "data/data.sqlite",
        "data/data.sqlite-wal",
        "data/pagermaid-rust.session",
    ] {
        gzip(
            &archive,
            &[("data/config.yml", b"archive config"), (name, b"invalid")],
        );
        assert!(restore(&root, &archive).is_err());
        assert_eq!(
            fs::read(root.join("data/config.yml")).unwrap(),
            b"live config"
        );
        assert_eq!(
            fs::read(root.join("data/data.sqlite")).unwrap(),
            b"bad main"
        );
        assert!(!root.join(paths::WORK).exists());
    }
    gzip(&archive, &[("data/config.yml", b"archive config")]);
    let mut bytes = fs::read(&archive).unwrap();
    let crc = bytes.len() - 8;
    bytes[crc] ^= 1;
    fs::write(&archive, &bytes).unwrap();
    assert!(restore(&root, &archive).is_err());
    fs::write(&archive, &bytes[..crc]).unwrap();
    assert!(restore(&root, &archive).is_err());
    assert_eq!(
        fs::read(root.join("data/config.yml")).unwrap(),
        b"live config"
    );
}

#[test]
fn validates_relative_names_types_and_portable_aliases() {
    for name in [
        "../data/x",
        "data/../x",
        "data/./x",
        "data//x",
        "data/x/",
        "/data/x",
        "C:/data/x",
        "data\\x",
        "data/x:ads",
        "plugins/CON.txt",
        "plugins/nul .txt",
        "data/x.",
        "data/x ",
        "data/a~1.loc",
        ".pagermaid-rust.lock",
        "config.yml/x",
        "data",
        "data/.pagermaid-backup-v1-7.old",
        "data/pagermaid-rust.lock/x",
    ] {
        assert!(
            paths::Scope::Instance.validate(name, false).is_err(),
            "{name}"
        );
    }
    let fixture = tempfile::tempdir().unwrap();
    let archive = fixture.path().join("bad.tar.gz");
    let root = fixture.path().join("dest");
    write(&root, "data/keep", b"live");
    for names in [
        ["plugins/A/a", "plugins/a/b"],
        ["plugins/caf\u{e9}/a", "plugins/cafe\u{301}/b"],
        ["data/keep", "data/keep"],
        ["plugins/file", "plugins/file/child"],
        ["data/keep", ".pagermaid-rust.lock"],
    ] {
        gzip(&archive, &[(names[0], b"first"), (names[1], b"second")]);
        assert!(restore(&root, &archive).is_err());
        assert_eq!(fs::read(root.join("data/keep")).unwrap(), b"live");
    }
    for kind in [EntryType::Symlink, EntryType::Link, EntryType::Fifo] {
        let mut tar = Builder::new(GzEncoder::new(
            File::create(&archive).unwrap(),
            Compression::fast(),
        ));
        let mut header = Header::new_gnu();
        header.set_mode(0o600);
        header.set_mtime(0);
        header.set_size(0);
        header.set_entry_type(kind);
        header.set_link_name("data/keep").unwrap();
        tar.append_data(&mut header, "plugins/alias", io::empty())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        assert!(restore(&root, &archive).is_err());
    }
    assert_eq!(fs::read(root.join("data/keep")).unwrap(), b"live");
}

#[test]
fn hard_links_restore_only_the_contents_of_an_archived_file() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("instance");
    let archive = fixture.path().join("hardlink.tar.gz");
    fs::create_dir(&root).unwrap();
    let mut tar = Builder::new(GzEncoder::new(
        File::create(&archive).unwrap(),
        Compression::fast(),
    ));
    let mut header = Header::new_gnu();
    header.set_mode(0o600);
    header.set_mtime(12);
    header.set_size(0);
    header.set_entry_type(EntryType::Link);
    header.set_link_name("plugins/original").unwrap();
    tar.append_data(&mut header, "data/copy", io::empty())
        .unwrap();
    let mut header = Header::new_gnu();
    header.set_mode(0o600);
    header.set_mtime(12);
    header.set_size(5);
    tar.append_data(&mut header, "plugins/original", b"asset".as_slice())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    restore(&root, &archive).unwrap();
    write(&root, "plugins/original", b"changed");
    assert_eq!(fs::read(root.join("data/copy")).unwrap(), b"asset");
}

#[test]
fn python_pax_style_path_and_gnu_long_name_round_trip() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    let input = fixture.path().join("pax.tar.gz");
    let name = format!("plugins/{}/café.txt", "x".repeat(130));
    let mut tar = Builder::new(GzEncoder::new(
        File::create(&input).unwrap(),
        Compression::fast(),
    ));
    tar.append_pax_extensions([("path", name.as_bytes()), ("mtime", b"12.125".as_slice())])
        .unwrap();
    let mut header = Header::new_ustar();
    header.set_mode(0o750);
    header.set_size(4);
    header.set_mtime(12);
    tar.append_data(&mut header, "plugins/fallback", b"test".as_slice())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    restore(&root, &input).unwrap();
    assert_eq!(fs::read(root.join(&name)).unwrap(), b"test");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(root.join(&name)).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }
    let archive = fixture.path().join("long.tar.gz");
    create(&root, &archive).unwrap();
    let dest = fixture.path().join("dest");
    fs::create_dir(&dest).unwrap();
    restore(&dest, &archive).unwrap();
    assert_eq!(fs::read(dest.join(&name)).unwrap(), b"test");
}

#[cfg(unix)]
#[test]
fn links_in_source_or_destination_do_not_touch_other_trees() {
    use std::os::unix::fs::symlink;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("instance");
    let other = fixture.path().join("other");
    write(&other, "asset", b"outside");
    fs::create_dir(&root).unwrap();
    symlink(&other, root.join("plugins")).unwrap();
    let archive = fixture.path().join("file.tar.gz");
    assert!(create(&root, &archive).is_err());
    assert!(!archive.exists());
    gzip(&archive, &[("plugins/asset", b"inside")]);
    assert!(restore(&root, &archive).is_err());
    assert_eq!(fs::read(other.join("asset")).unwrap(), b"outside");
    fs::remove_file(root.join("plugins")).unwrap();
    fs::create_dir(root.join("plugins")).unwrap();
    symlink(other.join("asset"), root.join("plugins/asset")).unwrap();
    assert!(restore(&root, &archive).is_err());
    assert_eq!(fs::read(other.join("asset")).unwrap(), b"outside");
}

fn transaction_fixture(root: &Path, stop: &str) -> Result<()> {
    transaction::staged(root, |work| {
        let payload = work.join("payload");
        write(&payload, "data/config.yml", b"restored");
        write(&payload, "plugins/nested/new", b"extra");
        let tree = archive::inventory(&payload)?;
        let mut images = sqlite::Images::default();
        images.remove.insert("data/state-wal".to_owned());
        let plan = transaction::Plan::build(root, &tree, &images)?;
        plan.publish(work)?;
        if stop == "original-moved" {
            let saved = root
                .join("data")
                .join(format!("{}0.old", paths::SIBLING_PREFIX));
            paths::rename(&root.join("data/config.yml"), &saved)?;
            std::process::exit(75);
        }
        if stop == "error" {
            fs::remove_file(payload.join("plugins/nested/new"))?;
        }
        plan.apply(root, work, &tree, &images)?;
        if stop == "pending" {
            std::process::exit(73);
        }
        transaction::commit(work)?;
        if stop == "committed" {
            std::process::exit(74);
        }
        Ok(())
    })
}

fn existing_fixture(root: &Path) {
    write(root, "data/config.yml", b"original");
    write(root, "data/state-wal", b"old WAL");
    write(root, "data/keep", b"untouched");
    write(root, ".pagermaid-rust.lock", b"local lock");
}

fn check_transaction(root: &Path, committed: bool) {
    assert_eq!(
        fs::read(root.join("data/config.yml")).unwrap(),
        if committed { b"restored" } else { b"original" }
    );
    if committed {
        assert_eq!(fs::read(root.join("plugins/nested/new")).unwrap(), b"extra");
        assert!(!root.join("data/state-wal").exists());
    } else {
        assert!(!root.join("plugins").exists());
        assert_eq!(fs::read(root.join("data/state-wal")).unwrap(), b"old WAL");
    }
    assert_eq!(fs::read(root.join("data/keep")).unwrap(), b"untouched");
    assert_eq!(
        fs::read(root.join(".pagermaid-rust.lock")).unwrap(),
        b"local lock"
    );
    assert!(!root.join(paths::WORK).exists());
    for child in fs::read_dir(root.join("data")).unwrap() {
        assert!(!child
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(paths::SIBLING_PREFIX));
    }
}

#[test]
fn install_failure_restores_originals_and_removes_new_directories() {
    let fixture = tempfile::tempdir().unwrap();
    existing_fixture(fixture.path());
    assert!(transaction_fixture(fixture.path(), "error").is_err());
    check_transaction(fixture.path(), false);
}

#[test]
fn crash_fixture_child() {
    if let Some(root) = std::env::var_os("PAGERMAID_BACKUP_TEST_CHILD_ROOT") {
        transaction_fixture(
            &PathBuf::from(root),
            &std::env::var("PAGERMAID_BACKUP_TEST_PHASE").unwrap(),
        )
        .unwrap();
        panic!("child fixture did not exit at the requested phase");
    }
}

#[test]
fn restart_rolls_back_pending_and_keeps_committed_changes() {
    for (phase, code) in [("original-moved", 75), ("pending", 73), ("committed", 74)] {
        let fixture = tempfile::tempdir().unwrap();
        existing_fixture(fixture.path());
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::crash_fixture_child"])
            .env("PAGERMAID_BACKUP_TEST_CHILD_ROOT", fixture.path())
            .env("PAGERMAID_BACKUP_TEST_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(fixture.path().join(paths::WORK).is_dir());
        if phase == "pending" {
            // A new, unrelated file blocks removal of a created directory.
            // Keep the undo journal and retry even after originals were moved back.
            write(fixture.path(), "plugins/nested/operator-file", b"keep");
            assert!(recover(fixture.path()).is_err());
            assert_eq!(
                fs::read(fixture.path().join("plugins/nested/operator-file")).unwrap(),
                b"keep"
            );
            assert_eq!(
                fs::read(fixture.path().join("data/config.yml")).unwrap(),
                b"original"
            );
            fs::remove_file(fixture.path().join("plugins/nested/operator-file")).unwrap();
        }
        recover(fixture.path()).unwrap();
        recover(fixture.path()).unwrap();
        check_transaction(fixture.path(), phase == "committed");
    }
}
