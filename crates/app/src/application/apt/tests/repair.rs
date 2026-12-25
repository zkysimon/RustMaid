use super::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU8, Ordering},
};

const OLD_QR: &str = "import rustmaid_missing_zbar_test_fixture\n";
const NEW_QR: &str = r#"from pagermaid.listener import listener
@listener(command="qr")
async def scan(message):
    pass
"#;
const STABLE: &str = r#"from pathlib import Path
from pagermaid.listener import listener
if Path("data/test_break_stable").exists():
    raise RuntimeError("fixture previously healthy plugin stopped loading")
@listener(command="stable")
async def respond(message):
    pass
"#;

async fn chat_update(runtime: &Runtime, rpc: &Mock, id: i64, command: &str) -> Result<String> {
    let mut request = event(command);
    request.id = id.try_into()?;
    runtime.dispatch(request).await?;
    let mut actions = rpc.0.lock().unwrap();
    // Slow generation replacement may send one delayed progress edit.
    // The final edit must still replace the same command in the same topic.
    assert!(matches!(actions.len(), 1 | 2));
    for action in actions.iter() {
        assert_eq!(
            (action.op.as_str(), action.chat_id, action.message_id),
            ("edit", -7, Some(id))
        );
        assert_eq!(action.extra["topic_id"], 2);
        assert!(!action.text.trim().is_empty());
    }
    if actions.len() == 2 {
        assert_ne!(actions[0].text, actions[1].text);
    }
    Ok(actions.drain(..).last().unwrap().text)
}

#[test]
fn repair_only_tolerates_unmodified_known_failures_in_the_right_family() -> Result<()> {
    use crate::application::check_repair_issues;
    let qr = json!({"family":"legacy","plugin":"qr","error":"dependency missing"});
    let worker = json!({"family":"legacy","plugin":null,"error":"worker unavailable"});
    let new = json!({"family":"legacy","plugin":"music","error":"new failure"});
    let changed_qr = [(Family::Legacy, "qr".to_owned())].into();
    let changed_music = [(Family::Legacy, "music".to_owned())].into();

    check_repair_issues(
        std::slice::from_ref(&qr),
        &changed_music,
        std::slice::from_ref(&qr),
    )?;
    assert!(check_repair_issues(
        std::slice::from_ref(&qr),
        &changed_qr,
        std::slice::from_ref(&qr)
    )
    .is_err());
    assert!(check_repair_issues(std::slice::from_ref(&qr), &changed_qr, &[new]).is_err());
    assert!(check_repair_issues(
        std::slice::from_ref(&worker),
        &changed_qr,
        std::slice::from_ref(&worker)
    )
    .is_err());
    assert!(check_repair_issues(
        std::slice::from_ref(&worker),
        &changed_qr,
        std::slice::from_ref(&qr)
    )
    .is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires PAGERMAID_TEST_LEGACY_HOST and its pinned Python SDK environment"]
async fn old_qr_does_not_block_other_updates_but_failed_replacement_rolls_back() -> Result<()> {
    let worker = PathBuf::from(
        std::env::var_os("PAGERMAID_TEST_LEGACY_HOST").context("select a built legacy host")?,
    );
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let instance = Instance::open(root)?;
    let revision = Arc::new(AtomicU8::new(1));
    let serving = revision.clone();
    let (base, server) = serve(move |path| {
        let state = serving.load(Ordering::SeqCst);
        let stable_version = state.min(3);
        let disabled_version = state.min(4);
        let qr_version = if state < 5 { 1 } else { 2 };
        let row = |name, version| {
            json!({
                "name":name,"version":version,"des_short":"fixture","supported":true,
                "section":"fixture","maintainer":"owner","size":"tiny"
            })
        };
        Some(match path {
            "/pyro/list.json" => br#"{"list":[]}"#.to_vec(),
            "/modify/list.json" => serde_json::to_vec(&json!({"list":[
                row("qr", qr_version), row("stable", stable_version),
                row("disabled_test", disabled_version)
            ]}))
            .unwrap(),
            "/modify/qr/main.py" => if state >= 6 { NEW_QR } else { OLD_QR }.as_bytes().to_vec(),
            "/modify/stable/main.py" => format!("{STABLE}\n# {stable_version}\n").into_bytes(),
            "/modify/disabled_test/main.py" => {
                format!("{OLD_QR}\n# {disabled_version}\n").into_bytes()
            }
            _ => return None,
        })
    })
    .await?;
    fs::write(root.join("data/config.yml"), format!(
        "git_source: '{base}/modify/'\nplugin_sources:\n  pyro: '{base}/pyro/'\n  modify: '{base}/modify/'\n"
    ))?;
    let catalog = Catalog::new(root)?;
    for name in ["qr", "stable", "disabled_test"] {
        catalog.install(&format!("modify:{name}")).await?;
    }
    catalog.set_enabled("modify:disabled_test", false).await?;
    let saved = root.join("data/fixture-private-state");
    fs::write(&saved, "keep")?;

    let rpc = Arc::new(Mock::default());
    let runtime = Runtime::open(instance, Some(&worker), rpc.clone())?;
    runtime.start_plugins().await?;
    assert_eq!(runtime.issues().await[0]["plugin"], "qr");
    assert!(!root.join("plugins/disabled_test.py").exists());
    let versions = || pagermaid_catalog::local_versions(root);

    revision.store(2, Ordering::SeqCst);
    // Exercise the former apt-update activation exactly: a strict generation
    // rejected a successful download when the unchanged old QR could not import.
    {
        let _guard = runtime.reload_lock.lock().await;
        let mut staged = Changes::default();
        assert!(available::stage(root, &Catalog::new(root)?, "stable", true, &mut staged).await?);
        let error = runtime.activate_packages(staged, false).await.unwrap_err();
        assert!(format!("{error:#}").contains("rustmaid_missing_zbar_test_fixture"));
        assert_eq!(versions()?["stable"], Some(1.0));
    }
    let reply = chat_update(&runtime, &rpc, 14, ",apt update stable").await?;
    assert!(reply.contains("Updated: stable"), "{reply}");
    assert_eq!(versions()?["stable"], Some(2.0));
    assert_eq!(runtime.issues().await[0]["plugin"], "qr");
    assert_eq!(fs::read_to_string(root.join("plugins/qr.py"))?, OLD_QR);

    revision.store(3, Ordering::SeqCst);
    let reply = chat_update(&runtime, &rpc, 15, ",apt update").await?;
    assert!(reply.contains("Updated: disabled_test, stable"), "{reply}");
    assert_eq!(versions()?["stable"], Some(3.0));
    assert_eq!(versions()?["disabled_test"], Some(3.0));
    assert!(root.join("plugins/disabled_test.py.disabled").is_file());
    assert_eq!(runtime.issues().await[0]["plugin"], "qr");

    // An unrelated formerly healthy plugin must still be validated.
    revision.store(4, Ordering::SeqCst);
    let break_stable = root.join("data/test_break_stable");
    fs::write(&break_stable, "")?;
    let reply = chat_update(&runtime, &rpc, 16, ",apt update disabled_test").await?;
    assert!(
        reply.contains("Previous plugin files were restored"),
        "{reply}"
    );
    assert!(!reply.contains("fixture") && !reply.contains(root.to_str().unwrap()));
    assert_eq!(versions()?["disabled_test"], Some(3.0));
    assert_eq!(runtime.issues().await[0]["plugin"], "qr");
    fs::remove_file(&break_stable)?;

    // A failed plugin can be replaced in place, but cannot be left broken by its own update.
    revision.store(5, Ordering::SeqCst);
    let manifests = root.join("data/plugin_catalog_sources.json");
    let old_manifest = fs::read(&manifests)?;
    let reply = chat_update(&runtime, &rpc, 17, ",apt update qr").await?;
    assert!(
        reply.contains("Previous plugin files were restored"),
        "{reply}"
    );
    assert!(!reply.contains("rustmaid_missing_zbar_test_fixture"));
    assert_eq!(versions()?["qr"], Some(1.0));
    assert_eq!(fs::read(&manifests)?, old_manifest);
    assert_eq!(fs::read_to_string(root.join("plugins/qr.py"))?, OLD_QR);

    revision.store(6, Ordering::SeqCst);
    let reply = chat_update(&runtime, &rpc, 18, ",apt update qr").await?;
    assert!(reply.contains("Updated: qr"), "{reply}");
    assert_eq!(versions()?["qr"], Some(2.0));
    assert_eq!(fs::read_to_string(root.join("plugins/qr.py"))?, NEW_QR);
    assert!(runtime.issues().await.is_empty());
    assert!(runtime
        .registered()
        .await
        .iter()
        .any(|r| r["plugin"] == "qr"));
    assert_eq!(fs::read_to_string(&saved)?, "keep");
    runtime.close_plugins().await?;
    server.abort();
    Ok(())
}
