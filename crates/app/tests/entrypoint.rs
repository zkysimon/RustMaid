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
        .env("PGM_LANGUAGE", "en")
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
fn instance_root_prefers_the_explicit_flag_then_the_current_environment_name() {
    let temp = tempfile::tempdir().unwrap();
    let legacy = temp.path().join("legacy");
    let current = temp.path().join("current");
    let explicit = temp.path().join("explicit");
    let init = |use_current: bool, flag: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustmaid"));
        cmd.current_dir(temp.path())
            .env_remove("RUSTMAID_ROOT")
            .env("PAGERMAID_ROOT", &legacy);
        if use_current {
            cmd.env("RUSTMAID_ROOT", &current);
        }
        if let Some(path) = flag {
            cmd.arg("--root").arg(path);
        }
        successful(cmd.arg("init").output().unwrap());
    };

    init(true, Some(&explicit));
    assert!(explicit.join("data/config.yml").is_file());
    assert!(!current.exists());
    assert!(!legacy.exists());
    init(true, None);
    assert!(current.join("data/config.yml").is_file());
    assert!(!legacy.exists());
    init(false, None);
    assert!(legacy.join("data/config.yml").is_file());
    assert!(!temp.path().join("data/config.yml").exists());
}

#[test]
fn installing_a_disabled_python_plugin_does_not_start_the_worker() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("alpha.py.disabled");
    fs::write(&source, b"# archived plugin\n").unwrap();
    successful(run(
        root.path(),
        &["apt", "install", source.to_str().unwrap()],
    ));
    let status = successful(run(root.path(), &["apt", "status"]));
    assert!(status.lines().any(|line| line == "alpha\tdisabled"));
    successful(run(root.path(), &["apt", "enable", "alpha"]));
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

fn install_ping_fixture(root: &Path) {
    let install = root.join("plugins/ping");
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
}

#[test]
fn installed_ping_and_builtin_ping_have_distinct_replay_actions() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    install_ping_fixture(root.path());
    let input = root.path().join("events.ndjson");
    let mut updates = String::new();
    for (i, text) in [
        ",ping",
        ",apt disable ping",
        ",ping",
        ",apt enable ping",
        ",ping",
    ]
    .iter()
    .enumerate()
    {
        updates.push_str(
            &json!({"id":i+1, "chat_id":-7, "sender_id":42, "outgoing":true,
            "text":text, "topic_id":19})
            .to_string(),
        );
        updates.push('\n');
    }
    fs::write(&input, updates).unwrap();
    let expected = [
        (1, "reply", "pong"),
        (2, "edit", "plugin ping disabled"),
        (0, "raw", ""),
        (3, "edit", "Pong!"),
        (3, "edit", ""),
        (4, "edit", "plugin ping enabled"),
        (5, "reply", "pong"),
    ];
    let steps = expected
        .iter()
        .map(|(id, op, text)| {
            if *op == "raw" {
                json!({"expect":{"op":"raw","chat_id":-7,"extra":{"tl":"7He+egAAAAAAAAAA"}},
                "value":{"tl":"xXN3NBAAAAAAAAAAAAAAAAAAAAA="}})
            } else {
                let mut a = json!({"op":op,"chat_id":-7,"message_id":id,"extra":{"topic_id":19}});
                if !text.is_empty() {
                    a["text"] = json!(text);
                }
                json!({"expect":a})
            }
        })
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let script = root.path().join("ping-responses.ndjson");
    fs::write(&script, steps).unwrap();
    let stdout = successful(run(
        root.path(),
        &[
            "replay",
            input.to_str().unwrap(),
            "--responses",
            script.to_str().unwrap(),
        ],
    ));
    let actions: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(actions.len(), expected.len());
    let measured = actions[4]["action"]["text"].as_str().unwrap();
    assert!(
        measured.starts_with("Pong! | PING: ")
            && measured.contains(" ms | MSG: ")
            && measured.ends_with(" ms")
    );
}

#[test]
fn inventory_keeps_a_healthy_package_visible_and_reports_initial_errors() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    install_ping_fixture(root.path());
    let good: Value =
        serde_json::from_str(&successful(run(root.path(), &["apt", "status", "--json"]))).unwrap();
    let count = good["registrations"].as_array().unwrap().len();
    assert!(!run(root.path(), &["apt", "reload"]).status.success());
    assert_eq!(
        successful(run(root.path(), &["reload"])).trim(),
        format!("Validated {count} registrations.")
    );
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
    assert!(!run(root.path(), &["reload"]).status.success());
    let status = run(root.path(), &["apt", "status"]);
    assert!(!status.status.success());
    let status = std::str::from_utf8(&status.stdout).unwrap();
    assert!(status
        .lines()
        .any(|line| line.starts_with("broken\tfailed\t")));
    assert!(status.lines().any(|line| line == "ping\tenabled"));
    let out = run(root.path(), &["apt", "status", "--json"]);
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let compatible = run(root.path(), &["plugins"]);
    assert_eq!(compatible.status.code(), out.status.code());
    assert_eq!(
        serde_json::from_slice::<Value>(&compatible.stdout).unwrap(),
        report
    );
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

#[test]
fn apt_manages_packages_and_reload_is_standalone() {
    let root = tempfile::tempdir().unwrap();
    let help = successful(run(root.path(), &["--help"]));
    assert!(help.lines().any(|l| l.trim_start().starts_with("apt ")));
    assert!(help.lines().any(|l| l.trim_start().starts_with("reload ")));
    for old in ["plugin ", "plugins "] {
        assert!(!help.lines().any(|l| l.trim_start().starts_with(old)));
    }
    let help = successful(run(root.path(), &["apt", "--help"]));
    assert!(help.contains("apt"));
    for command in [
        "install", "status", "list", "search", "show", "export", "upload", "update",
        "enable", "disable", "remove", "setting", "source",
    ] {
        assert!(
            help.lines()
                .any(|l| l.trim_start().starts_with(&format!("{command} "))),
            "{help}"
        );
    }
    assert!(!help.lines().any(|l| l.trim_start().starts_with("fetch ")));
    assert!(!help.lines().any(|l| l.trim_start().starts_with("reload ")));
    let source = successful(run(root.path(), &["apt", "source", "add", "--help"]));
    assert!(source.contains("<URL>"));
    assert!(!source.contains("modify") && !source.contains("pyro"));
    assert!(successful(run(root.path(), &["plugins", "--help"])).contains("apt status --json"));
    assert!(successful(run(root.path(), &["plugin", "fetch", "--help"])).contains("apt install"));
}
