use super::*;
use flate2::read::GzDecoder;
use std::{fs, io::Read};

fn write(root: &Path, member: &str, bytes: &[u8]) {
    let path = root.join(member);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn archived_names(path: &Path) -> Vec<String> {
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(path).unwrap()));
    archive
        .entries()
        .unwrap()
        .map(|e| String::from_utf8(e.unwrap().path_bytes().to_vec()).unwrap())
        .collect()
}

#[test]
fn selected_files_overlay_without_importing_instance_state() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    write(root, "inputs/book/note", b"note");
    write(root, "data/config.yml", b"untouched");
    write(root, "inputs/config.yml", b"archive config");
    write(root, "inputs/unselected", b"other");
    fs::create_dir_all(root.join("inputs/book/empty"))?;
    write(root, "restored/book/note", b"old");
    write(root, "restored/unrelated", b"keep");
    let archive = root.join("chosen.gz");
    make_tar_gz(
        root,
        &archive,
        &[root.join("inputs/book"), "inputs/config.yml".into()],
    )?;
    assert_eq!(
        archived_names(&archive),
        ["book", "book/empty", "book/note", "config.yml"]
    );
    un_tar_gz(root, &archive, Path::new("restored"))?;
    assert_eq!(fs::read(root.join("restored/book/note"))?, b"note");
    assert!(root.join("restored/book/empty").is_dir());
    assert_eq!(fs::read(root.join("restored/unrelated"))?, b"keep");
    assert_eq!(
        fs::read(root.join("restored/config.yml"))?,
        b"archive config"
    );
    assert!(!root.join("restored/data/config.yml").exists());
    assert!(!root.join("restored/unselected").exists());
    assert_eq!(fs::read(root.join("data/config.yml"))?, b"untouched");
    // The native full-instance reader still rejects arbitrary tar roots.
    assert!(crate::restore(root, &archive).is_err());
    Ok(())
}

#[test]
fn failed_archiving_and_recovery_preserve_source_and_destination() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    write(root, "dir/report", b"original");
    write(root, "save.gz", b"previous archive");
    for selection in [
        vec!["dir".into(), "missing".into()],
        vec!["dir/report".into(), "dir/report".into()],
        vec!["../../../escape".into()],
        vec!["save.gz".into()],
    ] {
        assert!(make_tar_gz(root, Path::new("save.gz"), &selection).is_err());
        assert_eq!(fs::read(root.join("save.gz"))?, b"previous archive");
    }
    assert!(make_tar_gz(root, Path::new("dir/self.gz"), &["dir".into()]).is_err());
    write(root, "target/report", b"keep");
    assert!(un_tar_gz(root, Path::new("save.gz"), Path::new("target")).is_err());
    assert_eq!(fs::read(root.join("target/report"))?, b"keep");
    assert!(!root.join("target/.pagermaid-assets-v1").exists());
    assert!(un_tar_gz(root, Path::new("save.gz"), Path::new("data")).is_err());
    assert!(un_tar_gz(root, Path::new("save.gz"), Path::new(".")).is_err());
    for path in [
        "../escape",
        "x/./y",
        "/root",
        ".pagermaid-assets-v1/rollback.json",
        "x/.pagermaid-backup-v1-0.old",
    ] {
        assert!(Scope::Assets.validate(path, false).is_err(), "{path}");
    }
    Ok(())
}

#[test]
fn generic_rollback_recovers_replaced_and_new_assets() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    write(root, "first.asset", b"previous");
    let result = transaction::staged_for(root, Scope::Assets, |work| {
        let payload = work.join("payload");
        write(&payload, "first.asset", b"replacement");
        write(&payload, "second.asset", b"new");
        let mut tree = Tree::new(Scope::Assets);
        let attrs = archive::Attributes {
            mode: 0o600,
            mtime: 1,
        };
        for file in ["first.asset", "second.asset"] {
            tree.add(file, Some(attrs))?;
        }
        let images = sqlite::Images::default();
        let plan = transaction::Plan::build(root, &tree, &images)?;
        plan.publish(work)?;
        plan.apply(root, work, &tree, &images)?;
        bail!("interrupted before commit")
    });
    assert!(result.is_err());
    assert_eq!(fs::read(root.join("first.asset"))?, b"previous");
    assert!(!root.join("second.asset").exists());
    assert!(!root.join(Scope::Assets.workspace()).exists());
    Ok(())
}

// Copy the on-disk representation while an idle test connection pins its WAL.
// The migration sees the same committed records as after an unclean shutdown.
fn abandoned_wal(root: &Path, member: &str, value: i64) -> Result<()> {
    let owner = tempfile::tempdir()?;
    let path = owner.path().join("fixture.sqlite");
    let db = pagermaid_sqlite::open(&path)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE fixture(val INTEGER)",
    )?;
    db.execute("INSERT INTO fixture VALUES (?1)", [value])?;
    write(root, member, &fs::read(&path)?);
    write(
        root,
        &format!("{member}-wal"),
        &fs::read(owner.path().join("fixture.sqlite-wal"))?,
    );
    Ok(())
}

fn read_value(path: &Path) -> Result<i64> {
    Ok(pagermaid_sqlite::open(path)?.query_row("SELECT val FROM fixture", [], |row| row.get(0))?)
}

#[test]
fn migration_checkpoints_both_databases_and_keeps_distinct_previous_versions() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    let old = Path::new("pagermaid.session");
    let stamp = "2026-01-01-01-02-03";
    abandoned_wal(root, "pagermaid.session", 20)?;
    abandoned_wal(root, "data/pagermaid.session", 10)?;
    rename(root, old, true, stamp)?;
    assert_eq!(read_value(&root.join("data/pagermaid.session"))?, 20);
    assert_eq!(
        read_value(&root.join(format!("data/pagermaid.{stamp}.session")))?,
        10
    );
    assert!(!root.join(old).exists());
    abandoned_wal(root, "pagermaid.session", 30)?;
    rename(root, old, true, stamp)?;
    rename(root, old, true, stamp)?;
    assert_eq!(
        read_value(&root.join(format!("data/pagermaid.{stamp}.1.session")))?,
        20
    );
    assert_eq!(read_value(&root.join("data/pagermaid.session"))?, 30);
    for name in [
        "pagermaid.session-wal",
        "pagermaid.session-shm",
        "data/pagermaid.session-wal",
    ] {
        assert!(!root.join(name).exists(), "{name}");
    }
    write(root, "install.lock", b"new");
    write(root, "data/install.lock", b"old");
    rename(root, Path::new("install.lock"), false, stamp)?;
    assert_eq!(fs::read(root.join("data/install.lock"))?, b"new");
    assert!(!root.join(format!("data/install.{stamp}.lock")).exists());
    Ok(())
}

#[test]
fn migration_rejects_active_and_malformed_database_pairs_before_publication() -> Result<()> {
    let instance = tempfile::tempdir()?;
    let root = instance.path();
    let old = Path::new("pagermaid.session");
    let stamp = "2026-01-01-01-02-03";
    abandoned_wal(root, "pagermaid.session", 20)?;
    abandoned_wal(root, "data/pagermaid.session", 10)?;
    let paths = [
        "pagermaid.session",
        "pagermaid.session-wal",
        "data/pagermaid.session",
        "data/pagermaid.session-wal",
    ];
    let contents = || {
        paths
            .iter()
            .map(|p| fs::read(root.join(p)))
            .collect::<io::Result<Vec<_>>>()
    };
    let before = contents()?;
    let owner = File::create(root.join(".pagermaid-rust.lock"))?;
    owner.try_lock()?;
    assert!(rename(root, old, true, stamp).is_err());
    assert_eq!(contents()?, before);
    drop(owner);
    write(root, "data/pagermaid.session", b"bad existing image");
    let before = contents()?;
    assert!(rename(root, old, true, stamp).is_err());
    assert_eq!(contents()?, before);
    assert!(!root
        .join(format!("data/pagermaid.{stamp}.session"))
        .exists());
    Ok(())
}

#[test]
fn independent_historical_hard_links_restore_as_files() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let path = scratch.path().join("old.gz");
    let encoder = flate2::write::GzEncoder::new(File::create(&path)?, flate2::Compression::fast());
    let mut writer = tar::Builder::new(encoder);
    let mut regular = tar::Header::new_gnu();
    regular.set_mode(0o600);
    regular.set_mtime(4);
    regular.set_size(4);
    writer.append_data(&mut regular, "original", &b"file"[..])?;
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    link.set_mode(0o600);
    link.set_mtime(4);
    writer.append_link(&mut link, "copy", "original")?;
    writer.into_inner()?.finish()?;
    un_tar_gz(scratch.path(), &path, Path::new("restored"))?;
    write(scratch.path(), "restored/original", b"changed");
    let mut contents = String::new();
    File::open(scratch.path().join("restored/copy"))?.read_to_string(&mut contents)?;
    assert_eq!(contents, "file");
    Ok(())
}

#[test]
fn explicitly_selected_sqlite_main_and_destination_are_protected() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    abandoned_wal(root, "inputs/prefs", 27)?;
    let archive = Path::new("archive.gz");
    make_tar_gz(root, archive, &[root.join("inputs/prefs")])?;
    let prior = fs::read(root.join(archive))?;
    assert_eq!(archived_names(&root.join(archive)), ["prefs"]);
    un_tar_gz(root, archive, Path::new("result"))?;
    assert_eq!(read_value(&root.join("result/prefs"))?, 27);
    assert!(make_tar_gz(root, archive, &[root.join("inputs/prefs-wal")]).is_err());
    assert_eq!(fs::read(root.join(archive))?, prior);
    let db = pagermaid_sqlite::open(root.join("result/prefs"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE; INSERT INTO fixture VALUES (31)")?;
    assert!(un_tar_gz(root, archive, Path::new("result")).is_err());
    db.execute_batch("ROLLBACK")?;
    drop(db);
    assert_eq!(read_value(&root.join("result/prefs"))?, 27);
    assert!(make_tar_gz(root, Path::new("result/prefs"), &["inputs".into()]).is_err());
    assert_eq!(read_value(&root.join("result/prefs"))?, 27);
    fs::hard_link(root.join("result/prefs"), root.join("second-name"))?;
    assert!(make_tar_gz(root, archive, &["second-name".into()]).is_err());
    assert_eq!(fs::read(root.join(archive))?, prior);
    Ok(())
}

#[cfg(windows)]
#[test]
fn archives_and_migration_copies_stay_private_under_a_shared_parent() -> Result<()> {
    use windows_security::{create_directory, Local, Security, FILE_DACL};
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("shared");
    create_directory(
        &root,
        &Local::descriptor(
            "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;WD)",
        )?,
    )?;
    write(&root, "asset", b"fixture");
    assert!(Security::read(&File::open(root.join("asset"))?)?
        .dacl()?
        .contains(";;;WD)"));
    make_tar_gz(&root, Path::new("export.gz"), &["asset".into()])?;
    un_tar_gz(&root, Path::new("export.gz"), Path::new("restored"))?;
    write(&root, "config.yml", b"incoming");
    write(&root, "data/config.yml", b"previous");
    rename(&root, Path::new("config.yml"), true, "2026-01-02-03-04-05")?;
    for file in [
        "export.gz",
        "restored/asset",
        "data/config.yml",
        "data/config.2026-01-02-03-04-05.yml",
    ] {
        Security::read(&File::open(root.join(file))?)?.require_private(FILE_DACL)?;
    }
    Ok(())
}
