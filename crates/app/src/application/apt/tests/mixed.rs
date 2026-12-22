use super::*;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU8, Ordering};

const PLUGIN: &str = "services-test";

fn native_release(revision: u8) -> (String, Vec<u8>) {
    let version = format!("0.{revision}.0");
    let manifest = include_str!("../../../../../wasm/tests/fixtures/services/plugin.toml")
        .replace("0.1.0", &version);
    let mut component =
        include_bytes!("../../../../../wasm/tests/fixtures/services/plugin.wasm").to_vec();
    // The fixture guest's identify() export must return the same version as its manifest.
    let offset = component.windows(5).position(|s| s == b"0.1.0").unwrap();
    component[offset..offset + 5].copy_from_slice(version.as_bytes());
    (manifest, component)
}

fn mixed_response(path: &str, revision: u8) -> Option<Vec<u8>> {
    let py_row = |name| {
        json!({
            "name":name,"version":revision,"des_short":"from catalog","supported":true,
            "section":"fixture","maintainer":"owner","size":"tiny"
        })
    };
    Some(match path {
        "/first/list.json" | "/second/list.json" => {
            serde_json::to_vec(&json!({"list":[py_row("alpha"), py_row(PLUGIN)]})).unwrap()
        }
        "/first/alpha/main.py" => format!("# first release {revision}\n").into_bytes(),
        "/second/alpha/main.py" => format!("# second release {revision}\n").into_bytes(),
        "/empty/list.json" => br#"{"list":[]}"#.to_vec(),
        "/original/list.json" | "/other/list.json" => {
            let (manifest, wasm) = native_release(revision);
            serde_json::to_vec(&json!({"list":[py_row("beta"), {
                "name":PLUGIN,"version":format!("0.{revision}.0"),"des":"from release",
                "manifest_sha256":format!("{:x}", Sha256::digest(manifest.as_bytes())),
                "wasm_sha256":format!("{:x}", Sha256::digest(&wasm))
            }]}))
            .unwrap()
        }
        "/original/services-test/plugin.toml" | "/other/services-test/plugin.toml" => {
            native_release(revision).0.into_bytes()
        }
        "/original/services-test/plugin.wasm" | "/other/services-test/plugin.wasm" => {
            native_release(revision).1
        }
        _ => return None,
    })
}

fn apt<'a>(runtime: &'a Runtime, event: &'a Event) -> Result<Apt<'a>> {
    Ok(Apt {
        runtime,
        event,
        catalog: Catalog::new(runtime.root())?,
        lang: Language::default(),
        prefix: ",",
        spelling: "apt",
    })
}

#[tokio::test]
async fn mixed_updates_keep_origin_state_and_generation_through_rollback_and_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let revision = Arc::new(AtomicU8::new(1));
    let counter = revision.clone();
    let reads = Arc::new(AtomicU8::new(0));
    let original_reads = reads.clone();
    let (base, server) = serve(move |path| {
        if path == "/original/list.json" {
            original_reads.fetch_add(1, Ordering::SeqCst);
        }
        mixed_response(path, counter.load(Ordering::SeqCst))
    })
    .await?;
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/first/'\nplugin_sources:\n  pyro: '{base}/first/'\n  modify: '{base}/second/'\n"
    ))?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    let ev = event(",apt update");
    let first = apt(&runtime, &ev)?;
    let original = format!("{base}/original");
    assert!(first
        .sources(&["add", &format!("{base}/empty")])
        .await?
        .as_str()
        .contains("Invalid"));
    assert!(first
        .sources(&["add", &original])
        .await?
        .as_str()
        .contains("Added"));

    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let manager = apt(&runtime, &ev)?;
    let url = format!("{original}/");
    assert!(manager.catalog.sources().iter().any(|s| s.url() == url));
    assert!(manager.catalog.native_sources().contains(&url));
    assert_eq!(
        available::source_urls(&manager.catalog)
            .iter()
            .filter(|s| *s == &url)
            .count(),
        1
    );
    let search = manager.search("^SERVICES-TEST$").await?;
    assert_eq!(search.as_str().matches("services-test /").count(), 1);
    assert!(search.as_str().contains("from release"));
    assert!(manager.show(PLUGIN).await?.as_str().contains(&original));
    assert!(manager
        .show("alpha")
        .await?
        .as_str()
        .contains(&format!("{base}/first/")));
    assert!(manager
        .install_locked(&[PLUGIN, "alpha"], false)
        .await?
        .as_str()
        .contains("Installed"));
    assert_eq!(manager.export().await?, ",apt install alpha services-test");
    let document = crate::package_exchange::export(root, &manager.catalog, PLUGIN).await?;
    assert_eq!(document.filename, "services-test.tar.gz");
    manager.change_local(PLUGIN, "apt.remove").await?;
    assert!(manager
        .install_snapshot(&document.filename, b"not an archive".to_vec())
        .await
        .is_err());
    assert!(!root.join("plugins/services-test").exists());
    manager
        .install_snapshot(&document.filename, document.bytes.clone())
        .await?;
    for name in [PLUGIN, "alpha"] {
        manager.change_local(name, "apt.disable").await?;
    }
    runtime.start_plugins().await?;
    let generation = runtime.generation().await?;
    let dir = root.join("plugins");
    let wasm = dir.join("services-test.disabled/plugin.wasm");
    let receipt = dir.join("services-test.disabled/.rustmaid-apt.json");
    let python = dir.join("alpha.py.disabled");
    let versions = dir.join("version.json");
    let snapshots = || -> Result<_> {
        Ok((
            fs::read(&wasm)?,
            fs::read(&receipt)?,
            fs::read(&python)?,
            fs::read(&versions)?,
        ))
    };
    let prior = snapshots()?;
    revision.store(2, Ordering::SeqCst);
    let next = apt(&runtime, &ev)?;
    let reads_before_upload = reads.load(Ordering::SeqCst);
    let shared = crate::package_exchange::export(root, &next.catalog, PLUGIN).await?;
    assert_eq!(
        shared.bytes, document.bytes,
        "share the disabled installed revision"
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        reads_before_upload,
        "receipt-backed upload contacted the origin"
    );

    let mut changes = Changes::default();
    for name in [PLUGIN, "alpha"] {
        assert!(available::stage(root, &next.catalog, name, true, &mut changes).await?);
    }
    assert_ne!(snapshots()?, prior);
    let (entered, wait) = tokio::sync::oneshot::channel();
    let activating = tokio::spawn(changes.activate(move || async move {
        entered.send(()).unwrap();
        std::future::pending::<Result<()>>().await
    }));
    wait.await?;
    activating.abort();
    assert!(activating.await.unwrap_err().is_cancelled());
    assert_eq!(snapshots()?, prior);

    // A strict reload fails on this unrelated, untracked active file. The
    // previous generation and both disabled versions must remain available.
    let broken = dir.join("broken.py");
    fs::write(&broken, "raise RuntimeError('reject this generation')\n")?;
    assert!(next.update_all().await.is_err());
    assert_eq!(snapshots()?, prior);
    assert!(Arc::ptr_eq(&generation, &runtime.generation().await?));
    fs::remove_file(broken)?;
    assert!(next
        .update_all()
        .await?
        .as_str()
        .contains("Updated: alpha, services-test"));
    let upgraded = snapshots()?;
    assert_eq!(upgraded.0, native_release(2).1);
    assert_eq!(upgraded.2, b"# first release 2\n");
    assert!(!dir.join("services-test").exists() && !dir.join("alpha.py").exists());
    let generation = runtime.generation().await?;
    let localized = Apt {
        lang: Language::load(root, Some("zh-cn")),
        catalog: next.catalog.clone(),
        ..next
    };
    let current = ev.formatted_response(localized.update_all().await?);
    assert!(!current.text.contains("**"));
    assert_eq!(
        spans(&current, "bold"),
        [localized.title(), "没有需要更新的插件。"]
    );
    runtime.dispatch(event(",apt update")).await?;
    assert_eq!(rpc.0.lock().unwrap().len(), 1);
    assert!(Arc::ptr_eq(&generation, &runtime.generation().await?));

    fs::write(&python, "# private edits\n")?;
    assert!(next
        .install_locked(&["alpha"], true)
        .await?
        .as_str()
        .contains("failed"));
    assert_eq!(fs::read(&python)?, b"# private edits\n");
    fs::write(&python, &upgraded.2)?;
    assert!(next
        .sources(&["add", &format!("{base}/other")])
        .await?
        .as_str()
        .contains("Added"));
    assert!(next
        .sources(&["del", &original])
        .await?
        .as_str()
        .contains("Removed"));
    revision.store(3, Ordering::SeqCst);
    let switched = apt(&runtime, &ev)?;
    // Alpha stages first. Losing the installed package's source rolls it back
    // even though a newly approved source advertises an identical newer name.
    let failed = switched.update_all().await?;
    assert!(failed.as_str().contains("failed") && failed.as_str().contains(PLUGIN));
    assert_eq!(snapshots()?, upgraded);
    assert!(Arc::ptr_eq(&generation, &runtime.generation().await?));
    assert!(switched
        .install_locked(&["absent"], true)
        .await?
        .as_str()
        .contains("failed"));

    let sibling = dir.join("services-test.py.disabled");
    fs::write(&sibling, "# separately installed file\n")?;
    assert_eq!(switched.status().await?.as_str().matches(PLUGIN).count(), 1);
    switched.change_local(PLUGIN, "apt.remove").await?;
    assert!(!dir.join("services-test.disabled").exists());
    assert_eq!(fs::read(sibling)?, b"# separately installed file\n");

    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn settings_and_source_mutations_require_the_original_owner_command() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let instance = Instance::open(temp.path())?;
    let (base, server) = mock_feed().await?;
    let extra = format!("{base}/extra");
    fs::write(
        temp.path().join("plugins/manual.py.disabled"),
        "# owner package\n",
    )?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let generation = runtime.generation().await?;
    let endpoint = WorkerEndpoint {
        worker_updates: generation.worker_updates.clone(),
        runtime: Arc::downgrade(&runtime),
        account: rpc.clone(),
    };
    let pin = |text| {
        runtime
            .deliveries
            .pin(Arc::new(event(text)), generation.clone())
    };
    let unrelated = pin(",apt status")?;
    assert!(endpoint
        .invoke(command(unrelated.id, "apt_source", &["add", &extra], false))
        .await
        .is_err());
    assert!(endpoint
        .invoke(command(
            unrelated.id,
            "apt.setting",
            &["manual", "label"],
            false
        ))
        .await
        .is_err());
    assert!(rpc.0.lock().unwrap().is_empty());
    let add = pin(&format!(",apt source add {extra}"))?;
    assert!(endpoint
        .invoke(command(add.id, "apt_source", &["del", &extra], false))
        .await
        .is_err());
    let add_source = command(add.id, "apt_source", &["add", &extra], false);
    endpoint.invoke(add_source.clone()).await?;
    endpoint.invoke(add_source).await?;
    assert!(available::source_urls(&Catalog::new(temp.path())?).contains(&format!("{extra}/")));
    runtime
        .dispatch(event(",apt setting manual label **two** `words`"))
        .await?;
    runtime.dispatch(event(",apt setting manual label")).await?;
    runtime
        .dispatch(event(",apt setting manual label --unset"))
        .await?;
    assert_eq!(
        crate::plugin_settings::execute(temp.path(), "manual", "label", None, false)?,
        Value::Null
    );
    {
        let edits = rpc.0.lock().unwrap();
        assert_eq!(edits.len(), 4);
        assert_eq!(edits[2].text, r#""**two** `words`""#);
        assert_eq!(edits[2].extra, json!({"topic_id":2}));
    }
    drop(add);
    drop(unrelated);
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn owner_can_manage_cli_python_files_and_directories_without_touching_ambiguous_names(
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let directory = root.join("plugins");
    let source = root.join("library");
    fs::create_dir(&source)?;
    fs::write(source.join("__init__.py"), "from .commands import hello\n")?;
    fs::write(source.join("commands.py"), "hello = 'world'\n")?;
    // Reproduce a directory installed before apt kept a distribution receipt.
    let installed = directory.join("library");
    fs::create_dir(&installed)?;
    for filename in ["__init__.py", "commands.py"] {
        fs::copy(source.join(filename), installed.join(filename))?;
    }
    let flat = root.join("flat.py");
    fs::write(&flat, "# plain file\n")?;
    fs::copy(&flat, directory.join("flat.py"))?;
    let runtime = Runtime::open(instance, None, Arc::new(Mock::default()))?;
    let ev = event(",apt status");
    let manager = apt(&runtime, &ev)?;
    for name in ["library", "flat"] {
        manager.change_local(name, "apt.disable").await?;
        assert!(!packages::find(&directory, name)?.enabled);
        manager.change_local(name, "apt.enable").await?;
        assert!(packages::find(&directory, name)?.enabled);
    }
    let collision = directory.join("library.py.disabled");
    fs::write(&collision, "# unrelated package\n")?;
    assert_eq!(
        manager.change_local("library", "apt.remove").await?,
        manager.not_installed()
    );
    assert!(directory.join("library/commands.py").is_file() && collision.is_file());
    fs::remove_file(&collision)?;
    manager.change_local("library", "apt.remove").await?;
    manager.change_local("flat", "apt.remove").await?;
    assert!(packages::discover(&directory)?.is_empty());
    assert_eq!(fs::read(source.join("commands.py"))?, b"hello = 'world'\n");
    assert_eq!(fs::read(flat)?, b"# plain file\n");
    Ok(())
}

#[tokio::test]
async fn chat_reports_activation_failure_without_worker_diagnostics_or_local_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let instance = Instance::open(temp.path())?;
    let dir = temp.path().join("plugins/broken.disabled");
    fs::create_dir(&dir)?;
    fs::write(dir.join("plugin.toml"), "private_manifest_fragment = 123")?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    runtime.dispatch(event(",apt enable broken")).await?;
    assert!(dir.join("plugin.toml").is_file());
    {
        let actions = rpc.0.lock().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].text, failure_notice("apt.enable"));
        assert!(
            !actions[0].text.contains("private_manifest")
                && !actions[0].text.contains("plugin.toml")
        );
    }
    runtime.close_plugins().await?;
    Ok(())
}

#[tokio::test]
async fn upload_refuses_a_log_from_the_original_distribution_in_every_chat() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let instance = Instance::open(root)?;
    let source = root.join("packages/library.disabled");
    fs::create_dir_all(source.join("resources"))?;
    fs::write(source.join("__init__.py"), b"# distribution\n")?;
    fs::write(source.join("resources/player.log"), b"private log content")?;
    let offer = local_apt::Offer::from_path(&source)?;
    local_apt::stage(root, &offer, false)?.accept();
    assert!(root
        .join("plugins/library.disabled/resources/player.log")
        .is_file());

    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    for chat_id in [3, -7] {
        let mut request = event(",apt upload library");
        request.chat_id = chat_id;
        request.topic_id = None;
        runtime.dispatch(request).await?;
    }
    {
        let actions = rpc.0.lock().unwrap();
        assert_eq!(actions.len(), 2);
        for (action, chat_id) in actions.iter().zip([3, -7]) {
            assert_eq!(action.chat_id, chat_id);
            assert_eq!(action.op, "edit");
            assert_eq!(
                action.text,
                crate::package_exchange::PrivatePackageFile.to_string()
            );
        }
    }
    runtime.close_plugins().await?;
    Ok(())
}

#[tokio::test]
async fn local_distributions_round_trip_documents_update_in_place_and_keep_private_data(
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let (base, server) = mock_feed().await?;
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/pyro/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    let dist = root.join("packages");
    let library = dist.join("same");
    fs::create_dir_all(&library)?;
    fs::write(library.join("__init__.py"), "version = 1\n")?;
    let program = dist.join("script.py");
    fs::write(&program, "version = 1\n")?;
    for path in [&library, &program] {
        let offer = local_apt::Offer::from_path(path)?;
        local_apt::stage(root, &offer, false)?.accept();
    }
    let runtime = Runtime::open(instance, None, Arc::new(Mock::default()))?;
    let ev = event(",apt update");
    let manager = apt(&runtime, &ev)?;
    assert_eq!(manager.export().await?, ",apt install same script");
    for (name, filename) in [("same", "same.tar.gz"), ("script", "script.py")] {
        let package = crate::package_exchange::export(root, &manager.catalog, name).await?;
        assert_eq!(package.filename, filename);
        manager.change_local(name, "apt.remove").await?;
        assert!(!local_apt::managed_names(root)?.contains(name));
        manager.install_snapshot(filename, package.bytes).await?;
        assert!(local_apt::managed_names(root)?.contains(name));
        manager.change_local(name, "apt.disable").await?;
    }
    fs::write(&program, "version = 2\n")?;
    fs::write(library.join("__init__.py"), "version = 2\n")?;
    assert!(manager.update_all().await?.as_str().contains("Updated"));
    let disabled = root.join("plugins/same.disabled");
    let script = root.join("plugins/script.py.disabled");
    assert_eq!(fs::read(disabled.join("__init__.py"))?, b"version = 2\n");
    assert_eq!(fs::read(&script)?, b"version = 2\n");
    fs::rename(&library, root.join("unavailable"))?;
    assert_eq!(manager.export().await?, ",apt install script");
    let unavailable = manager.update_all().await?;
    assert!(unavailable.as_str().contains("failed") && unavailable.as_str().contains("same"));
    assert!(!root.join("plugins/same.py").exists());
    let private = disabled.join("user-state.txt");
    fs::write(&private, "keep this state")?;
    manager.change_local("same", "apt.remove").await?;
    assert_eq!(fs::read(private)?, b"keep this state");
    assert!(!disabled.join("__init__.py").exists());
    assert_eq!(fs::read(&script)?, b"version = 2\n");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn install_adds_the_preferred_offer_while_update_and_remove_follow_the_installed_winner(
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let legacy = root.join("plugins/ping.py");
    fs::write(&legacy, "# my original plugin\n")?;
    let runtime = Runtime::open(instance, None, Arc::new(Mock::default()))?;
    let ev = event(",apt install ping");
    let manager = apt(&runtime, &ev)?;
    let before = manager.install_locked(&["ping"], true).await?;
    assert!(before.as_str().contains("failed"));
    assert_eq!(fs::read(&legacy)?, b"# my original plugin\n");
    let native = root.join("plugins/ping");
    assert!(!native.exists());
    manager.install_locked(&["ping"], false).await?;
    assert!(native.join("plugin.toml").is_file());
    assert!(manager
        .install_locked(&["ping"], true)
        .await?
        .as_str()
        .contains("current"));
    assert_eq!(manager.status().await?.as_str().matches("ping").count(), 1);
    manager.change_local("ping", "apt.disable").await?;
    assert!(root.join("plugins/ping.disabled/plugin.toml").is_file() && legacy.is_file());
    manager.change_local("ping", "apt.remove").await?;
    assert_eq!(fs::read(legacy)?, b"# my original plugin\n");
    Ok(())
}
