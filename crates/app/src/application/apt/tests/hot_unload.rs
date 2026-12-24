//! Exercise the owner-routed Telegram apt command, not a direct file helper.
use super::*;
use crate::application::ActiveCallbacks;
use crate::contract::Invoke;
use std::path::Path;

#[cfg(unix)]
fn protocol_worker(root: &Path, mode: &str, dialect: &str) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let worker = root.join("fixture_worker");
    let row = json!({"plugin":"target","handler":"0","dialect":dialect,"command":"target","kind":"message","sudo":false});
    let script = r#"#!/bin/sh
set -eu
row='__ROW__'
if test -f "$2/plugins/target.py"; then registrations="[$row]"; else registrations='[]'; fi
printf '{"type":"ready","plugin_unload_v1":true,"reload_hooks":true,"registrations":%s,"issues":[]}\n' "$registrations"
while IFS= read -r line; do
    # The first id follows the frame type; the event may also contain a message id.
    id=$(printf '%s' "$line" | sed -E 's/^\{"type":"[^"]+","id":([0-9]+).*/\1/')
    case "$line" in
        *'"type":"plugin_unload"'*'"commit":false'*)
            printf 'plan\n' >> "$2/worker.trace"
            printf '{"type":"result","id":%s,"actions":[],"stop":false,"unload":true}\n' "$id";;
        *'"type":"plugin_unload"'*'"commit":true'*)
            test ! -e "$2/plugins/target.py"
            printf 'commit\n' >> "$2/worker.trace"
            case '__MODE__' in
                success) printf '{"type":"result","id":%s,"actions":[],"stop":false,"unload":true}\n' "$id";;
                delayed) sleep 1; printf '{"type":"result","id":%s,"actions":[],"stop":false,"unload":true}\n' "$id";;
                decline) printf '{"type":"result","id":%s,"actions":[],"stop":false,"unload":false}\n' "$id";;
                uncertain) printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
            esac;;
        *'"type":"lifecycle"'*)
            printf 'lifecycle\n' >> "$2/worker.trace"
            printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
        *'"type":"dispatch"'*)
            printf 'dispatch\n' >> "$2/worker.trace"
            printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
        *) printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
    esac
done
"#.replace("__ROW__", &row.to_string()).replace("__MODE__", mode);
    fs::write(&worker, script)?;
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
    Ok(worker)
}

#[cfg(unix)]
#[tokio::test]
async fn routed_hot_unload_keeps_worker_and_fences_stale_route_snapshots() -> Result<()> {
    for dialect in ["modify", "pyro"] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let file = root.path().join("plugins/target.py");
        fs::write(&file, "pass\n")?;
        let worker = protocol_worker(root.path(), "success", dialect)?;
        let transport = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(&worker), transport)?;
        runtime.start_plugins().await?;
        let before = runtime.generation().await?;
        let target = before
            .registrations
            .iter()
            .find(|r| r["plugin"] == "target")
            .unwrap();
        runtime.dispatch(event(",apt remove target")).await?;
        let after = runtime.generation().await?;
        assert!(Arc::ptr_eq(&before.extensions, &after.extensions));
        assert!(!after.registrations.iter().any(|r| r["plugin"] == "target"));
        assert!(!file.exists());

        // A packet pinned during the control transaction can hold the previous
        // route snapshot, but may not call a retired handler.
        let pinned_event = event(",target");
        let packet = runtime
            .deliveries
            .pin(Arc::new(pinned_event.clone()), before.clone())?;
        let callback = ActiveCallbacks {
            runtime: &runtime,
            generation: &before,
            packet_id: packet.id,
        };
        assert!(!callback.invoke(target, &pinned_event, "").await?.handled);
        drop(packet);
        assert_eq!(
            fs::read_to_string(root.path().join("worker.trace"))?,
            "plan\ncommit\n"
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
        while !fs::read_to_string(&trace)
            .unwrap_or_default()
            .contains("commit")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    // The owned transaction retains the package lock through the final receipt.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let _guard = runtime.reload_lock.lock().await;
            let current = runtime.generation().await?;
            if !current
                .registrations
                .iter()
                .any(|r| r["plugin"] == "target")
            {
                assert!(Arc::ptr_eq(&old.extensions, &current.extensions));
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
async fn routed_lost_unload_receipt_restores_files_and_replaces_worker() -> Result<()> {
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    let file = root.path().join("plugins/target.py");
    fs::write(&file, "pass\n")?;
    let worker = protocol_worker(root.path(), "uncertain", "modify")?;
    let transport = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, Some(&worker), transport.clone())?;
    runtime.start_plugins().await?;
    let old = runtime.generation().await?;
    runtime.dispatch(event(",apt remove target")).await?;
    assert_eq!(fs::read_to_string(&file)?, "pass\n");
    let recovered = runtime.generation().await?;
    assert!(!Arc::ptr_eq(&old.extensions, &recovered.extensions));
    assert!(!old.extensions.has_live_worker());
    assert!(recovered
        .registrations
        .iter()
        .any(|r| r["plugin"] == "target"));
    let replies = transport.0.lock().unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].text,
        failure_notice("apt.remove", &runtime.builtins.services().language()?)
    );
    drop(replies);
    runtime.close_plugins().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn routed_busy_or_declined_unload_uses_existing_full_reload() -> Result<()> {
    for busy in [false, true] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        let file = root.path().join("plugins/target.py");
        fs::write(&file, "pass\n")?;
        let worker = protocol_worker(root.path(), "decline", "modify")?;
        let runtime = Runtime::open(instance, Some(&worker), Arc::new(Mock::default()))?;
        runtime.start_plugins().await?;
        let old = runtime.generation().await?;
        let admission = if busy {
            Some(
                old.extensions
                    .legacy_owner_gate("target")?
                    .read_owned()
                    .await,
            )
        } else {
            None
        };
        runtime.dispatch(event(",apt remove target")).await?;
        assert!(!file.exists());
        let current = runtime.generation().await?;
        assert!(!Arc::ptr_eq(&old.extensions, &current.extensions));
        assert!(!current
            .registrations
            .iter()
            .any(|r| r["plugin"] == "target"));
        let trace = fs::read_to_string(root.path().join("worker.trace"))?;
        assert_eq!(
            trace,
            if busy {
                "lifecycle\n"
            } else {
                "plan\ncommit\nlifecycle\n"
            }
        );
        drop(admission);
        runtime.close_plugins().await?;
    }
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
    assert!(Arc::ptr_eq(&initial.extensions, &after_remove.extensions));
    assert!(!plugins.join("first.py").exists());
    assert!(!after_remove
        .registrations
        .iter()
        .any(|r| r["plugin"] == "first"));
    runtime.dispatch(event(",apt disable second")).await?;
    let after_disable = runtime.generation().await?;
    assert!(Arc::ptr_eq(&initial.extensions, &after_disable.extensions));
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
            Arc::ptr_eq(&initial.extensions, &installed.extensions),
            "install restarted {dialect}"
        );
        let original = installed
            .registrations
            .iter()
            .find(|r| r["command"] == "target1")
            .context("missing installed command")?;
        version.store(2, Ordering::Release);
        runtime.dispatch(event("-apt update target")).await?;
        let updated = runtime.generation().await?;
        assert!(
            Arc::ptr_eq(&initial.extensions, &updated.extensions),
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
        let packet = runtime
            .deliveries
            .pin(Arc::new(stale_event.clone()), installed.clone())?;
        let callback = ActiveCallbacks {
            runtime: &runtime,
            generation: &installed,
            packet_id: packet.id,
        };
        assert!(!callback.invoke(original, &stale_event, "").await?.handled);
        drop(packet);

        version.store(3, Ordering::Release);
        let old_bytes = fs::read(plugins.join("target.py"))?;
        runtime.dispatch(event("-apt update target")).await?;
        assert!(Arc::ptr_eq(&updated, &runtime.generation().await?));
        assert_eq!(fs::read(plugins.join("target.py"))?, old_bytes);

        // Managed bytes remain verified on catalog update. Here an explicit
        // owner file edit is separate from the catalog and must be reloadable.
        fs::write(plugins.join("keep.py"), source("renamed_keep"))?;
        runtime.dispatch(event("-reload keep")).await?;
        let named = runtime.generation().await?;
        assert!(Arc::ptr_eq(&initial.extensions, &named.extensions));
        assert!(named
            .registrations
            .iter()
            .any(|r| r["command"] == "renamed_keep"));
        let before_unknown = runtime.generation().await?;
        runtime.dispatch(event("-reload nonexistent")).await?;
        assert!(Arc::ptr_eq(&before_unknown, &runtime.generation().await?));
        runtime.dispatch(event("-apt disable target")).await?;
        assert!(Arc::ptr_eq(
            &initial.extensions,
            &runtime.generation().await?.extensions
        ));
        runtime.dispatch(event("-apt enable target")).await?;
        assert!(Arc::ptr_eq(
            &initial.extensions,
            &runtime.generation().await?.extensions
        ));
        assert!(runtime
            .registered()
            .await
            .iter()
            .any(|r| r["command"] == "target2"));
        runtime.dispatch(event("-apt remove target")).await?;
        assert!(Arc::ptr_eq(
            &initial.extensions,
            &runtime.generation().await?.extensions
        ));
        assert!(!plugins.join("target.py").exists());
        runtime.dispatch(event("-reload")).await?;
        assert!(!Arc::ptr_eq(
            &initial.extensions,
            &runtime.generation().await?.extensions
        ));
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
async fn named_reconcile_validates_full_snapshot_before_commit() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for mode in ["valid", "foreign", "reuse", "uncertain"] {
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        for name in ["target", "keep"] {
            fs::write(root.path().join(format!("plugins/{name}.py")), "pass\n")?;
        }
        let old_target = json!({"plugin":"target","handler":"0","dialect":"modify","command":"target","kind":"message","sudo":false});
        let old_keep = json!({"plugin":"keep","handler":"1","dialect":"modify","command":"keep","kind":"message","sudo":false});
        let mut new_target = old_target.clone();
        new_target["command"] = "changed_target".into();
        new_target["handler"] = if mode == "reuse" { "0" } else { "2" }.into();
        let mut new_keep = old_keep.clone();
        if mode == "foreign" {
            new_keep["sudo"] = true.into();
        }
        let worker = root.path().join("fixture_worker");
        let script = r#"#!/bin/sh
set -eu
printf '%s\n' '__READY__'
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -E 's/^\{"type":"[^"]+","id":([0-9]+).*/\1/')
    case "$line" in
        *'"type":"plugin_reconcile"'*'"token":'*)
            printf 'commit\n' >> "$2/worker.trace"
            if test '__MODE__' = uncertain; then
                printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id"
            else
                printf '{"type":"result","id":%s,"actions":[],"stop":false,"reconcile":{"phase":"committed","applied":true}}\n' "$id"
            fi;;
        *'"type":"plugin_reconcile"'*)
            printf 'plan\n' >> "$2/worker.trace"
            printf '{"type":"result","id":%s,"actions":[],"stop":false,"reconcile":{"phase":"planned","token":%s,"snapshot":%s}}\n' "$id" "$id" '__SNAPSHOT__';;
        *) printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
    esac
done
"#.replace("__READY__",&json!({"type":"ready","plugin_reconcile_v1":true,"reload_hooks":true,"registrations":[old_target,old_keep],"issues":[]}).to_string())
    .replace("__SNAPSHOT__",&json!({"registrations":[new_target,new_keep],"issues":[]}).to_string())
    .replace("__MODE__",mode);
        fs::write(&worker, script)?;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
        let rpc = Arc::new(Mock::default());
        let runtime = Runtime::open(instance, Some(&worker), rpc)?;
        runtime.start_plugins().await?;
        let previous = runtime.generation().await?;
        runtime.dispatch(event(",reload target")).await?;
        let after = runtime.generation().await?;
        let trace = fs::read_to_string(root.path().join("worker.trace"))?;
        match mode {
            "valid" => {
                assert!(Arc::ptr_eq(&previous.extensions, &after.extensions));
                assert!(after
                    .registrations
                    .iter()
                    .any(|r| r["command"] == "changed_target"));
                assert_eq!(trace, "plan\ncommit\n");
            }
            "uncertain" => {
                assert!(!Arc::ptr_eq(&previous.extensions, &after.extensions));
                assert!(!previous.extensions.has_live_worker());
                assert!(after.registrations.iter().any(|r| r["command"] == "target"));
                assert_eq!(trace, "plan\ncommit\n");
            }
            _ => {
                assert!(Arc::ptr_eq(&previous, &after));
                assert_eq!(trace, "plan\n");
            }
        }
        runtime.close_plugins().await?;
    }
    Ok(())
}
