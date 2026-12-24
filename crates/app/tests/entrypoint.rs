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
        // Flows without enabled Python plugins must never start a Python interpreter.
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
fn initialization_uses_the_selected_locale_and_keeps_environment_credentials_private() {
    for locale in ["zh-cn", "zh-tw", "en", "ja"] {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_rustmaid"))
            .arg("--root")
            .arg(root.path())
            .env("PGM_LANGUAGE", "en")
            .env("API_HASH", "private-env-marker")
            .env("WEB_SECRET_KEY", "private-env-marker")
            .args(["init", "--non-interactive", "--language", locale])
            .output()
            .unwrap();
        assert!(!successful(output).contains("private-env-marker"));
        let path = root.path().join("data/config.yml");
        let config = fs::read_to_string(&path).unwrap();
        assert!(config.contains(&format!("application_language: \"{locale}\"")));
        assert!(!config.contains("private-env-marker"));
        successful(run(root.path(), &["init", "--language", "ja"]));
        assert_eq!(config, fs::read_to_string(path).unwrap());
    }
}

#[test]
fn migration_is_opt_in_and_never_overlays_an_existing_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("PagerMaid old");
    let target = tmp.path().join("new");
    fs::create_dir_all(source.join("data")).unwrap();
    fs::create_dir_all(source.join("plugins")).unwrap();
    let config = "application_language: ja\napi_id: 12345\napi_hash: fixture-private-hash\n";
    fs::write(source.join("config.yml"), config).unwrap();
    fs::write(source.join("data/alias.json"), r#"{"ping":"pong"}"#).unwrap();
    fs::write(
        source.join("plugins/local.py"),
        "raise AssertionError('must not run')",
    )
    .unwrap();

    let migrate = |dest: &Path, flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rustmaid"))
            .env_remove("STRING_SESSION")
            .env_remove("BOT_TOKEN")
            .env_remove("PGM_LANGUAGE")
            .arg("--root")
            .arg(dest)
            .args(["init", "--non-interactive", "--migrate-from"])
            .arg(&source)
            .args(flags)
            .output()
            .unwrap()
    };
    let output = successful(migrate(&target, &[]));
    assert!(!output.contains("fixture-private-hash"));
    assert_eq!(
        fs::read_to_string(target.join("data/config.yml")).unwrap(),
        config
    );
    assert!(target.join("data/alias.json").is_file());
    assert!(target.join("plugins").is_dir());
    assert!(!target.join("plugins/local.py").exists());
    assert!(!migrate(&target, &["--with-plugins"]).status.success());
    assert!(!target.join("plugins/local.py").exists());
    let second = tmp.path().join("with-plugins");
    successful(migrate(&second, &["--language", "zh-tw", "--with-plugins"]));
    assert!(second.join("plugins/local.py").is_file());
    let changed: serde_yaml_ng::Value =
        serde_yaml_ng::from_slice(&fs::read(second.join("data/config.yml")).unwrap()).unwrap();
    assert_eq!(changed["application_language"], "zh-tw");
    assert_eq!(changed["api_id"], 12345);
    assert_eq!(
        fs::read_to_string(source.join("config.yml")).unwrap(),
        config
    );
    assert!(!migrate(&source.join("nested"), &[]).status.success());
    assert!(!source.join("nested").exists());
    assert!(!source.join(".pagermaid-rust.lock").exists());
    fs::write(source.join("data/config.yml"), "bad: [fixture-private-hash").unwrap();
    let rejected = tmp.path().join("rejected");
    let failed = migrate(&rejected, &[]);
    assert!(!failed.status.success());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("fixture-private-hash"));
    assert!(!rejected.join("data/config.yml").exists());
}

#[test]
fn init_can_be_run_twice_without_changing_configuration() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    let path = root.path().join("data/config.yml");
    assert!(path.is_file());
    assert!(fs::read_to_string(&path)
        .unwrap()
        .contains("application_language: \"en\""));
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

#[test]
fn retired_components_are_not_listed_routed_or_modified_and_python_failures_still_surface() {
    let root = tempfile::tempdir().unwrap();
    successful(run(root.path(), &["init"]));
    let retired = root.path().join("plugins/former");
    fs::create_dir_all(&retired).unwrap();
    fs::write(retired.join("plugin.toml"), "id = [").unwrap();
    fs::write(retired.join("plugin.wasm"), b"previous component").unwrap();
    let good: Value =
        serde_json::from_str(&successful(run(root.path(), &["apt", "status", "--json"]))).unwrap();
    assert!(good["plugins"].as_array().unwrap().is_empty());
    let count = good["registrations"].as_array().unwrap().len();
    assert!(count > 0);
    assert!(!run(root.path(), &["apt", "reload"]).status.success());
    assert_eq!(
        successful(run(root.path(), &["reload"])).trim(),
        format!("Validated {count} registrations.")
    );
    fs::write(
        root.path().join("plugins/unavailable.py"),
        "# worker absent",
    )
    .unwrap();
    assert!(!run(root.path(), &["reload"]).status.success());
    let status = run(root.path(), &["apt", "status"]);
    assert!(!status.status.success());
    assert!(std::str::from_utf8(&status.stdout)
        .unwrap()
        .lines()
        .any(|line| line.starts_with("unavailable\tfailed\t")));
    let out = run(root.path(), &["apt", "status", "--json"]);
    assert!(!out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let compatible = run(root.path(), &["plugins"]);
    assert_eq!(compatible.status.code(), out.status.code());
    assert_eq!(
        serde_json::from_slice::<Value>(&compatible.stdout).unwrap(),
        report
    );
    assert_eq!(report["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(report["load_errors"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read(retired.join("plugin.wasm")).unwrap(),
        b"previous component"
    );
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
        "install", "status", "list", "search", "show", "export", "upload", "update", "enable",
        "disable", "remove", "setting", "source",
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
