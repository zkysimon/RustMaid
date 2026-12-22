use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{json, Value};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustmaid"))
        .arg("--root")
        .arg(root)
        // Default/native-only flows must never start a Python interpreter.
        .env("PAGERMAID_LEGACY_HOST", root.join("absent-worker"))
        .args(args)
        .output()
        .unwrap()
}

fn successful(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn init_can_be_run_twice_without_changing_configuration() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    let path = root.path().join("data/config.yml");
    assert!(path.is_file());
    fs::write(&path, b"timezone: UTC\n").unwrap();
    successful(run(root.path(), &["init"]));
    assert_eq!(fs::read(&path).unwrap(), b"timezone: UTC\n");
}

#[test]
fn installing_a_disabled_python_plugin_does_not_start_the_worker() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("alpha.py.disabled");
    fs::write(&source, b"# archived plugin\n").unwrap();
    successful(run(
        root.path(),
        &["plugin", "install", source.to_str().unwrap()],
    ));
    successful(run(root.path(), &["plugins"]));
    successful(run(root.path(), &["plugin", "enable", "legacy:alpha"]));
    assert!(root.path().join("plugins/alpha.py").is_file());
    successful(run(root.path(), &["plugin", "disable", "legacy:alpha"]));
    assert_eq!(
        fs::read(root.path().join("plugins/alpha.py.disabled")).unwrap(),
        b"# archived plugin\n"
    );
}

#[cfg(unix)]
#[test]
fn offline_backup_does_not_initialize_configuration_through_a_link() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), root.path().join("data")).unwrap();
    let archive = root.path().join("test.tar.gz");
    let status = run(root.path(), &["backup", archive.to_str().unwrap()]);
    assert!(!status.status.success());
    assert!(!outside.path().join("config.yml").exists());
    assert!(!archive.exists());
}

#[test]
fn inventory_keeps_a_healthy_package_visible_and_reports_initial_errors() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    let install = root.path().join("plugins/ping");
    fs::create_dir(&install).unwrap();
    fs::write(
        install.join("plugin.wasm"),
        include_bytes!("../../wasm/tests/fixtures/ping.wasm"),
    )
    .unwrap();
    fs::write(
        install.join("plugin.toml"),
        include_bytes!("../../../examples/ping/plugin.toml"),
    )
    .unwrap();
    fs::create_dir(root.path().join("plugins/broken")).unwrap();
    fs::write(
        root.path().join("plugins/broken/plugin.toml"),
        b"not a TOML manifest",
    )
    .unwrap();
    fs::write(
        root.path().join("plugins/unavailable.py"),
        b"# optional worker is absent",
    )
    .unwrap();
    let out = run(root.path(), &["plugins"]);
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["registrations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["plugin"] == "ping"));
    assert!(report["load_errors"].as_array().unwrap().len() >= 2);
    let failed = report["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["state"] == "failed")
        .count();
    assert_eq!(failed, 2);
}

#[test]
fn offline_builtin_uses_the_production_dispatcher_and_same_topic() {
    let root = tempfile::tempdir().unwrap();
    let events = root.path().join("events.ndjson");
    let script = root.path().join("rpc.ndjson");
    let event = json!({"id":19,"chat_id":-1000000000001i64,"sender_id":24,"outgoing":true,"text":",prefix","topic_id":7});
    let mut edited = event.clone();
    edited["id"] = 20.into();
    edited["kind"] = "edited".into();
    fs::write(&events, format!("{event}\n{edited}\n")).unwrap();
    let expect = json!({"expect":{"op":"edit","chat_id":-1000000000001i64,"message_id":19,"extra":{"topic_id":7}}});
    let mut expect_edited = expect.clone();
    expect_edited["expect"]["message_id"] = 20.into();
    fs::write(&script, format!("{expect}\n{expect_edited}\n")).unwrap();
    let stdout = successful(run(
        root.path(),
        &[
            "replay",
            events.to_str().unwrap(),
            "--responses",
            script.to_str().unwrap(),
        ],
    ));
    let records: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    for record in records {
        assert_eq!(record["type"], "action");
        assert!(record["action"]["text"].as_str().unwrap().contains(','));
    }
}
