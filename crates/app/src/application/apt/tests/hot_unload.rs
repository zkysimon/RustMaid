//! Exercise the owner-routed Telegram apt command, not a direct file helper.
use super::*;
use std::path::Path;

#[cfg(unix)]
fn protocol_worker(root: &Path, mode: &str, dialect: &str) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let worker = root.join("fixture_worker");
    let script = r#"#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
root=Path(sys.argv[2])
mode='__MODE__'
dialect='__DIALECT__'
opens=0
with (root/'worker-starts').open('a') as f: print(os.getpid(),file=f)
def trace(name):
    with (root/'worker.trace').open('a') as f: print(name,file=f)
def send(obj):
    print(json.dumps(obj),flush=True)
send({'type':'ready','generation_host_v1':True,'registrations':[]})
for line in sys.stdin:
    req=json.loads(line); typ=req['type']; id=req['id']
    base={'type':'result','id':id,'actions':[],'stop':False}
    if typ=='open_generation':
        opens+=1
        trace('open')
        if mode=='delayed' and opens==2: time.sleep(0.5)
        rows=[{'plugin':p.stem,'handler':str(i),'dialect':dialect,
            'command':p.stem,'kind':'message','sudo':False}
          for i,p in enumerate(sorted((root/'plugins').glob('*.py')))]
        issues=[]
        if mode=='invalid' and opens==2:
            issues=[{'family':'legacy','plugin':'keep','error':'fixture candidate failed'}]
        base['generation_ready']={'type':'ready','registrations':rows,
            'issues':issues,'reload_hooks':True,'reload_transaction_v2':True}
    elif typ=='close_generation':
        trace('close')
    elif typ=='lifecycle':
        trace(req['phase'])
        base['generation']=req['generation']
    elif typ in ('dispatch','observe','ping'):
        if typ=='dispatch': trace('dispatch')
        if 'generation' in req: base['generation']=req['generation']
    else:
        raise AssertionError('unexpected '+typ)
    send(base)
"#
    .replace("__MODE__", mode)
    .replace("__DIALECT__", dialect);
    fs::write(root.join("fixture_worker.py"), script)?;
    fs::write(&worker, "#!/bin/sh\nunset PYTHONHOME PYTHONPATH VIRTUAL_ENV\nexec python3 \"$2/fixture_worker.py\" \"$@\"\n")?;
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
    Ok(worker)
}

#[cfg(unix)]
#[tokio::test]
async fn routed_remove_reloads_all_and_fences_old_route_snapshots() -> Result<()> {
    for dialect in ["modify", "pyro"] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let file = root.path().join("plugins/target.py");
        fs::write(&file, "pass\n")?;
        fs::write(root.path().join("plugins/keep.py"), "pass\n")?;
        let worker = protocol_worker(root.path(), "success", dialect)?;
        let transport = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(&worker), transport)?;
        runtime.start_plugins().await?;
        let before = runtime.generation().await?;
        runtime.dispatch(event(",apt remove target")).await?;
        let after = runtime.generation().await?;
        assert!(!Arc::ptr_eq(&before.extensions, &after.extensions));
        assert!(before.extensions.shares_worker(&after.extensions));
        assert!(!after.registrations.iter().any(|r| r["plugin"] == "target"));
        assert!(after.registrations.iter().any(|r| r["plugin"] == "keep"));
        assert!(!file.exists());
        let pinned_event = event(",target");
        assert!(runtime
            .deliveries
            .pin(Arc::new(pinned_event), before.clone())
            .is_err());
        let trace = fs::read_to_string(root.path().join("worker.trace"))?;
        assert!(
            trace.starts_with("open\nreload_check\nreload_pre\nopen\nreload_retire\nreloaded\n"),
            "{trace}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("worker-starts"))?
                .lines()
                .count(),
            1
        );
        runtime.close_plugins().await?;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_delivery_does_not_split_worker_and_catalog_commit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let file = root.path().join("plugins/target.py");
    fs::write(&file, "pass\n")?;
    let worker = protocol_worker(root.path(), "delayed", "modify")?;
    let runtime = Runtime::open(instance, Some(&worker), Arc::new(Mock::default()))?;
    runtime.start_plugins().await?;
    let old = runtime.generation().await?;
    let running = runtime.clone();
    let call = tokio::spawn(async move { running.dispatch(event(",apt remove target")).await });
    let trace = root.path().join("worker.trace");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fs::read_to_string(&trace)
            .unwrap_or_default()
            .matches("open")
            .count()
            < 2
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _guard = runtime.reload_lock.lock().await;
            let current = runtime.generation().await?;
            if !current
                .registrations
                .iter()
                .any(|r| r["plugin"] == "target")
            {
                assert!(old.extensions.shares_worker(&current.extensions));
                assert!(!file.exists());
                break Ok::<(), anyhow::Error>(());
            }
            drop(_guard);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    runtime.close_plugins().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rejected_generation_rolls_back_removal_and_recovers_same_host() -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let file = root.path().join("plugins/target.py");
    fs::write(&file, "pass\n")?;
    fs::write(root.path().join("plugins/keep.py"), "pass\n")?;
    let worker = protocol_worker(root.path(), "invalid", "modify")?;
    let transport = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, Some(&worker), transport.clone())?;
    runtime.start_plugins().await?;
    let old = runtime.generation().await?;
    runtime.dispatch(event(",apt remove target")).await?;
    assert_eq!(fs::read_to_string(&file)?, "pass\n");
    let recovered = runtime.generation().await?;
    assert!(!Arc::ptr_eq(&old.extensions, &recovered.extensions));
    assert!(old.extensions.shares_worker(&recovered.extensions));
    assert!(recovered
        .registrations
        .iter()
        .any(|r| r["plugin"] == "target"));
    let trace = fs::read_to_string(root.path().join("worker.trace"))?;
    assert_eq!(trace.matches("reload_pre").count(), 1, "{trace}");
    assert_eq!(trace.matches("reload_retire").count(), 1, "{trace}");
    assert_eq!(trace.matches("reloaded").count(), 1, "{trace}");
    let replies = transport.0.lock().unwrap();
    assert_eq!(
        replies.last().unwrap().text,
        failure_notice("apt.remove", &runtime.builtins.services().language()?)
    );
    drop(replies);
    runtime.close_plugins().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the rebuilt legacy host and pinned Python SDKs"]
async fn routed_hot_remove_and_disable_with_real_legacy_sdk() -> Result<()> {
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let plugins = root.path().join("plugins");
    fs::write(
        root.path().join("data/plugin_dialects.json"),
        r#"{"first":"modify","second":"pyro","keep":"modify"}"#,
    )?;
    for name in ["first", "second", "keep"] {
        fs::write(plugins.join(format!("{name}.py")), format!(
            "from pagermaid.listener import listener\n@listener(command={name:?})\nasync def cmd(message): pass\n"))?;
    }
    let runtime = Runtime::open(instance, Some(Path::new(&host)), Arc::new(Mock::default()))?;
    runtime.start_plugins().await?;
    // Ready advertises the route table before the async startup hook is done.
    // A real command waits for that startup task, so test the steady-state fast
    // path rather than racing the deliberately unsupported startup transition.
    runtime.dispatch(event(",keep")).await?;
    let initial = runtime.generation().await?;
    runtime.dispatch(event(",apt remove first")).await?;
    let after_remove = runtime.generation().await?;
    assert!(initial.extensions.shares_worker(&after_remove.extensions));
    assert!(!plugins.join("first.py").exists());
    assert!(!after_remove
        .registrations
        .iter()
        .any(|r| r["plugin"] == "first"));
    runtime.dispatch(event(",apt disable second")).await?;
    let after_disable = runtime.generation().await?;
    assert!(initial.extensions.shares_worker(&after_disable.extensions));
    assert!(plugins.join("second.py.disabled").exists());
    assert!(!after_disable
        .registrations
        .iter()
        .any(|r| r["plugin"] == "second"));
    assert!(after_disable
        .registrations
        .iter()
        .any(|r| r["plugin"] == "keep"));
    runtime.dispatch(event(",keep")).await?;
    runtime.close_plugins().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires rebuilt legacy host and pinned Python SDKs"]
async fn routed_reconcile_install_update_enable_and_named_reload() -> Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering};
    let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    for dialect in ["modify", "pyro"] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let plugins = root.path().join("plugins");
        let source = |command: &str| {
            format!(
            "from pagermaid.listener import listener\n@listener(command={command:?})\nasync def cmd(message): pass\n")
        };
        fs::write(plugins.join("keep.py"), source("keep"))?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            format!(r#"{{"keep":"{dialect}","target":"{dialect}"}}"#),
        )?;
        let version = Arc::new(AtomicU8::new(1));
        let revision = version.clone();
        let (base, server) = serve(move |path| {
            let n = revision.load(Ordering::Acquire);
            match path {
                "/modify/list.json" | "/pyro/list.json" => Some(serde_json::to_vec(&json!({"list":[{
                    "name":"target","version":n,"des_short":"fixture","supported":true,
                    "section":"fixture","maintainer":"owner","size":"tiny"
                }]})).unwrap()),
                "/modify/target/main.py" | "/pyro/target/main.py" => Some(if n == 3 {
                    b"def malformed(".to_vec()
                } else {
                    format!("from pagermaid.listener import listener\n@listener(command='target{n}')\nasync def cmd(message): pass\n").into_bytes()
                }),
                _ => None,
            }
        }).await?;
        fs::write(root.path().join("data/config.yml"),format!(
            "git_source: '{base}/{dialect}/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
        let rpc = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(Path::new(&host)), rpc.clone())?;
        runtime
            .builtins
            .services()
            .update_prefixes("add", &["-".into()])?;
        runtime.start_plugins().await?;
        runtime.dispatch(event("-keep")).await?;
        let initial = runtime.generation().await?;
        runtime.dispatch(event("-apt install target")).await?;
        let installed = runtime.generation().await?;
        assert!(
            initial.extensions.shares_worker(&installed.extensions),
            "install restarted {dialect}"
        );
        assert!(installed
            .registrations
            .iter()
            .any(|r| r["command"] == "target1"));
        version.store(2, Ordering::Release);
        runtime.dispatch(event("-apt update target")).await?;
        let updated = runtime.generation().await?;
        assert!(
            initial.extensions.shares_worker(&updated.extensions),
            "update restarted {dialect}"
        );
        assert!(updated
            .registrations
            .iter()
            .any(|r| r["command"] == "target2"));
        assert!(!updated
            .registrations
            .iter()
            .any(|r| r["command"] == "target1"));
        let stale_event = event("-target1");
        assert!(runtime
            .deliveries
            .pin(Arc::new(stale_event), installed.clone())
            .is_err());

        version.store(3, Ordering::Release);
        let old_bytes = fs::read(plugins.join("target.py"))?;
        runtime.dispatch(event("-apt update target")).await?;
        assert!(updated
            .extensions
            .shares_worker(&runtime.generation().await?.extensions));
        assert_eq!(fs::read(plugins.join("target.py"))?, old_bytes);

        // Managed bytes remain verified on catalog update. Here an explicit
        // owner file edit is separate from the catalog and must be reloadable.
        fs::write(plugins.join("keep.py"), source("renamed_keep"))?;
        runtime.dispatch(event("-reload keep")).await?;
        let named = runtime.generation().await?;
        assert!(initial.extensions.shares_worker(&named.extensions));
        assert!(named
            .registrations
            .iter()
            .any(|r| r["command"] == "renamed_keep"));
        let before_unknown = runtime.generation().await?;
        runtime.dispatch(event("-reload nonexistent")).await?;
        assert!(Arc::ptr_eq(&before_unknown, &runtime.generation().await?));
        runtime.dispatch(event("-apt disable target")).await?;
        assert!(initial
            .extensions
            .shares_worker(&runtime.generation().await?.extensions));
        runtime.dispatch(event("-apt enable target")).await?;
        assert!(initial
            .extensions
            .shares_worker(&runtime.generation().await?.extensions));
        assert!(runtime
            .registered()
            .await
            .iter()
            .any(|r| r["command"] == "target2"));
        runtime.dispatch(event("-apt remove target")).await?;
        assert!(initial
            .extensions
            .shares_worker(&runtime.generation().await?.extensions));
        assert!(!plugins.join("target.py").exists());
        runtime.dispatch(event("-reload")).await?;
        assert!(initial
            .extensions
            .shares_worker(&runtime.generation().await?.extensions));
        runtime.close_plugins().await?;
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn standalone_reload_help_prefix_alias_and_unknown_name() -> Result<()> {
    for language in ["en", "zh-cn", "zh-tw", "ja"] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        fs::write(
            root.path().join("data/config.yml"),
            format!("application_language: {language}\n"),
        )?;
        let rpc = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, None, rpc.clone())?;
        runtime
            .builtins
            .services()
            .update_prefixes("add", &["-".into()])?;
        runtime.start_plugins().await?;
        runtime.dispatch(event("-help reload")).await?;
        let lang = runtime.builtins.services().language()?;
        let help = rpc.0.lock().unwrap().last().unwrap().text.clone();
        assert!(
            help.contains(&format!(
                "-reload {}",
                lang.text("reload_parameters", "[name]")
            )),
            "{help}"
        );
        assert!(
            help.contains(lang.text(
                "reload_des",
                "Reload all plugins, or reload one installed plugin."
            )),
            "{help}"
        );
        let old = runtime.generation().await?;
        runtime.dispatch(event("-apt reload")).await?;
        assert!(Arc::ptr_eq(&old, &runtime.generation().await?));
        assert!(!runtime
            .registered()
            .await
            .iter()
            .any(|r| r["parent"] == "apt" && r["command"] == "reload"));
        runtime.dispatch(event("-reload unknown_fixture")).await?;
        assert!(Arc::ptr_eq(&old, &runtime.generation().await?));
        runtime.dispatch(event("-reload")).await?;
        assert!(!Arc::ptr_eq(&old, &runtime.generation().await?));
        runtime
            .builtins
            .services()
            .set_alias("reload", "refresh_fixture")?;
        runtime.dispatch(event("-help refresh_fixture")).await?;
        let alias_help = rpc.0.lock().unwrap().last().unwrap().text.clone();
        assert!(alias_help.contains("-refresh_fixture"), "{alias_help}");
        let before_alias = runtime.generation().await?;
        runtime.dispatch(event("-refresh_fixture")).await?;
        assert!(!Arc::ptr_eq(&before_alias, &runtime.generation().await?));
        runtime.close_plugins().await?;
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn install_update_remove_receipts_match_in_all_languages() -> Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering};
    for (locale, installed, updated, removed) in [
        ("en", "Installed", "Updated", "Removed"),
        ("zh-cn", "安装成功", "更新成功", "卸载成功"),
        ("zh-tw", "安裝成功", "更新成功", "解除安裝成功"),
        ("ja", "インストールしました", "更新しました", "削除しました"),
    ] {
        let root = tempfile::tempdir()?;
        let path = root.path();
        let instance = Instance::open(path)?;
        let revision = Arc::new(AtomicU8::new(1));
        let source = revision.clone();
        let (base,server)=serve(move |request| {
            let v=source.load(Ordering::Acquire);
            match request {
                "/modify/list.json"|"/pyro/list.json"=>Some(serde_json::to_vec(&json!({"list":[{"name":"target","version":v,"des_short":"fixture","supported":true,"section":"fixture","maintainer":"owner","size":"tiny"}]})).unwrap()),
                "/modify/target/main.py"=>Some(format!("# fixture version {v}\n").into_bytes()),
                _=>None,
            }
        }).await?;
        fs::write(path.join("data/config.yml"),format!(
            "application_language: {locale}\ngit_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"))?;
        fs::write(path.join("plugins/keep.py"), "pass\n")?;
        let worker = protocol_worker(path, "success", "modify")?;
        let rpc = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(&worker), rpc.clone())?;
        runtime.start_plugins().await?;
        let original = runtime.generation().await?;
        let language = runtime.builtins.services().language()?;
        let title = language.text("apt_name", "RustMaid Plugins Manager");
        for (id, command, label) in [
            (101, ",apt install target", installed),
            (102, ",apt update target", updated),
            (103, ",apt remove target", removed),
        ] {
            if id == 102 {
                revision.store(2, Ordering::Release);
            }
            runtime
                .dispatch(Event {
                    id,
                    ..event(command)
                })
                .await?;
            let actions = rpc.0.lock().unwrap();
            let receipt = actions.last().unwrap();
            assert_eq!(
                receipt.text,
                format!("{title}\n{label}: target"),
                "{locale} {command}"
            );
            assert_eq!(receipt.extra["topic_id"], 2);
            drop(actions);
            assert!(original
                .extensions
                .shares_worker(&runtime.generation().await?.extensions));
        }
        assert!(!path.join("plugins/target.py").exists());
        runtime.close_plugins().await?;
        server.abort();
    }
    Ok(())
}
