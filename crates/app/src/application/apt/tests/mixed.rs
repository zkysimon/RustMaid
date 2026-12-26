use super::*;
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
        effects: Arc::new(tokio::sync::RwLock::new(true)),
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
    assert!(endpoint
        .invoke(command(unrelated.id, "apt_source", &["prefer", "2"], false))
        .await
        .is_err());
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
        manager
            .change_local("library", "apt.remove")
            .await?
            .as_str(),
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
    let language = runtime.builtins.services().language()?;
    {
        let actions = rpc.0.lock().unwrap();
        assert_eq!(actions.len(), 2);
        for (action, chat_id) in actions.iter().zip([3, -7]) {
            assert_eq!(action.chat_id, chat_id);
            assert_eq!(action.op, "edit");
            assert_eq!(
                action.text,
                language.text(
                    "apt_private_file",
                    &crate::package_exchange::PrivatePackageFile.to_string()
                )
            );
            assert!(!action.text.contains("player.log"));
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
    assert_eq!(
        unavailable.as_str(),
        manager.install_locked(&["script"], true).await?.as_str()
    );
    assert_eq!(fs::read(disabled.join("__init__.py"))?, b"version = 2\n");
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
async fn manual_python_package_survives_reinstall_and_skips_updates_without_an_origin() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let legacy = root.join("plugins/manual.py");
    fs::write(&legacy, "# my original plugin\n")?;
    let old = root.join("plugins/manual");
    fs::create_dir(&old)?;
    fs::write(old.join("plugin.toml"), "retired")?;
    let runtime = Runtime::open(instance, None, Arc::new(Mock::default()))?;
    let ev = event(",apt install manual");
    let manager = apt(&runtime, &ev)?;
    let mut expected = manager.heading();
    expected.push("\n");
    manager.push_no_updates(&mut expected);
    assert_eq!(
        manager.install_locked(&["manual"], true).await?.as_str(),
        expected.as_str()
    );
    assert!(manager
        .install_locked(&["manual"], false)
        .await?
        .as_str()
        .contains("manual"));
    assert_eq!(fs::read(&legacy)?, b"# my original plugin\n");
    manager.change_local("manual", "apt.disable").await?;
    manager.change_local("manual", "apt.remove").await?;
    assert_eq!(fs::read(old.join("plugin.toml"))?, b"retired");
    Ok(())
}

#[tokio::test]
async fn owner_can_prefer_a_listed_feed_by_number_or_url_and_reset_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let (base, server) = mock_feed().await?;
    let primary = format!("{base}/pyro/");
    let secondary = format!("{base}/modify/");
    fs::write(root.path().join("data/config.yml"), format!(
        "application_language: en\ngit_source: '{primary}'\nplugin_sources: {{pyro: '{primary}', modify: '{secondary}'}}\n"
    ))?;
    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, None, rpc.clone())?;
    runtime.start_plugins().await?;
    let send = |args: &'static str| {
        let runtime = runtime.clone();
        let rpc = rpc.clone();
        async move {
            runtime.dispatch(event(&format!("-apt {args}"))).await?;
            let reply = rpc.0.lock().unwrap().pop().context("missing edit")?;
            Ok::<_, anyhow::Error>(reply)
        }
    };
    let initial = send("source list").await?;
    assert_eq!(
        spans(&initial, "text_link"),
        [primary.clone(), secondary.clone()]
    );
    assert!(initial.text.contains("-apt source prefer"));
    assert!(send("show same").await?.text.contains(&primary));
    assert!(send("source prefer 2").await?.text.contains(&secondary));
    let reordered = send("source list").await?;
    assert!(reordered.text.contains(&format!("1. ★ {secondary}")));
    assert_eq!(
        spans(&reordered, "text_link"),
        [secondary.clone(), primary.clone()]
    );
    assert!(send("show same").await?.text.contains(&secondary));
    for args in [
        "source prefer 0",
        "source prefer 3",
        "source prefer https://unknown.invalid/",
    ] {
        assert!(send(args).await?.text.contains("listed source"));
    }
    assert_eq!(
        Catalog::new(root.path())?.preferred_source(),
        Some(secondary.as_str())
    );
    runtime
        .dispatch(event(&format!("-apt source prefer {base}/pyro")))
        .await?;
    assert_eq!(
        Catalog::new(root.path())?.preferred_source(),
        Some(primary.as_str())
    );
    assert!(send("source prefer default")
        .await?
        .text
        .contains("restored"));
    assert!(Catalog::new(root.path())?.preferred_source().is_none());
    assert!(!send("source list").await?.text.contains('★'));
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}
