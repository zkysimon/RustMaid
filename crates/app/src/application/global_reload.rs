//! Conservative same-worker global reload: only a complete ordinary flat Python
//! inventory with unchanged non-code inputs qualifies. Complex/mixed inventories
//! or uncertain configuration use the established full extension-generation path.
use super::Runtime;
use crate::{
    builtins,
    extensions::{LegacyReport, LoadMode},
    packages,
    routing::Routes,
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::Arc,
};

const MAX_FILE: u64 = 16 * 1024 * 1024;
// A cold generation releases tombstones and resets handler-ID admission.
const MAX_RETIRED: usize = 16_384;
fn retirement_budget(retired: usize, newly_retired: usize) -> bool {
    retired
        .checked_add(newly_retired)
        .is_some_and(|n| n <= MAX_RETIRED)
}
fn fresh_id(previous: &BTreeSet<String>, candidate: &mut BTreeSet<String>, id: &str) -> bool {
    !previous.contains(id) && candidate.insert(id.to_owned())
}

async fn effective_builtin_rows(runtime: &Runtime) -> Result<Vec<Value>> {
    let services = runtime.builtins.services().clone();
    // Services::language obtains application_language from the refreshed
    // data/config.yml cache or PGM_LANGUAGE; compare actual effective output,
    // including bundled/mounted translations, rather than trusting metadata.
    tokio::task::spawn_blocking(move || Ok(super::builtin_rows(&services.language()?))).await?
}
fn file(
    hash: &mut Sha256,
    budget: &mut u64,
    path: &Path,
    label: &str,
    include: bool,
) -> Result<()> {
    hash.update(label.as_bytes());
    hash.update([0]);
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            hash.update([0]);
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(
        md.is_file() && !md.file_type().is_symlink() && md.len() <= MAX_FILE,
        "unsupported global reload input"
    );
    hash.update([1]);
    if include {
        *budget = budget
            .checked_sub(md.len())
            .context("global reload proof size limit")?;
        let parent = packages::open_directory(path.parent().context("reload input parent")?)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("reload input filename")?;
        let bytes = packages::read_file(&parent, name, md.len() as usize)?;
        ensure!(
            bytes.len() as u64 == md.len(),
            "reload input changed while reading"
        );
        hash.update(Sha256::digest(bytes));
    }
    Ok(())
}

fn directory(
    hash: &mut Sha256,
    budget: &mut u64,
    dir: &Path,
    prefix: &str,
    plugins: bool,
    include_source: bool,
) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(md) => ensure!(
            md.is_dir() && !md.file_type().is_symlink(),
            "unsupported reload directory"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    ensure!(entries.len() <= 1024, "too many global reload inputs");
    let mut entries = entries;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid reload filename"))?;
        let label = format!("{prefix}/{name}");
        let kind = entry.file_type()?;
        if plugins && kind.is_dir() {
            // App inventory and worker discovery never treat a directory with a
            // component manifest as Python, even if __init__.py is present.
            // No-follow throughout: uncertainty, other directories and symlinks
            // must still select the conservative full-generation path.
            let parent = packages::open_directory(dir)?;
            if packages::open_child(&parent, &name)?
                .symlink_metadata("plugin.toml")
                .is_ok()
            {
                continue;
            }
        }
        if kind.is_dir() && !plugins && name == "built-in" {
            directory(hash, budget, &entry.path(), &label, false, true)?;
        } else {
            ensure!(kind.is_file(), "complex global reload inventory");
            // Unknown plugin-side files are not proof of unchanged provenance.
            // Refuse rather than reading arbitrary logs or other private files.
            ensure!(
                !plugins
                    || name.ends_with(".py")
                    || name.ends_with(".py.disabled")
                    || name == "version.json"
                    || (name.starts_with(".rustmaid-python-") && name.ends_with(".json")),
                "unknown plugin metadata"
            );
            // Python content is staged/verified by the worker. The baseline
            // pins filenames and metadata; the per-request proof pins bytes too.
            file(
                hash,
                budget,
                &entry.path(),
                &label,
                !plugins || !name.ends_with(".py") || include_source,
            )?;
        }
    }
    Ok(())
}

pub(super) async fn proof(root: &Path, include_source: bool) -> Option<[u8; 32]> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
        // The facade also rechecks its own dialect/config and source profile.
        // Package directories and non-code inputs require a full reload.
        let packages = packages::discover(&root.join("plugins"))?;
        ensure!(
            !packages.is_empty() && packages.iter().all(|p| p.path.is_file()),
            "non-flat Python inventory"
        );
        let data = fs::symlink_metadata(root.join("data"))?;
        ensure!(
            data.is_dir() && !data.file_type().is_symlink(),
            "unsupported data directory"
        );
        let mut hash = Sha256::new();
        let mut budget = 32 * 1024 * 1024u64;
        for name in [
            "config.yml",
            "version.json",
            "data/config.yml",
            "data/alias.json",
            "data/plugin_origins.json",
            "data/plugin_dialects.json",
            "data/plugin_catalog_sources.json",
            "data/plugin_sources.json",
            "data/version.json",
        ] {
            file(&mut hash, &mut budget, &root.join(name), name, true)?;
        }
        if let Some(lang) = std::env::var_os("PGM_LANGUAGE") {
            hash.update(lang.to_string_lossy().as_bytes());
        }
        directory(
            &mut hash,
            &mut budget,
            &root.join("languages"),
            "languages",
            false,
            true,
        )?;
        directory(
            &mut hash,
            &mut budget,
            &root.join("plugins"),
            "plugins",
            true,
            include_source,
        )?;
        Ok(hash.finalize().into())
    })
    .await
    .ok()?
    .ok()
}

impl Runtime {
    pub(super) async fn reload_all_command_locked(&self) -> Result<()> {
        let mut uncertain = false;
        match self.try_global_reload_locked(&mut uncertain).await {
            Ok(true) => Ok(()),
            Ok(false) => self.publish_locked(super::Loading::HotReload).await,
            Err(error) => {
                if uncertain {
                    if let Err(recovery) = self.load_locked().await {
                        self.record(format!(
                            "Recovering after uncertain global reload: {recovery:#}"
                        ));
                    }
                }
                Err(error)
            }
        }
    }

    async fn try_global_reload_locked(&self, uncertain: &mut bool) -> Result<bool> {
        let old = match self.current.read().await.clone() {
            Some(g) if g.issues.is_empty() && g.extensions.has_live_worker() => g,
            _ => return Ok(false),
        };
        let _updates = old.worker_updates.lock().await;
        if *self.closing.borrow()
            || !self
                .current
                .read()
                .await
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(g, &old))
        {
            return Ok(false);
        }
        let baseline = *old
            .extensions
            .global_proof
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if baseline.is_none() || proof(self.root(), false).await != baseline {
            return Ok(false);
        }
        let Some(start) = proof(self.root(), true).await else {
            return Ok(false);
        };
        let installed = packages::discover(&self.root().join("plugins"))?;
        let mut owners = BTreeSet::new();
        for p in installed.iter().filter(|p| p.enabled) {
            if !owners.insert(p.name.clone())
                || crate::contract::is_builtin(&p.name)
                || p.name.contains(['.', '/', '\\', ':'])
                || p.name.chars().any(char::is_control)
            {
                return Ok(false);
            }
        }
        let mut old_ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut historical_ids = BTreeSet::new();
        let unused = BTreeSet::new();
        for row in old.registrations.iter().filter(|r| r["dialect"] != "pm") {
            let name = row["plugin"].as_str().context("missing legacy owner")?;
            let id = row["handler"].as_str().context("missing legacy handler")?;
            if !fresh_id(&unused, &mut historical_ids, id) {
                return Ok(false);
            }
            old_ids
                .entry(name.to_owned())
                .or_default()
                .insert(id.to_owned());
        }
        if owners.is_empty() || old_ids.keys().cloned().collect::<BTreeSet<_>>() != owners {
            return Ok(false);
        }
        let mut gates = BTreeMap::new();
        for name in &owners {
            let Ok(gate) = old.extensions.legacy_owner_gate(name)?.try_write_owned() else {
                return Ok(false);
            };
            gates.insert(name.clone(), gate);
        }
        let retired = gates.values().map(|g| g.len()).sum::<usize>();
        if !retirement_budget(retired, historical_ids.len()) {
            return Ok(false);
        }
        for gate in gates.values() {
            historical_ids.extend(gate.iter().cloned());
        }
        let old_builtin: Vec<_> = old
            .registrations
            .iter()
            .filter(|r| r["dialect"] == "pm")
            .cloned()
            .collect();
        if effective_builtin_rows(self).await? != old_builtin {
            return Ok(false);
        }
        let Some(snapshot) = old.extensions.plan_reconcile_all().await? else {
            return Ok(false);
        };
        let report = LegacyReport::validate(
            owners.clone(),
            snapshot.registrations,
            snapshot.issues,
            LoadMode::Strict,
        )?;
        let mut proposed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut candidate_ids = BTreeSet::new();
        for row in &report.registrations {
            let name = row["plugin"].as_str().context("missing candidate owner")?;
            let handler = row["handler"]
                .as_str()
                .context("missing candidate handler")?;
            ensure!(
                owners.contains(name) && fresh_id(&historical_ids, &mut candidate_ids, handler),
                "global reload reused retired or live handler identity or duplicated candidate ID"
            );
            proposed
                .entry(name.to_owned())
                .or_default()
                .insert(handler.to_owned());
        }
        ensure!(
            proposed.keys().cloned().collect::<BTreeSet<_>>() == owners,
            "global reload omitted an owner"
        );
        let mut registrations = old_builtin.clone();
        registrations.extend(report.registrations);
        let replacement = Arc::new(super::Generation {
            worker_updates: old.worker_updates.clone(),
            active_packets: old.active_packets.clone(),
            extensions: old.extensions.clone(),
            commands: builtins::commands(&registrations)?,
            routes: Routes::new(registrations.clone())?,
            registrations,
            issues: vec![],
        });
        // No app publication until both file snapshot and worker receipt agree.
        if proof(self.root(), true).await != Some(start)
            || proof(self.root(), false).await != baseline
            || effective_builtin_rows(self).await? != old_builtin
        {
            return Ok(false);
        }
        match old.extensions.commit_reconcile_all().await {
            Ok(true) => {
                for (name, gate) in &mut gates {
                    gate.extend(old_ids.remove(name).expect("validated owner"));
                }
                // The worker verifies source bytes/config in its own commit.
                // Host-owned language/provenance can still change externally
                // during IPC. Never publish that now-stale candidate.
                if proof(self.root(), true).await != Some(start)
                    || proof(self.root(), false).await != baseline
                    || !effective_builtin_rows(self)
                        .await
                        .is_ok_and(|rows| rows == old_builtin)
                {
                    old.extensions.invalidate_global_proof();
                    if let Err(error) = old.extensions.close_legacy_after_reconcile().await {
                        *uncertain = true;
                        return Err(error);
                    }
                    return Ok(false);
                }
                *self.current.write().await = Some(replacement);
                self.health.reloaded();
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(error) => {
                *uncertain = true;
                Err(error)
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        application::ActiveCallbacks, contract::Invoke, instance::Instance, transport::Transport,
    };
    use async_trait::async_trait;
    use pagermaid_model::{Action, Event};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    struct Mock;
    #[async_trait]
    impl Transport for Mock {
        async fn invoke(&self, _: Action) -> Result<Value> {
            Ok(Value::Null)
        }
    }
    fn event() -> Event {
        serde_json::from_value(json!({"id":13,"chat_id":-7,"sender_id":3,"outgoing":true,"kind":"message","text":"-reload","raw":{"self_id":3}})).unwrap()
    }
    fn row(id: &str, command: &str) -> Value {
        json!({"plugin":"sample","handler":id,"command":command,"dialect":"modify","kind":"message","sudo":false})
    }
    fn worker(root: &Path, mode: &str) -> Result<std::path::PathBuf> {
        let path = root.join("fixture-worker");
        let mut initial = vec![row("0", "sample")];
        let mut proposed = vec![row(if mode == "reuse" { "0" } else { "1" }, "changed")];
        if matches!(mode, "cross" | "duplicate") {
            let mut other = row("2", "other");
            other["plugin"] = "other".into();
            initial.push(other.clone());
            other["handler"] = "3".into();
            proposed[0]["handler"] = if mode == "cross" { "2" } else { "3" }.into();
            proposed.push(other);
        }
        let script=r#"#!/bin/sh
set -eu
printf '%s\n' '__READY__'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/^\{"type":"[^"]+","id":([0-9]+).*/\1/')
  case "$line" in
  *'"type":"plugin_reconcile_all"'*'"token":'*)
    printf 'commit\n' >> "$2/global.trace"
    if test '__MODE__' = race; then printf 'application_language: en\n' > "$2/data/config.yml"; fi
    if test '__MODE__' = uncertain; then
      printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id"
    else
      printf '{"type":"result","id":%s,"actions":[],"stop":false,"reconcile":{"phase":"committed","applied":true}}\n' "$id"
    fi;;
  *'"type":"plugin_reconcile_all"'*)
    printf 'plan\n' >> "$2/global.trace"
    if test '__MODE__' = unsupported; then
      printf '{"type":"result","id":%s,"actions":[],"stop":false,"reconcile":{"phase":"unsupported"}}\n' "$id"
    else
      printf '{"type":"result","id":%s,"actions":[],"stop":false,"reconcile":{"phase":"planned","token":%s,"snapshot":%s}}\n' "$id" "$id" '__SNAPSHOT__'
    fi;;
  *) printf '{"type":"result","id":%s,"actions":[],"stop":false}\n' "$id";;
  esac
done
"#.replace("__MODE__",mode)
.replace("__READY__",&json!({"type":"ready","plugin_reconcile_all_v1":true,"reload_hooks":true,"registrations":initial,"issues":[]}).to_string())
.replace("__SNAPSHOT__",&json!({"registrations":proposed,"issues":[]}).to_string());
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    #[test]
    fn handler_ids_are_global_and_retirement_budget_is_bounded() {
        let previous = BTreeSet::from(["owner-a-handler".to_owned(), "owner-b-retired".to_owned()]);
        let mut proposed = BTreeSet::new();
        assert!(!fresh_id(&previous, &mut proposed, "owner-a-handler"));
        assert!(!fresh_id(&previous, &mut proposed, "owner-b-retired"));
        assert!(fresh_id(&previous, &mut proposed, "new-owner-a"));
        assert!(!fresh_id(&previous, &mut proposed, "new-owner-a"));
        assert!(retirement_budget(MAX_RETIRED - 1, 1));
        assert!(!retirement_budget(MAX_RETIRED, 1));
        assert!(!retirement_budget(usize::MAX, 1));
    }

    #[tokio::test]
    async fn retired_directory_does_not_defeat_global_python_reload_proof() -> Result<()> {
        let root = tempfile::tempdir()?;
        let _instance = Instance::open(root.path())?;
        fs::write(root.path().join("plugins/sample.py"), "pass\n")?;
        let before = proof(root.path(), true).await.context("missing baseline")?;
        let retired = root.path().join("plugins/retired");
        fs::create_dir(&retired)?;
        fs::write(retired.join("plugin.toml"), b"former installed component")?;
        fs::write(retired.join("__init__.py"), b"raise AssertionError")?;
        assert_eq!(proof(root.path(), true).await, Some(before));
        fs::remove_file(retired.join("plugin.toml"))?;
        assert!(
            proof(root.path(), true).await.is_none(),
            "Python package directories require full reload"
        );
        fs::remove_file(retired.join("__init__.py"))?;
        assert!(
            proof(root.path(), true).await.is_none(),
            "unknown directories remain conservative"
        );
        Ok(())
    }

    #[tokio::test]
    async fn global_reload_is_atomic_and_fallback_revalidates_inputs() -> Result<()> {
        for mode in [
            "valid",
            "unsupported",
            "reuse",
            "uncertain",
            "config",
            "race",
            "cap",
            "cross",
            "duplicate",
        ] {
            let root = tempfile::tempdir()?;
            let instance = Instance::open(root.path())?;
            fs::write(root.path().join("plugins/sample.py"), "pass\n")?;
            if matches!(mode, "cross" | "duplicate") {
                fs::write(root.path().join("plugins/other.py"), "pass\n")?;
            }
            let host = worker(root.path(), mode)?;
            let runtime = Runtime::open(instance, Some(&host), Arc::new(Mock))?;
            runtime.start_plugins().await?;
            let old = runtime.generation().await?;
            assert!(
                old.extensions.global_proof.lock().unwrap().is_some(),
                "baseline not eligible"
            );
            if mode == "cap" {
                let mut gate = old
                    .extensions
                    .legacy_owner_gate("sample")?
                    .write_owned()
                    .await;
                gate.extend((0..MAX_RETIRED).map(|i| format!("retired{i}")));
            }
            if mode == "config" {
                fs::write(
                    root.path().join("data/config.yml"),
                    "application_language: en\n",
                )?;
            }
            runtime.dispatch(event()).await?;
            let after = runtime.generation().await?;
            let trace = fs::read_to_string(root.path().join("global.trace")).unwrap_or_default();
            match mode {
                "valid" => {
                    assert!(Arc::ptr_eq(&old.extensions, &after.extensions));
                    assert_eq!(trace, "plan\ncommit\n");
                    assert!(after
                        .registrations
                        .iter()
                        .any(|r| r["command"] == "changed"));
                    let stale = event();
                    let p = runtime
                        .deliveries
                        .pin(Arc::new(stale.clone()), old.clone())?;
                    let callbacks = ActiveCallbacks {
                        runtime: &runtime,
                        generation: &old,
                        packet_id: p.id,
                    };
                    assert!(
                        !callbacks
                            .invoke(
                                old.registrations
                                    .iter()
                                    .find(|r| r["plugin"] == "sample")
                                    .unwrap(),
                                &stale,
                                ""
                            )
                            .await?
                            .handled
                    );
                }
                "reuse" | "cross" | "duplicate" => {
                    assert!(Arc::ptr_eq(&old, &after));
                    assert_eq!(trace, "plan\n");
                }
                "config" | "cap" => {
                    assert!(!Arc::ptr_eq(&old.extensions, &after.extensions));
                    assert!(trace.is_empty());
                }
                "race" => {
                    assert!(!Arc::ptr_eq(&old.extensions, &after.extensions));
                    assert!(!old.extensions.has_live_worker());
                    assert_eq!(trace, "plan\ncommit\n");
                    assert!(!after
                        .registrations
                        .iter()
                        .any(|r| r["command"] == "changed"));
                }
                _ => {
                    assert!(!Arc::ptr_eq(&old.extensions, &after.extensions));
                    assert!(trace.starts_with("plan\n"));
                }
            }
            runtime.close_plugins().await?;
        }
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires rebuilt legacy host and pinned SDKs"]
    async fn real_global_reload_replaces_all_routed_handlers_in_one_worker() -> Result<()> {
        let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("select rebuilt worker")?;
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"first":"modify","second":"pyro"}"#,
        )?;
        let source = |name: &str| {
            format!("from pagermaid.listener import listener\n@listener(command={name:?})\nasync def cmd(message): pass\n")
        };
        for id in ["first", "second"] {
            fs::write(root.path().join(format!("plugins/{id}.py")), source(id))?;
        }
        let retired = root.path().join("plugins/retired");
        fs::create_dir(&retired)?;
        fs::write(retired.join("plugin.toml"), b"former component")?;
        fs::write(retired.join("__init__.py"), b"raise AssertionError")?;
        let runtime = Runtime::open(instance, Some(Path::new(&host)), Arc::new(Mock))?;
        runtime.start_plugins().await?;
        let mut warm = event();
        warm.text = "-first".into();
        runtime.dispatch(warm).await?;
        let old = runtime.generation().await?;
        fs::write(root.path().join("plugins/first.py"), source("new_first"))?;
        runtime.dispatch(event()).await?;
        let after = runtime.generation().await?;
        assert!(
            Arc::ptr_eq(&old.extensions, &after.extensions),
            "eligible global reload started another worker"
        );
        assert!(after
            .registrations
            .iter()
            .any(|r| r["command"] == "new_first"));
        assert!(!after.registrations.iter().any(|r| r["command"] == "first"));
        let old_second = old
            .registrations
            .iter()
            .find(|r| r["command"] == "second")
            .unwrap();
        let new_second = after
            .registrations
            .iter()
            .find(|r| r["command"] == "second")
            .unwrap();
        assert_ne!(
            old_second["handler"], new_second["handler"],
            "unchanged plugin did not receive a fresh binding"
        );
        runtime.close_plugins().await?;
        Ok(())
    }
}
