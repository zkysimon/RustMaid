use anyhow::Result;
use pagermaid_model::Event;
use pagermaid_wasm::{Plugin, COMPONENT_FILE, MANIFEST_FILE};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::PathBuf};

fn package() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services")
}

fn event(text: &str) -> Event {
    Event {
        id: 172,
        chat_id: -123,
        sender_id: 42,
        text: text.into(),
        outgoing: true,
        kind: "message".into(),
        topic_id: Some(67),
        raw: Some(json!({"n": 5})),
    }
}

#[test]
fn guest_settings_kv_and_timers_survive_reload_and_commit_together() -> Result<()> {
    let mut plugin = Plugin::load(package())?;
    plugin.set_settings(BTreeMap::from([("label".into(), "scheduled".into())]))?;
    let actions = plugin.dispatch_command("exercise", &event("test"))?;
    assert_eq!(actions[0].text, "scheduled");
    let deadline = plugin.next_deadline_ms()?.unwrap();
    let saved = serde_json::to_value(plugin.checkpoint()?)?;
    assert_eq!(saved["kv"]["message"], "test");
    plugin.reload()?;
    assert_eq!(serde_json::to_value(plugin.checkpoint()?)?, saved);

    // The guest writes KV, replaces the timer and emits a reply before failing.
    let error = plugin
        .dispatch_command("exercise", &event("error"))
        .unwrap_err();
    assert!(format!("{error:#}").contains("intentional rollback"));
    assert_eq!(serde_json::to_value(plugin.checkpoint()?)?, saved);
    assert!(plugin.dispatch_next_timer(deadline - 1)?.is_none());
    let timed = plugin.dispatch_next_timer(deadline)?.unwrap();
    assert_eq!(timed.len(), 1);
    assert_eq!(timed[0].text, "reminder test");
    assert_eq!(timed[0].chat_id, -123);
    assert_eq!(timed[0].message_id, Some(172));
    assert_eq!(timed[0].extra["topic_id"], 67);
    assert!(plugin.dispatch_next_timer(deadline)?.is_none());
    assert_eq!(serde_json::to_value(plugin.checkpoint()?)?["kv"], json!({}));
    Ok(())
}

#[test]
fn fuel_and_linear_memory_exhaustion_do_not_poison_the_next_invocation() -> Result<()> {
    let plugin = Plugin::load(package())?;
    let saved = serde_json::to_value(plugin.checkpoint()?)?;
    let error = plugin
        .dispatch_command("exercise", &event("cpu"))
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<wasmtime::Trap>(),
            Some(wasmtime::Trap::OutOfFuel)
        ),
        "{error:#}"
    );
    let error = plugin
        .dispatch_command("exercise", &event("memory"))
        .unwrap_err();
    assert!(format!("{error:#}").contains("memory"), "{error:#}");
    assert_eq!(serde_json::to_value(plugin.checkpoint()?)?, saved);
    assert_eq!(plugin.dispatch_command("exercise", &event("ok"))?.len(), 1);
    Ok(())
}

#[test]
fn edited_events_expose_raw_json_only_to_granted_packages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::copy(
        package().join(COMPONENT_FILE),
        dir.path().join(COMPONENT_FILE),
    )?;
    let manifest = fs::read_to_string(package().join(MANIFEST_FILE))?;
    let path = dir.path().join(MANIFEST_FILE);
    fs::write(&path, &manifest)?;
    let mut edited = event(".exercise");
    edited.kind = "edited".into();
    let redacted = Plugin::load(dir.path())?.dispatch_event(&edited)?;
    assert_eq!(redacted[0].text, "redacted");
    assert_eq!(redacted[0].message_id, None);
    fs::write(
        path,
        manifest.replace(r#""settings""#, r#""settings", "raw-event""#),
    )?;
    let visible = Plugin::load(dir.path())?.dispatch_event(&edited)?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&visible[0].text)?,
        json!({"n": 5})
    );
    Ok(())
}
