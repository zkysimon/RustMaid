use std::fs;

use pagermaid_model::Action;
use serde_json::json;

use super::*;
use crate::{contract::MANAGEMENT, instance::Instance, replay::Replay, transport::Transport};

fn row(plugin: &str, handler: &str, dialect: &str) -> Value {
    json!({"plugin":plugin, "handler":handler, "dialect":dialect, "kind":"message", "sudo":false})
}

#[tokio::test]
async fn reports_append_once_and_preserve_in_flight_bindings() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = Runtime::open(
        Instance::open(root.path())?,
        None,
        Arc::new(Replay::new(None)?),
    )?;
    let plugins = root.path().join("plugins");
    fs::create_dir(plugins.join("broken_native"))?;
    fs::write(plugins.join("broken_native/plugin.toml"), "id = [")?;
    runtime.start_plugins().await?;
    let initial = runtime.generation().await?;
    let update = |generation: &Arc<Generation>, rows: &[Value], issues: &[Value]| {
        generation.clone().with_registrations(
            &plugins,
            serde_json::from_value(json!({"registrations":rows, "issues":issues}))?,
        )
    };
    fs::write(plugins.join("first.py"), "")?;
    let first = row("first", "0", "modify");
    let old = update(&initial, std::slice::from_ref(&first), &[])?;
    fs::rename(plugins.join("first.py"), plugins.join("first.py.disabled"))?;
    fs::create_dir(plugins.join("added"))?;
    fs::write(plugins.join("added/__init__.py"), "")?;
    fs::write(plugins.join("broken.py"), "")?;
    let rows = [first, row("added", "1", "pyro")];
    let issues = [json!({"family":"legacy", "plugin":"broken", "error":"import failed"})];
    let packet = runtime.deliveries.pin(
        Arc::new(serde_json::from_value(json!({"id":1,"chat_id":2}))?),
        old.clone(),
    )?;
    let next = update(&old, &rows, &issues)?;
    assert!(next.registrations.starts_with(&old.registrations));
    assert_eq!(next.registrations.len(), old.registrations.len() + 1);
    assert_eq!(next.registrations.last().unwrap()["handler"], "1");
    assert_eq!(next.issues, [initial.issues[0].clone(), issues[0].clone()]);
    assert!(Arc::ptr_eq(&old.extensions, &next.extensions));
    assert!(Arc::ptr_eq(&old.worker_updates, &next.worker_updates));
    assert_eq!(*next.active_packets.borrow(), 1);
    drop(packet);
    assert_eq!(*next.active_packets.borrow(), 0);
    assert!(Arc::ptr_eq(&next, &update(&next, &rows, &issues)?));
    assert!(update(&next, &rows, &[]).is_err()); // Stale issue-only report.
    assert!(update(&next, &rows[1..], &issues).is_err());
    let mut changed = rows.clone();
    changed[0]["sudo"] = true.into();
    assert!(update(&next, &changed, &issues).is_err());

    fs::write(plugins.join(format!("{MANAGEMENT}.py")), "")?;
    fs::write(plugins.join("ambiguous.py"), "")?;
    fs::create_dir(plugins.join("ambiguous"))?;
    fs::write(plugins.join("ambiguous/__init__.py"), "")?;
    for counterfeit in [
        rows[1].clone(),
        row("added", "2", "modify"),
        row("added", "2", "pm"),
        row("first", "2", "modify"),
        row("missing", "2", "pyro"),
        row("ambiguous", "2", "pyro"),
        row("../added", "2", "pyro"),
        row(MANAGEMENT, "2", "pyro"),
    ] {
        let mut bad = rows.to_vec();
        bad.push(counterfeit);
        assert!(update(&next, &bad, &issues).is_err(), "accepted {}", bad[2]);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires PAGERMAID_LEGACY_HOST and the pinned Python SDKs"]
async fn retired_worker_cannot_republish_while_its_packet_is_pinned() -> Result<()> {
    let worker = std::env::var_os("PAGERMAID_LEGACY_HOST").context("set PAGERMAID_LEGACY_HOST")?;
    let root = tempfile::tempdir()?;
    let instance = Instance::open(root.path())?;
    fs::write(root.path().join("plugins/probe.py"), "import pyrogram\nfrom pagermaid.listener import listener\n@listener(command='probe')\nasync def probe(message): pass\n")?;
    let account = Arc::new(Replay::new(None)?);
    let runtime = Runtime::open(instance, Some(Path::new(&worker)), account.clone())?;
    runtime.reload().await?;
    let old = runtime.generation().await?;
    let endpoint = WorkerEndpoint {
        worker_updates: old.worker_updates.clone(),
        runtime: Arc::downgrade(&runtime),
        account,
    };
    let rows: Vec<_> = old
        .registrations
        .iter()
        .filter(|r| r["plugin"] == "probe")
        .collect();
    assert!(!rows.is_empty());
    let action: Action = serde_json::from_value(
        json!({"op":"pagermaid.registrations","chat_id":0,"extra":{"registrations": rows, "issues":[]}}),
    )?;
    {
        // A load_all report must also complete while the reload pre-hook owns this lock.
        let _reload = runtime.reload_lock.lock().await;
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                endpoint.invoke(action.clone())
            )
            .await??,
            Value::Null
        );
    }
    assert!(Arc::ptr_eq(&old, &runtime.generation().await?));
    let packet = runtime.deliveries.pin(
        Arc::new(serde_json::from_value(json!({"id":1,"chat_id":2}))?),
        old.clone(),
    )?;
    runtime.reload().await?;
    let replacement = runtime.generation().await?;
    assert!(old.extensions.has_live_worker());
    assert!(endpoint.invoke(action).await.is_err());
    assert!(Arc::ptr_eq(&replacement, &runtime.generation().await?));
    drop(packet);
    runtime.close_plugins().await
}
