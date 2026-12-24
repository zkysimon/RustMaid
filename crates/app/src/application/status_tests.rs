use super::*;
use std::{fs, sync::Mutex as StdMutex};

#[derive(Default)]
struct Edits(StdMutex<Vec<Action>>);

#[async_trait]
impl Transport for Edits {
    async fn invoke(&self, action: Action) -> Result<Value> {
        ensure!(
            action.op == "edit",
            "unexpected status operation {}",
            action.op
        );
        self.0.lock().unwrap().push(action);
        Ok(Value::Null)
    }
}

#[tokio::test]
async fn status_ignores_extra_arguments_and_only_publishes_the_overview() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("config.yml"),
        "application_language: en\nstart_form: 'old-format-marker'\napi_hash: 'private-marker'\n",
    )?;
    let instance = Instance::open(root.path())?;
    // Rejected before worker startup, so this exercises a real admin-only
    // loader error without needing any particular Python installation.
    let reserved = crate::contract::MANAGEMENT;
    fs::write(
        root.path().join("plugins").join(format!("{reserved}.py")),
        "",
    )?;
    let edits = Arc::new(Edits::default());
    let runtime = Runtime::open(instance, None, edits.clone())?;
    runtime.start_plugins().await?;
    let admin = runtime.health_details().await;
    assert!(admin["uptime_seconds"].is_u64());
    assert_eq!(
        admin["plugin_load_errors"][0]["error"].as_str(),
        Some(format!("reserved plugin identity {reserved:?}").as_str()),
    );
    let services = runtime.builtins.services();
    services.set_alias("status", "st")?;
    let lang = services.language()?;
    for (index, text) in [",st", ",st health", ",st unrelated tail", ",help st"]
        .into_iter()
        .enumerate()
    {
        runtime.health.set_connected(index == 0);
        runtime.dispatch(serde_json::from_value(json!({
            "id":index + 1, "chat_id":42, "sender_id":42, "topic_id":5, "outgoing":true, "text":text,
        }))?).await?;
    }
    runtime.close_plugins().await?;
    let actions = edits.0.lock().unwrap();
    let [plain, old_tail, extra_tail, help] = actions.as_slice() else {
        bail!("expected one edit per command");
    };
    assert!(help.text.contains(",st") && !help.text.contains("health"));
    let fields = |a: &Action| -> Vec<String> {
        a.text
            .lines()
            .filter_map(|line| line.split_once(": ").map(|(label, _)| label.to_owned()))
            .collect()
    };
    assert_eq!(fields(plain), fields(old_tail));
    assert_eq!(fields(plain), fields(extra_tail));
    for (index, action) in [plain, old_tail, extra_tail].into_iter().enumerate() {
        assert_eq!(action.message_id, Some(index as i64 + 1));
        assert_eq!(action.extra["topic_id"], 5);
        assert_eq!(action.extra["native_rich"], true);
        assert!(action
            .text
            .contains(&format!("grammers (TL {})", pagermaid_telegram::TL_LAYER)));
        assert!(action
            .text
            .contains(lang.text("status_uptime_under_day", "less than a day")));
        let connection = if index == 0 {
            lang.text("status_online", "online")
        } else {
            lang.text("status_offline", "offline")
        };
        assert!(action.text.contains(&format!(
            "{}: {connection}",
            lang.text("health_connection", "Connection")
        )));
        for marker in [
            "old-format-marker",
            reserved,
            "reserved plugin identity",
            "private-marker",
            "updates_received",
            "active_updates",
        ] {
            assert!(!action.text.contains(marker));
        }
    }
    Ok(())
}
