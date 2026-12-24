use super::*;

fn write(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap())?;
    Ok(fs::write(path, bytes)?)
}

fn empty(root: &Path) {
    assert!(
        fs::read_dir(root).unwrap().next().is_none(),
        "{}",
        root.display()
    );
}

#[test]
fn imports_selected_files_and_publishes_callback_changes() -> Result<()> {
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let (src, dest) = (old.path(), new.path());
    write(src, "config.yml", b"original")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(src.join("config.yml"), fs::Permissions::from_mode(0o755))?;
    }
    write(src, "alias.json", b"{}")?;
    write(src, "gm_policy.csv", b"policy")?;
    write(src, "data/subdir/store", b"store")?;
    write(src, "plugins/sample/__init__.py", b"raise Exception()")?;
    fs::create_dir(src.join("plugins/empty"))?;
    for name in [
        ".env",
        "data/.env",
        "plugins/sample/.env",
        "project/main.py",
        "other.session",
        "data/watchdog-restarts.jsonl",
        "data/.pagermaid-session.lock",
    ] {
        write(src, name, b"ignored")?;
    }
    fs::create_dir(dest.join("data"))?;
    fs::create_dir(dest.join("plugins"))?;
    let owner = File::create(dest.join(".pagermaid-rust.lock"))?;
    owner.try_lock()?;
    import_pagermaid(dest, src, true, |payload| {
        assert_eq!(fs::read(payload.join(CONFIG))?, b"original");
        assert!(!payload.join("config.yml").exists());
        empty(&dest.join("data"));
        fs::write(payload.join(CONFIG), b"validated")?;
        let db = pagermaid_sqlite::open(payload.join("data/pagermaid-rust.session"))?;
        db.execute_batch("CREATE TABLE generated(id INTEGER); INSERT INTO generated VALUES (7)")?;
        Ok(())
    })?;
    assert_eq!(fs::read(dest.join(CONFIG))?, b"validated");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dest.join(CONFIG))?.permissions().mode() & 0o777,
            0o600
        );
    }
    #[cfg(windows)]
    {
        use crate::legacy::windows_security::{Security, FILE_DACL};
        Security::read(&File::open(dest.join(CONFIG))?)?.require_private(FILE_DACL)?;
    }
    assert_eq!(fs::read(src.join("config.yml"))?, b"original");
    assert_eq!(fs::read(dest.join("data/alias.json"))?, b"{}");
    assert_eq!(fs::read(dest.join("data/gm_policy.csv"))?, b"policy");
    assert_eq!(fs::read(dest.join("data/subdir/store"))?, b"store");
    assert_eq!(
        fs::read(dest.join("plugins/sample/__init__.py"))?,
        b"raise Exception()"
    );
    assert!(dest.join("plugins/empty").is_dir());
    let db = pagermaid_sqlite::open(dest.join("data/pagermaid-rust.session"))?;
    assert_eq!(
        db.query_row("SELECT id FROM generated", [], |row| row.get::<_, i64>(0))?,
        7
    );
    for name in [
        "config.yml",
        ".env",
        "data/.env",
        "plugins/sample/.env",
        "project",
        "data/other.session",
        "data/watchdog-restarts.jsonl",
        "data/.pagermaid-session.lock",
        paths::WORK,
    ] {
        assert!(!dest.join(name).exists(), "{name}");
    }
    assert!(!src.join(".pagermaid-rust.lock").exists());
    assert!(!src.join("data/pagermaid-rust.session").exists());
    Ok(())
}

#[test]
fn reads_committed_wal_only_in_a_writable_private_copy() -> Result<()> {
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let fixture = tempfile::tempdir()?;
    let (src, dest) = (old.path(), new.path());
    let db = pagermaid_sqlite::open(fixture.path().join("main"))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE fixture(v); INSERT INTO fixture VALUES (42)",
    )?;
    let main = fs::read(fixture.path().join("main"))?;
    let wal = fs::read(fixture.path().join("main-wal"))?;
    drop(db);
    let names = [
        "pagermaid.session",
        "pagermaid_unified.session",
        "pagermaid_pyrogram.session",
        "pagermaid_telethon.session",
        "data.sqlite",
        "data/subdir/opaque",
    ];
    write(src, "config.yml", b"config")?;
    write(src, ".pagermaid-rust.lock", b"")?;
    write(src, "data.sqlite-shm", b"stale")?;
    for name in names {
        write(src, name, &main)?;
        write(src, &format!("{name}-wal"), &wal)?;
    }
    let mut permissions = Vec::new();
    for dir in ["data/subdir", "data", ""] {
        for entry in fs::read_dir(src.join(dir))? {
            let path = entry?.path();
            if path.is_file() {
                let mut perm = fs::metadata(&path)?.permissions();
                permissions.push((path.clone(), perm.clone()));
                perm.set_readonly(true);
                fs::set_permissions(path, perm)?;
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = src.join(dir);
            permissions.push((path.clone(), fs::metadata(&path)?.permissions()));
            fs::set_permissions(path, fs::Permissions::from_mode(0o500))?;
        }
    }
    let read = |path: &Path| -> Result<i64> {
        let conn = pagermaid_sqlite::open(path)?;
        Ok(conn.query_row("SELECT v FROM fixture", [], |row| row.get(0))?)
    };
    let result = import_pagermaid(dest, src, false, |payload| {
        assert!(!payload.join("data/data.sqlite-shm").exists());
        assert_eq!(read(&payload.join("data/pagermaid.session"))?, 42);
        Ok(())
    });
    for (path, perm) in permissions.into_iter().rev() {
        fs::set_permissions(path, perm)?;
    }
    result?;
    assert_eq!(fs::read(src.join("data.sqlite-shm"))?, b"stale");
    assert!(!src.join(".pagermaid-assets.lock").exists());
    for name in names {
        let target = if name.starts_with("data/") {
            dest.join(name)
        } else {
            dest.join("data").join(name)
        };
        assert_eq!(fs::read(src.join(name))?, main);
        assert_eq!(fs::read(src.join(format!("{name}-wal")))?, wal);
        if name != "data.sqlite" {
            assert!(!src.join(format!("{name}-shm")).exists());
        }
        assert!(!fs::metadata(&target)?.permissions().readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(read(&target)?, 42);
        for suffix in sqlite::SIDECARS {
            let mut sidecar = target.as_os_str().to_owned();
            sidecar.push(suffix);
            assert!(!Path::new(&sidecar).exists());
        }
    }
    Ok(())
}

#[test]
fn prefers_data_config_skips_plugins_and_cleans_up_failed_validation() -> Result<()> {
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let (src, dest) = (old.path(), new.path());
    write(src, "plugins/fixture.py", b"ignored")?;
    assert!(import_pagermaid(dest, src, true, |_| panic!("no config")).is_err());
    write(src, "config.yml", b"old")?;
    write(src, CONFIG, b"current")?;
    let err = import_pagermaid(dest, src, false, |payload| {
        assert_eq!(fs::read(payload.join(CONFIG))?, b"current");
        assert!(!payload.join("plugins").exists());
        fs::write(payload.join(CONFIG), b"changed")?;
        anyhow::bail!("invalid credentials")
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "invalid credentials");
    empty(dest);
    assert_eq!(fs::read(src.join(CONFIG))?, b"current");
    import_pagermaid(dest, src, false, |_| Ok(()))?;
    assert_eq!(fs::read(dest.join(CONFIG))?, b"current");
    assert!(!dest.join("config.yml").exists());
    assert!(!dest.join("plugins").exists());
    Ok(())
}

#[test]
fn rejects_occupied_nested_and_changing_directories() -> Result<()> {
    let old = tempfile::tempdir()?;
    let src = old.path();
    write(src, "config.yml", b"new")?;
    for name in ["config.yml", CONFIG, "data/unrelated", "plugins/keep.py"] {
        let new = tempfile::tempdir()?;
        let dest = new.path();
        write(dest, name, b"keep")?;
        assert!(import_pagermaid(dest, src, false, |_| panic!("occupied")).is_err());
        assert_eq!(fs::read(dest.join(name))?, b"keep");
        assert!(!dest.join(paths::WORK).exists());
    }
    let child = tempfile::tempdir_in(src)?;
    assert!(import_pagermaid(src, src, true, |_| Ok(())).is_err());
    assert!(import_pagermaid(child.path(), src, true, |_| Ok(())).is_err());
    let outer = tempfile::tempdir()?;
    let nested = tempfile::tempdir_in(outer.path())?;
    write(nested.path(), CONFIG, b"nested")?;
    assert!(import_pagermaid(outer.path(), nested.path(), true, |_| Ok(())).is_err());
    let new = tempfile::tempdir()?;
    let dest = new.path();
    write(src, "data/existing", b"original")?;
    for name in ["data/existing", "data/new", "data/new-wal"] {
        assert!(import_pagermaid(dest, src, true, |_| write(src, name, b"changed")).is_err());
        empty(dest);
    }
    assert!(import_pagermaid(dest, src, true, |_| write(dest, CONFIG, b"concurrent")).is_err());
    assert_eq!(fs::read(dest.join(CONFIG))?, b"concurrent");
    assert!(!dest.join(paths::WORK).exists());
    Ok(())
}

#[test]
fn rejects_conflicts_locks_links_and_incomplete_databases() -> Result<()> {
    let new = tempfile::tempdir()?;
    let dest = new.path();
    for name in LOCKS {
        let old = tempfile::tempdir()?;
        let src = old.path();
        write(src, CONFIG, b"config")?;
        write(src, name, b"")?;
        let owner = File::options()
            .read(true)
            .write(true)
            .open(src.join(name))?;
        owner.try_lock()?;
        assert!(import_pagermaid(dest, src, true, |_| panic!("running")).is_err());
        empty(dest);
    }
    for (first, second) in [
        ("data/alias.json", "alias.json"),
        ("data/ALIAS.JSON", "alias.json"),
        ("data.sqlite", "data/data.sqlite-wal"),
        ("data/pagermaid.session", "pagermaid.session-wal"),
        ("pagermaid.session", "pagermaid.session-journal"),
        ("data/pagermaid-rust.session-wal", "unrelated"),
    ] {
        let old = tempfile::tempdir()?;
        write(old.path(), CONFIG, b"config")?;
        write(old.path(), first, b"one")?;
        write(old.path(), second, b"two")?;
        assert!(import_pagermaid(dest, old.path(), true, |_| panic!("conflict")).is_err());
        empty(dest);
    }
    let old = tempfile::tempdir()?;
    let src = old.path();
    write(src, CONFIG, b"config")?;
    fs::hard_link(src.join(CONFIG), src.join("link"))?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    empty(dest);
    fs::remove_file(src.join("link"))?;
    let db = pagermaid_sqlite::open(src.join("data.sqlite"))?;
    db.execute_batch("CREATE TABLE fixture(id)")?;
    drop(db);
    fs::copy(src.join("data.sqlite"), src.join("data.sqlite-shm"))?;
    assert!(import_pagermaid(dest, src, false, |_| panic!("ambiguous SHM")).is_err());
    empty(dest);
    fs::remove_file(src.join("data.sqlite-shm"))?;
    write(src, "pagermaid.session", b"malformed")?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    empty(dest);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_and_special_files() -> Result<()> {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let old = tempfile::tempdir()?;
    let new = tempfile::tempdir()?;
    let (src, dest) = (old.path(), new.path());
    write(src, CONFIG, b"config")?;
    let socket = UnixListener::bind(src.join("data/socket"))?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    drop(socket);
    fs::remove_file(src.join("data/socket"))?;
    symlink(src.join(CONFIG), src.join("data/link"))?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    fs::remove_file(src.join("data/link"))?;
    symlink(src.join("data"), dest.join("data"))?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    fs::remove_file(dest.join("data"))?;
    symlink(dest, src.join("plugins"))?;
    assert!(import_pagermaid(dest, src, true, |_| Ok(())).is_err());
    empty(dest);
    import_pagermaid(dest, src, false, |_| Ok(()))?;
    Ok(())
}
