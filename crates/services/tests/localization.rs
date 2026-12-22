use std::{env, fs, process::Command};

use anyhow::{Context, Result};
use pagermaid_model::Event;
use pagermaid_router::{Dialect, Registration};
use pagermaid_services::{localized_builtin_registrations, Services};
use serde_json::Value;
use tempfile::tempdir;

const PROBE: &str = "PAGERMAID_SERVICES_LOCALE_PROBE";

#[test]
fn localized_commands_use_yaml_environment_and_english_fallback() -> Result<()> {
    let Some(scenario) = env::var_os(PROBE) else {
        // Each process gets its own language environment. Parallel tests and
        // applications in the same test harness retain their environment.
        for (scenario, lang) in [
            ("unset", None),
            ("english", None),
            ("template", None),
            ("override", Some("zh-tw")),
        ] {
            let mut child = Command::new(env::current_exe()?);
            child
                .args([
                    "--exact",
                    "localized_commands_use_yaml_environment_and_english_fallback",
                    "--nocapture",
                ])
                .env(PROBE, scenario)
                .env_remove("PGM_LANGUAGE");
            if let Some(lang) = lang {
                child.env("PGM_LANGUAGE", lang);
            }
            let result = child.output()?;
            assert!(
                result.status.success(),
                "{scenario}: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return Ok(());
    };
    let temp = tempdir()?;
    let data = temp.path().join("data");
    fs::create_dir(&data)?;
    let config = data.join("config.yml");
    let catalog = match scenario.to_str().context("non-UTF-8 test scenario")? {
        "unset" => {
            fs::write(&config, "timezone: UTC\n")?;
            include_str!("../../../languages/built-in/en.yml")
        }
        "english" => {
            fs::write(&config, "application_language: en\n")?;
            include_str!("../../../languages/built-in/en.yml")
        }
        "template" => {
            fs::write(&config, include_bytes!("../../../config.gen.yml"))?;
            include_str!("../../../languages/built-in/zh-cn.yml")
        }
        "override" => {
            fs::write(&config, include_bytes!("../../../config.gen.yml"))?;
            include_str!("../../../languages/built-in/zh-tw.yml")
        }
        _ => anyhow::bail!("unknown localization test scenario"),
    };
    let text: Value = serde_yaml_ng::from_str(catalog)?;
    let t = |key: &str| text[key].as_str().unwrap();
    let services = Services::open(&data)?;
    let run = |command: &str| -> Result<String> {
        let event: Event = serde_json::from_value(serde_json::json!({
            "id":5, "chat_id":123, "sender_id":123, "outgoing":true, "text":command,
        }))?;
        Ok(services
            .handle(&event)?
            .into_iter()
            .next()
            .context("missing command response")?
            .text)
    };
    let language = services.language()?;
    let mut registered = localized_builtin_registrations(&language);
    let snapshot = serde_json::json!({"connected":true, "active_updates":2, "uptime_seconds":40, "updates_completed":11});
    let mut status_event: Event = serde_json::from_value(serde_json::json!({
        "id":29, "chat_id":123, "sender_id":123, "outgoing":true, "text":",status health", "topic_id":6,
    }))?;
    let reply = services.invoke_status_health(&status_event, "health", &registered, &snapshot)?;
    let health = &reply[0].text;
    assert_eq!(reply[0].extra["topic_id"], 6);
    status_event.raw = Some(serde_json::json!({"forwarded":true}));
    assert!(services
        .invoke_status_health(&status_event, "health", &registered, &snapshot)?
        .is_empty());
    let before = run(",prefix")?;
    if scenario == "unset" {
        assert_eq!(health, &snapshot.to_string());
        assert!(before.starts_with("Active prefixes:"));
        assert_eq!(run(",prefix set !!")?, "Active prefixes: !!\n!!prefix set PREFIX ... | add PREFIX ... | remove PREFIX ... | reset");
        assert!(run("!!help_raw")?.starts_with("Commands:"));
        assert!(run("!!status")?.contains("Uptime:"));
        return Ok(());
    }
    for key in [
        "health_connection",
        "health_active",
        "status_online",
        "status_uptime",
    ] {
        assert!(health.contains(t(key)), "{key}: {health}");
    }
    assert!(health.contains("11"));
    let prefix_row = registered.iter().find(|r| r.handler == "prefix").unwrap();
    assert_eq!(prefix_row.metadata["description"], t("prefix_des"));
    assert_eq!(prefix_row.metadata["parameters"], t("prefix_parameters"));
    assert!(before.contains(t("prefix_active")));
    assert!(before.contains(&t("prefix_usage").replace("{command}", ",prefix")));
    assert_eq!(
        run(",prefix set !!")?,
        format!(
            "{}\n!!\n{}",
            t("prefix_active"),
            t("prefix_next").replace("{command}", "!!prefix")
        )
    );
    let invalid = run("!!prefix set /")?;
    assert!(invalid.contains(t("prefix_invalid")));
    assert!(invalid.contains(&t("prefix_usage").replace("{command}", "!!prefix")));

    let list = run("!!help_raw")?;
    for key in ["help_list", "help_send", "help_see"] {
        assert!(list.contains(t(key)), "{key}: {list}");
    }
    let detail = run("!!help prefix")?;
    for key in [
        "use_method",
        "need_permission",
        "prefix_des",
        "prefix_parameters",
    ] {
        assert!(detail.contains(t(key)), "{key}: {detail}");
    }
    let mut plugin = Registration::command(Dialect::Pyro, "sample", "prefix", "prefix");
    plugin
        .metadata
        .insert("description".into(), "Plugin-owned description!".into());
    registered.push(plugin);
    let help_event: Event = serde_json::from_value(serde_json::json!({
        "id":30,"chat_id":123,"sender_id":123,"outgoing":true,"text":"!!help pyro:prefix",
    }))?;
    let help = services.invoke_builtin(&help_event, "help", "pyro:prefix", &registered)?;
    assert!(help[0].text.contains("Plugin-owned description!"));
    assert!(!help[0].text.contains(t("prefix_des")));
    services.set_sudo_member(999, true)?;
    services.set_sudo_enabled(true)?;
    let incoming: Event = serde_json::from_value(serde_json::json!({
        "id":31,"chat_id":999,"sender_id":999,"text":"/help prefix",
    }))?;
    assert_eq!(services.handle(&incoming)?[0].text, t("help_no_permission"));

    let status = run("!!status")?;
    for key in ["status_hint", "status_pgm", "status_uptime"] {
        assert!(status.contains(t(key)), "{key}: {status}");
    }
    services.set_config("application_language", &serde_json::json!("en"))?;
    let next = run("!!status")?;
    if scenario == "override" {
        assert!(next.contains(t("status_hint")));
    } else {
        assert!(next.contains("RustMaid running status"));
    }
    Ok(())
}
