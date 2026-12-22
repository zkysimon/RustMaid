use anyhow::Result;
use pagermaid_model::{Action, Event};
use pagermaid_wasm::{Capability, Checkpoint, Metadata, Plugin, COMPONENT_FILE, MANIFEST_FILE};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::PathBuf};
use tempfile::TempDir;

fn ping_package() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/ping")
}

fn copy_package() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    fs::copy(
        ping_package().join(MANIFEST_FILE),
        dir.path().join(MANIFEST_FILE),
    )?;
    let component = match fs::read(ping_package().join(COMPONENT_FILE)) {
        Ok(fresh_build) => fresh_build,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            include_bytes!("fixtures/ping.wasm").to_vec()
        }
        Err(error) => return Err(error.into()),
    };
    fs::write(dir.path().join(COMPONENT_FILE), component)?;
    Ok(dir)
}

fn message() -> Event {
    Event {
        id: 41,
        chat_id: -1_000_000_000_321,
        sender_id: 13,
        outgoing: true,
        text: ",ping".into(),
        kind: "message".into(),
        topic_id: Some(19),
        raw: None,
    }
}

fn expected(event: &Event) -> Vec<Action> {
    vec![Action {
        op: "reply".into(),
        chat_id: event.chat_id,
        message_id: Some(event.id),
        text: "pong".into(),
        extra: json!({"topic_id": 19}),
    }]
}

#[test]
fn compiled_rust_ping_executes_in_wasmtime() -> Result<()> {
    let dir = copy_package()?;
    let metadata = Metadata::load(dir.path().join(MANIFEST_FILE))?;
    assert_eq!(metadata.id, "ping");
    assert_eq!(metadata.commands, ["ping"]);
    assert!(metadata.events.is_empty());
    let plugin = Plugin::load(&dir)?;
    let mut event = message();
    assert_eq!(plugin.dispatch(&event)?, expected(&event));
    event.text = ",pm:ping".into();
    assert!(plugin.dispatch(&event)?.is_empty());
    // The router resolved a custom prefix/alias. The guest gets the same event.
    event.text = "🛠check with args".into();
    event.outgoing = false;
    assert_eq!(plugin.dispatch_command("ping", &event)?, expected(&event));
    assert!(plugin.dispatch_event(&event)?.is_empty());
    assert!(plugin.dispatch_command("unknown", &event).is_err());
    Ok(())
}

#[test]
fn failed_reload_preserves_code_state_and_registrations() -> Result<()> {
    let dir = copy_package()?;
    let manifest_path = dir.path().join(MANIFEST_FILE);
    let original = fs::read_to_string(&manifest_path)?;
    let mut plugin = Plugin::load(&dir)?;
    plugin.set_settings(BTreeMap::from([("label".into(), "retained".into())]))?;
    fs::write(
        &manifest_path,
        original.replace(r#"version = "0.1.0""#, r#"version = "0.2.0""#),
    )?;
    assert!(format!("{:#}", plugin.reload().unwrap_err()).contains("identity"));
    fs::write(
        &manifest_path,
        original.replace(r#"["reply"]"#, r#"["reply", "delete"]"#),
    )?;
    assert!(format!("{:#}", plugin.reload().unwrap_err()).contains("not been granted"));
    assert_eq!(plugin.metadata().version, "0.1.0");
    assert_eq!(plugin.dispatch(&message())?, expected(&message()));
    fs::write(
        &manifest_path,
        original.replace("events = []", r#"events = ["edited"]"#),
    )?;
    plugin.reload()?;
    assert_eq!(plugin.metadata().events, ["edited"]);
    assert_eq!(
        serde_json::to_value(plugin.checkpoint()?)?["settings"]["label"],
        "retained"
    );

    // A core module cannot be substituted for a component, even at the right path.
    fs::write(dir.path().join(COMPONENT_FILE), b"\0asm\x01\0\0\0")?;
    assert!(plugin.reload().is_err());
    assert_eq!(plugin.dispatch(&message())?, expected(&message()));
    Ok(())
}

#[test]
fn capabilities_are_checked_at_admission_and_at_the_guest_import() -> Result<()> {
    let dir = copy_package()?;
    assert!(Plugin::load_with_grants(dir.path(), []).is_err());
    let manifest = dir.path().join(MANIFEST_FILE);
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace(r#"["reply"]"#, "[]"),
    )?;
    let plugin = Plugin::load_with_grants(dir.path(), [Capability::Edit])?;
    let before = serde_json::to_value(plugin.checkpoint()?)?;
    let error = plugin.dispatch(&message()).unwrap_err();
    assert!(format!("{error:#}").contains("lacks capability 'reply'"));
    assert_eq!(serde_json::to_value(plugin.checkpoint()?)?, before);
    Ok(())
}

#[test]
fn restored_timers_run_once_in_deadline_order_and_are_scoped_by_id() -> Result<()> {
    let dir = copy_package()?;
    let manifest = dir.path().join(MANIFEST_FILE);
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace(r#"["reply"]"#, r#"["reply", "timers"]"#),
    )?;
    let plugin = Plugin::load(dir.path())?;
    let origin =
        json!({"id": 41, "chat_id": -123, "sender_id": 13, "outgoing": true, "topic_id": 19});
    let mut data = json!({
        "plugin_id":"wrong", "kv":{"key":"value"}, "settings":{},
        "timers":{
            "first":{"deadline_ms":12,"origin":origin},
            "second":{"deadline_ms":15,"origin":origin},
        }
    });
    assert!(plugin
        .restore(serde_json::from_value::<Checkpoint>(data.clone())?)
        .is_err());
    data["plugin_id"] = "ping".into();
    plugin.restore(serde_json::from_value(data)?)?;
    assert_eq!(plugin.next_deadline_ms()?, Some(12));
    assert_eq!(plugin.dispatch_next_timer(11)?, None);
    assert_eq!(plugin.dispatch_next_timer(15)?, Some(vec![]));
    assert_eq!(plugin.next_deadline_ms()?, Some(15));
    assert_eq!(plugin.dispatch_next_timer(15)?, Some(vec![]));
    assert_eq!(plugin.dispatch_next_timer(15)?, None);
    assert_eq!(
        serde_json::to_value(plugin.checkpoint()?)?["kv"]["key"],
        "value"
    );
    Ok(())
}

#[test]
fn metadata_rejects_invalid_registrations_before_guest_compilation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(MANIFEST_FILE);
    let original = fs::read_to_string(ping_package().join(MANIFEST_FILE))?;
    for (from, to) in [
        (r#"id = "ping""#, r#"id = "../ping""#),
        (r#"api_version = "1.0.0""#, r#"api_version = "2.0.0""#),
        (r#"["ping"]"#, r#"["ping", "ping"]"#),
        (r#"["reply"]"#, r#"["everything"]"#),
    ] {
        fs::write(&path, original.replace(from, to))?;
        assert!(Metadata::load(&path).is_err());
    }
    fs::write(
        &path,
        original.replace("events = []", r#"events = ["messages"]"#),
    )?;
    let metadata = Metadata::load(&path)?;
    assert!(metadata.subscribes_to("new_message"));
    assert!(metadata.subscribes_to("edit"));
    assert!(!metadata.subscribes_to("typing"));
    Ok(())
}
