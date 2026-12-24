use super::*;
use std::fs;

fn fixture() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("plugins"))?;
    fs::create_dir(root.path().join("packages"))?;
    Ok(root)
}

#[test]
fn updates_pin_the_exact_disabled_cli_file_and_rollback_restores_its_receipt() -> Result<()> {
    let root = fixture()?;
    let root = root.path();
    let outside = tempfile::tempdir()?;
    let source_dir = outside.path().join("some path");
    fs::create_dir(&source_dir)?;
    let path = source_dir.join("my plugin.py.disabled");
    fs::write(&path, b"# old")?;
    let name = "my plugin";
    let original = Offer::from_path(&path)?;
    stage(root, &original, false)?.accept();
    let plugins = root.join("plugins");
    let key = plugins.join(Receipt::key(name));
    let receipt = fs::read(&key)?;
    let slot = plugins.join("my plugin.py");
    assert_eq!(fs::read(plugins.join("my plugin.py.disabled"))?, b"# old");
    packages::set_enabled(&plugins, name, true)?;
    assert_eq!(managed_names(root)?, BTreeSet::from([name.to_owned()]));
    fs::write(root.join("packages/my plugin.py"), b"# other")?;
    fs::write(&path, b"# newer")?;
    let offer = lookup(root, name)?.unwrap();
    assert_eq!(offers(root)?[0].version, offer.version);
    assert_eq!(offer.artifact()?, PythonArtifact::File(b"# newer".to_vec()));
    assert!(!offer.source.contains(&outside.path().display().to_string()));
    assert!(original.artifact().is_err());
    assert!(stage(
        root,
        &Offer::from_path(&root.join("packages/my plugin.py"))?,
        true
    )
    .is_err());
    {
        let change = stage(root, &offer, true)?;
        assert!(change.changed());
        assert_eq!(fs::read(&slot)?, b"# newer");
    }
    assert_eq!(fs::read(&slot)?, b"# old");
    assert_eq!(fs::read(&key)?, receipt);
    stage(root, &offer, true)?.accept();
    assert!(!stage(root, &offer, true)?.changed());
    fs::remove_file(&path)?;
    assert!(lookup(root, name).is_err());
    assert_eq!(
        installed_artifact(root, name)?,
        Some(PythonArtifact::File(b"# newer".to_vec()))
    );
    fs::write(slot, b"# private edit")?;
    assert!(installed_artifact(root, name).is_err());
    assert!(stage_remove(root, name).is_err());
    Ok(())
}

#[test]
fn directory_updates_and_uninstalls_preserve_independent_runtime_files() -> Result<()> {
    let root = fixture()?;
    let root = root.path();
    let dist = root.join("packages/library");
    fs::create_dir_all(dist.join("old"))?;
    fs::write(dist.join("__init__.py"), b"# one")?;
    fs::write(dist.join("old/member"), b"v1")?;
    let old = lookup(root, "library")?.unwrap();
    stage(root, &old, false)?.accept();
    let package = root.join("plugins/library");
    fs::write(package.join("old/debug.log"), b"private log")?;
    assert_eq!(
        installed_artifact(root, "library")?.unwrap(),
        old.artifact()?
    );
    fs::remove_file(dist.join("old/member"))?;
    fs::remove_dir(dist.join("old"))?;
    fs::write(dist.join("__init__.py"), b"# two")?;
    fs::write(dist.join("new member"), b"v2")?;
    let updated = lookup(root, "library")?.unwrap();
    fs::write(package.join("new member"), b"user owned")?;
    let key = root.join("plugins").join(Receipt::key("library"));
    let receipt = fs::read(&key)?;
    assert!(stage(root, &updated, true).is_err());
    assert_eq!(fs::read(package.join("new member"))?, b"user owned");
    assert_eq!(fs::read(package.join("old/member"))?, b"v1");
    assert_eq!(fs::read(&key)?, receipt);
    fs::remove_file(package.join("new member"))?;
    let change = stage(root, &updated, true)?;
    assert!(!package.join("old/member").exists());
    assert_eq!(fs::read(package.join("old/debug.log"))?, b"private log");
    fs::write(package.join("startup.log"), b"generated in reload")?;
    change.rollback()?;
    assert_eq!(
        fs::read(package.join("startup.log"))?,
        b"generated in reload"
    );
    assert_eq!(fs::read(package.join("old/member"))?, b"v1");
    assert_eq!(fs::read(&key)?, receipt);
    stage(root, &updated, true)?.accept();
    assert_eq!(
        installed_artifact(root, "library")?.unwrap(),
        updated.artifact()?
    );
    let removed = stage_remove(root, "library")?.unwrap();
    assert!(installed_artifact(root, "library")?.is_none());
    assert!(package.join("startup.log").is_file());
    removed.rollback()?;
    assert_eq!(
        installed_artifact(root, "library")?.unwrap(),
        updated.artifact()?
    );
    stage_remove(root, "library")?.unwrap().accept();
    assert_eq!(fs::read(package.join("old/debug.log"))?, b"private log");
    assert!(managed_names(root)?.is_empty());
    stage(root, &updated, false)?.accept();
    assert_eq!(
        installed_artifact(root, "library")?.unwrap(),
        updated.artifact()?
    );
    assert_eq!(
        fs::read(package.join("startup.log"))?,
        b"generated in reload"
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_rolls_back_records_and_keeps_data_created_by_reload() -> Result<()> {
    let root = fixture()?;
    let dist = root.path().join("packages/library");
    fs::create_dir(&dist)?;
    fs::write(dist.join("__init__.py"), b"# init")?;
    let mut batch = crate::catalog_admin::Changes::default();
    batch.push_local(stage(
        root.path(),
        &lookup(root.path(), "library")?.unwrap(),
        false,
    )?);
    let package = root.path().join("plugins/library");
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let notify = entered.clone();
    let log = package.join("reload.log");
    let task = tokio::spawn(async move {
        batch
            .activate(|| async {
                fs::write(log, b"runtime")?;
                notify.notify_one();
                std::future::pending().await
            })
            .await
    });
    entered.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(managed_names(root.path())?.is_empty());
    assert!(!package.join("__init__.py").exists());
    assert_eq!(fs::read(package.join("reload.log"))?, b"runtime");
    stage(
        root.path(),
        &lookup(root.path(), "library")?.unwrap(),
        false,
    )?
    .accept();
    assert_eq!(fs::read(package.join("__init__.py"))?, b"# init");
    assert_eq!(fs::read(package.join("reload.log"))?, b"runtime");
    Ok(())
}

#[test]
fn cli_archive_keeps_its_pinned_path_and_updates_verified_contents_only() -> Result<()> {
    fn archive(path: &Path, contents: &[u8]) -> Result<()> {
        use flate2::{write::GzEncoder, Compression};
        let mut tar =
            tar::Builder::new(GzEncoder::new(fs::File::create(path)?, Compression::fast()));
        let mut entry = tar::Header::new_ustar();
        entry.set_size(contents.len() as u64);
        entry.set_mode(0o644);
        tar.append_data(&mut entry, "__init__.py", contents)?;
        tar.into_inner()?.finish()?;
        Ok(())
    }
    let instance = fixture()?;
    let root = instance.path();
    let outside = tempfile::tempdir()?;
    let source = outside.path().join("shared plugin.tar.gz");
    archive(&source, b"# v1")?;
    let offer = Offer::from_path(&source)?;
    assert_eq!(offer.name, "shared plugin");
    assert_eq!(offer.source, "local archive");
    stage(root, &offer, false)?.accept();
    packages::set_enabled(&root.join("plugins"), &offer.name, false)?;
    let installed = root.join("plugins/shared plugin.disabled");
    fs::write(installed.join("private.log"), b"private")?;
    fs::write(root.join("packages/shared plugin.py"), b"# unrelated")?;
    archive(&source, b"# v2")?;
    assert!(offer.artifact().is_err());
    let pinned = lookup(root, "shared plugin")?.unwrap();
    stage(root, &pinned, true)?.accept();
    assert_eq!(fs::read(installed.join("__init__.py"))?, b"# v2");
    assert_eq!(
        installed_artifact(root, &offer.name)?.unwrap(),
        pinned.artifact()?
    );
    assert_eq!(fs::read(installed.join("private.log"))?, b"private");
    assert!(lookup(root, source.to_str().unwrap()).is_err());
    fs::remove_file(source)?;
    assert!(lookup(root, &offer.name).is_err());
    assert_eq!(
        installed_artifact(root, &offer.name)?.unwrap(),
        PythonArtifact::Directory(BTreeMap::from([(
            "__init__.py".into(),
            Some(b"# v2".to_vec())
        )]))
    );
    Ok(())
}

#[test]
fn linked_files_and_runtime_directories_cannot_become_distribution_sources() -> Result<()> {
    let instance = fixture()?;
    let root = instance.path();
    let path = root.join("packages/example.py");
    fs::write(&path, b"# source")?;
    let offer = Offer::from_path(&path)?;
    let private = root.join("operator-file");
    fs::hard_link(&path, &private)?;
    assert!(offer.artifact().is_err());
    fs::remove_file(&private)?;
    stage(root, &offer, false)?.accept();
    let installed = root.join("plugins/example.py");
    fs::hard_link(&installed, &private)?;
    assert!(installed_artifact(root, "example").is_err());
    assert!(stage(root, &offer, true).is_err());
    fs::remove_file(private)?;
    let runtime = root.join("plugins/runtime");
    fs::create_dir(&runtime)?;
    fs::write(runtime.join("__init__.py"), b"# runtime")?;
    assert!(stage(root, &Offer::from_path(&runtime)?, false).is_err());
    Ok(())
}

#[test]
fn a_file_to_directory_update_with_new_runtime_data_refuses_destructive_rollback() -> Result<()> {
    let instance = fixture()?;
    let root = instance.path();
    let src = root.join("packages/test");
    fs::create_dir(&src)?;
    fs::write(src.join("__init__.py"), "# one")?;
    fs::write(src.join("payload"), "old file")?;
    let original = lookup(root, "test")?.unwrap();
    let other_instance = fixture()?;
    assert!(stage(other_instance.path(), &original, false).is_err());
    stage(root, &original, false)?.accept();
    fs::remove_file(src.join("payload"))?;
    fs::create_dir(src.join("payload"))?;
    fs::write(src.join("payload/new"), "new file")?;
    let update = lookup(root, "test")?.unwrap();
    let pending = stage(root, &update, true)?;
    let live = root.join("plugins/test/payload");
    fs::write(live.join("startup.log"), "private")?;
    assert!(pending.rollback().is_err());
    assert_eq!(fs::read(live.join("startup.log"))?, b"private");
    assert_eq!(fs::read(live.join("new"))?, b"new file");
    assert_eq!(
        installed_artifact(root, "test")?.unwrap(),
        update.artifact()?
    );
    Ok(())
}

#[test]
fn relocated_instance_keeps_explicit_paths_and_resolves_named_sources_relative_to_itself(
) -> Result<()> {
    let first = fixture()?;
    let second = fixture()?;
    for name in ["explicit", "named"] {
        let source = first.path().join(format!("packages/{name}.py"));
        fs::write(&source, b"# installed")?;
        let offer = if name == "explicit" {
            Offer::from_path(&source)?
        } else {
            lookup(first.path(), name)?.unwrap()
        };
        stage(first.path(), &offer, false)?.accept();
        for file in [format!("{name}.py"), Receipt::key(name)] {
            fs::copy(
                first.path().join("plugins").join(&file),
                second.path().join("plugins").join(file),
            )?;
        }
        fs::write(&source, b"# first instance source")?;
        fs::write(
            second.path().join(format!("packages/{name}.py")),
            b"# second instance source",
        )?;
    }
    assert_eq!(
        lookup(second.path(), "explicit")?.unwrap().artifact()?,
        PythonArtifact::File(b"# first instance source".to_vec())
    );
    assert_eq!(
        lookup(second.path(), "named")?.unwrap().artifact()?,
        PythonArtifact::File(b"# second instance source".to_vec())
    );
    Ok(())
}

#[test]
fn directory_that_replaces_a_verified_file_during_publication_stays_at_its_original_path(
) -> Result<()> {
    let root = fixture()?;
    let plugins = root.path().join("plugins");
    let slot = plugins.join("raced.py");
    fs::create_dir(&slot)?;
    fs::write(slot.join("operator.log"), b"private")?;
    // The plan was built while the slot still held the original regular file.
    let old = Tree::from([("raced.py".into(), Some(b"# original".to_vec()))]);
    assert!(LocalChange::publish(open_directory(&plugins)?, &old, &Tree::new()).is_err());
    assert_eq!(fs::read(slot.join("operator.log"))?, b"private");
    assert_eq!(fs::read_dir(&plugins)?.count(), 1);
    Ok(())
}

#[test]
fn selected_receipt_checks_do_not_authorize_a_different_or_corrupt_entry() -> Result<()> {
    let root = fixture()?;
    let root = root.path();
    fs::write(root.join("packages/target.py"), b"# selected owner")?;
    stage(root, &lookup(root, "target")?.unwrap(), false)?.accept();
    let corrupt = root.join("plugins").join(Receipt::key("other"));
    fs::write(&corrupt, b"invalid JSON")?;
    assert!(managed_names(root).is_err());
    assert!(is_managed(root, "target")?);
    assert!(is_managed(root, "other").is_err());
    assert!(!is_managed(root, "unknown")?);
    assert!(stage_remove(root, "other").is_err());
    fs::write(root.join("plugins/version.json"), b"{\"target\":1}")?;
    assert!(stage_remove(root, "target").is_err());
    assert!(root.join("plugins/target.py").exists());
    fs::remove_file(root.join("plugins/version.json"))?;
    let receipt = fs::read(root.join("plugins").join(Receipt::key("target")))?;
    let removal = stage_remove(root, "target")?.unwrap();
    removal.rollback()?;
    assert_eq!(
        fs::read(root.join("plugins").join(Receipt::key("target")))?,
        receipt
    );
    assert_eq!(fs::read(corrupt)?, b"invalid JSON");
    Ok(())
}

#[test]
#[ignore = "offline, repeated same-fixture stage/rollback benchmark"]
fn selected_remove_receipt_and_inventory_benchmark() -> Result<()> {
    use std::time::Instant;
    let root = fixture()?;
    let root = root.path();
    for i in 0..28 {
        let name = format!("peer_{i:02}");
        let dir = root.join("packages").join(&name);
        fs::create_dir(&dir)?;
        fs::write(dir.join("__init__.py"), b"# fixture, not executed")?;
        stage(root, &lookup(root, &name)?.unwrap(), false)?.accept();
        packages::set_enabled(&root.join("plugins"), &name, false)?;
    }
    fs::write(root.join("packages/selected.py"), b"# selected owner")?;
    stage(root, &lookup(root, "selected")?.unwrap(), false)?.accept();
    let versions: serde_json::Map<String, serde_json::Value> = (0..1_000)
        .map(|i| (format!("old_{i}"), serde_json::json!(1)))
        .collect();
    fs::write(
        root.join("plugins/version.json"),
        serde_json::to_vec(&versions)?,
    )?;
    let iterations = 31;
    let mut baseline = Vec::new();
    let mut optimized = Vec::new();
    for i in 0..iterations {
        for old in if i % 2 == 0 {
            [true, false]
        } else {
            [false, true]
        } {
            let start = Instant::now();
            let _selected = packages::find(&root.join("plugins"), "selected")?;
            if old {
                assert!(managed_names(root)?.contains("selected"));
                assert!(!pagermaid_catalog::local_versions(root)?.contains_key("selected"));
                assert!(!pagermaid_catalog::local_versions(root)?.contains_key("selected"));
            }
            let removal = stage_remove(root, "selected")?.unwrap();
            removal.rollback()?;
            let elapsed = start.elapsed();
            if old {
                baseline.push(elapsed);
            } else {
                optimized.push(elapsed);
            }
        }
    }
    baseline.sort();
    optimized.sort();
    println!("same fixture 28 disabled managed dirs + 1000 historical version rows, n={iterations}: old checks={:?}, new checks={:?}; receipt parses 30->1, historical index parses 3->1, rollback both", baseline[iterations/2], optimized[iterations/2]);
    Ok(())
}
