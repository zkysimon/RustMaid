#[path = "support/backup.rs"]
mod fixture;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use anyhow::Result;
use pagermaid_backup::command::{self, FILENAME};
use serde_json::{json, Value};

fn app(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustmaid"))
        .arg("--root")
        .arg(root)
        .env("PAGERMAID_LEGACY_HOST", root.join("absent-worker"))
        .args(args)
        .output()
        .unwrap()
}

fn init(root: &Path) {
    let output = app(root, &["init"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn routed_owner_backup_is_local_and_failed_replacement_keeps_previous_archive() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    fs::write(
        root.join("data/config.yml"),
        "log: true\nlog_id: 999\napi_hash: synthetic-key\n",
    )?;
    fs::write(root.join("data/asset"), b"owned")?;
    fs::write(root.join("data/track.mp3.old"), b"omitted")?;
    fs::write(
        root.join("data/pagermaid-rust.session"),
        b"synthetic-session",
    )?;
    fs::write(root.join("plugins/old.py.disabled"), b"# approved")?;
    fs::write(root.join("outside"), b"excluded")?;
    let (event, message) = fixture::packet(31, ",backup", None);
    let event_file = root.join("events.jsonl");
    let script = root.join("rpc.jsonl");
    fs::write(&event_file, serde_json::to_string(&event)?)?;
    let edit = json!({"expect":{"op":"edit", "chat_id":42,"message_id":31}});
    let steps = [fixture::read(message), edit.clone(), edit];
    fs::write(
        &script,
        steps
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )?;
    let args = [
        "replay",
        event_file.to_str().unwrap(),
        "--responses",
        script.to_str().unwrap(),
    ];
    let output = app(root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actions: Vec<Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(actions.len(), 3); // one Telegram read and two edits, including with LOG enabled
    assert!(actions[2]["action"]["text"]
        .as_str()
        .unwrap()
        .contains(FILENAME));
    let previous = fs::read(root.join(FILENAME))?;
    assert!(!previous.is_empty());
    let dest = tempfile::tempdir()?;
    pagermaid_backup::restore(dest.path(), &root.join(FILENAME))?;
    for name in [
        "data/config.yml",
        "data/pagermaid-rust.session",
        "data/track.mp3.old",
        "outside",
    ] {
        assert!(!dest.path().join(name).exists(), "{name}");
        assert!(root.join(name).is_file());
    }
    assert!(dest.path().join("data/data.sqlite").is_file());
    assert_eq!(fs::read(dest.path().join("data/asset"))?, b"owned");
    assert_eq!(
        fs::read(dest.path().join("plugins/old.py.disabled"))?,
        b"# approved"
    );
    // An ordinary file hard-linked from outside the selected trees is rejected.
    fs::hard_link(root.join("outside"), root.join("data/second-name"))?;
    assert!(!app(root, &args).status.success());
    assert_eq!(previous, fs::read(root.join(FILENAME))?);
    Ok(())
}

#[test]
fn verified_recovery_uses_its_original_bytes_and_only_its_original_instance() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    fs::write(root.join("data/asset"), b"approved")?;
    let receipt = command::create(root, Path::new(env!("CARGO_BIN_EXE_rustmaid")))?;
    let before = fs::read(root.join(FILENAME))?;
    let verified = receipt.verify()?;
    fs::write(root.join("data/asset"), b"newer")?;
    let mut changed = before;
    changed[0] ^= 1;
    fs::write(root.join(FILENAME), changed)?;
    assert!(receipt.verify().is_err());
    assert_eq!(fs::read(root.join("data/asset"))?, b"newer");
    verified.restore()?;
    assert_eq!(fs::read(root.join("data/asset"))?, b"approved");
    Ok(())
}

#[test]
fn replay_recovery_requires_a_live_supervisor() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    let (event, message) = fixture::packet(32, ",recovery", Some(30));
    fs::write(root.join("events"), serde_json::to_string(&event)?)?;
    let steps = [
        fixture::read(message),
        json!({"expect":{"op":"edit","message_id":32,"chat_id":42}}),
    ];
    fs::write(
        root.join("rpc"),
        steps
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )?;
    let output = app(
        root,
        &[
            "replay",
            root.join("events").to_str().unwrap(),
            "--responses",
            root.join("rpc").to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    let language = pagermaid_services::Services::open(root.join("data"))?.language()?;
    let expected = language.text("recovery_supervisor", "running account supervisor");
    assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("rustmaid --root <instance> restore <archive>"));
    assert!(!root.join(FILENAME).exists());
    Ok(())
}

#[test]
fn backup_file_sends_the_local_bytes_to_the_owner_only() -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use grammers_tl_types::{functions as f, Deserializable};

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root);
    fs::write(root.join("data/asset"), b"backup test")?;
    let (event, message) = fixture::packet(31, ",backup file", None);
    fs::write(root.join("events"), serde_json::to_string(&event)?)?;
    let edit = json!({"expect":{"op":"edit", "chat_id":42,"message_id":31}});
    let steps = [
        fixture::read(message),
        edit.clone(),
        json!({"expect":{"op":"raw","chat_id":42},"value":{"tl":"tXVymQ=="}}),
        json!({"expect":{"op":"raw","chat_id":42},"value":{"tl":"fq8X4w=="}}),
        edit,
    ];
    fs::write(
        root.join("rpc"),
        steps
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )?;
    let output = app(
        root,
        &[
            "replay",
            root.join("events").to_str().unwrap(),
            "--responses",
            root.join("rpc").to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actions = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?;
    let body = |i: usize| STANDARD.decode(actions[i]["action"]["extra"]["tl"].as_str().unwrap());
    let upload = f::upload::SaveFilePart::from_boxed_bytes(&body(2)?)?;
    assert_eq!(upload.bytes, fs::read(root.join(FILENAME))?);
    let send = f::messages::SendMedia::from_boxed_bytes(&body(3)?)?;
    assert_eq!(send.peer, grammers_tl_types::enums::InputPeer::PeerSelf);
    Ok(())
}
