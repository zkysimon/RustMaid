use std::{env, fs, process::Command};

use anyhow::{Context, Result};
use pagermaid_model::{Action, Event, TextEntity, TextStyle};
use pagermaid_router::{Dialect, Registration};
use pagermaid_services::{
    i18n::Catalog, localized_builtin_registrations, Services, StatusSnapshot,
};
use serde_json::Value;
use tempfile::tempdir;

mod support;
use support::assert_spans;

const PROBE: &str = "PAGERMAID_SERVICES_LOCALE_PROBE";

fn assert_local_status(action: &Action, language: &Catalog) -> Result<()> {
    let t = |key: &'static str, fallback: &'static str| language.text(key, fallback);
    let mut lines = action.text.lines();
    let heading = lines.next().context("missing status heading")?;
    let version = pagermaid_model::VERSION;
    let mut expected = Vec::new();
    if language.is_configured() {
        assert_eq!(heading, t("status_hint", "RustMaid running status"));
        expected.push((TextStyle::Bold, heading));
    } else {
        assert_eq!(heading, format!("RustMaid {version}"));
        expected.extend([(TextStyle::Bold, "RustMaid"), (TextStyle::Code, version)]);
    }
    let fields: std::collections::BTreeMap<_, _> = lines
        .clone()
        .filter_map(|line| line.split_once(": "))
        .collect();
    assert_eq!(
        fields[t("status_platform", "Host platform")],
        format!("{} ({})", std::env::consts::OS, sysinfo::System::cpu_arch())
    );
    if let Some(kernel) = sysinfo::System::kernel_version().filter(|s| !s.is_empty()) {
        assert_eq!(fields[t("status_release", "Kernel version")], kernel);
    }
    assert_eq!(fields[t("status_runtime", "Runtime")], "Rust");
    for (key, fallback) in [
        ("status_name", "Host name"),
        ("status_python", "Python version"),
        ("status_pyrogram", "Pyrogram version"),
        ("status_telethon", "Telethon version"),
    ] {
        assert!(!fields.contains_key(t(key, fallback)));
    }
    assert_eq!(
        fields[t("status_uptime", "Uptime")],
        t("status_uptime_under_day", "less than a day")
    );
    let rows = pagermaid_services::builtin_registrations();
    if language.is_configured() {
        assert_eq!(fields[t("status_pgm", "RustMaid version")], version);
        assert_eq!(
            fields[t("command", "Commands")],
            rows.iter()
                .filter(|r| r.command.is_some())
                .count()
                .to_string()
        );
    } else {
        assert_eq!(fields["Registered handlers"], rows.len().to_string());
    }

    let scope = t("status_process_system", "process / system");
    let cpu = format!("{} ({scope})", t("status_cpu", "CPU Usage"));
    let ram = format!("{} ({scope})", t("status_ram", "RAM Usage"));
    let swap = t("status_swap", "SWAP Usage");
    let mut os = sysinfo::System::new();
    os.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
    os.refresh_memory();
    assert_eq!(fields.contains_key(cpu.as_str()), !os.cpus().is_empty());
    assert_eq!(fields.contains_key(ram.as_str()), os.total_memory() > 0);
    assert_eq!(
        fields.contains_key(swap),
        os.total_memory() > 0 || os.total_swap() > 0
    );
    for line in lines {
        let (label, value) = line.split_once(": ").context("missing field value")?;
        if label == cpu || label == ram {
            let (process, host) = value
                .split_once(" / ")
                .context("missing process/system pair")?;
            for part in [process, host] {
                if part != "—" {
                    let percent: f64 = part
                        .strip_suffix('%')
                        .context("not a percentage")?
                        .parse()?;
                    assert!(percent.is_finite() && percent >= 0.0);
                }
                expected.push((TextStyle::Code, part));
            }
        } else {
            if label == swap {
                let percent: f64 = value
                    .strip_suffix('%')
                    .context("missing swap percent")?
                    .parse()?;
                assert!((0.0..=100.0).contains(&percent));
            }
            expected.push((TextStyle::Code, value));
        }
    }
    assert_spans(action, &expected);
    Ok(())
}

#[test]
fn localized_commands_use_yaml_environment_and_english_fallback() -> Result<()> {
    let Some(scenario) = env::var_os(PROBE) else {
        // Each process gets its own language environment. Parallel tests and
        // applications in the same test harness retain their environment.
        for (scenario, lang) in [
            ("unset", None),
            ("english", None),
            ("japanese", None),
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
        "japanese" => {
            fs::write(&config, "application_language: ja\n")?;
            include_str!("../../../languages/built-in/ja.yml")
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
    let run_action = |command: &str| -> Result<Action> {
        let event: Event = serde_json::from_value(serde_json::json!({
            "id":5, "chat_id":123, "sender_id":123, "outgoing":true, "text":command,
        }))?;
        services
            .handle(&event)?
            .into_iter()
            .next()
            .context("missing command response")
    };
    let run = |command: &str| Ok::<_, anyhow::Error>(run_action(command)?.text);
    let language = services.language()?;
    let mut registered = localized_builtin_registrations(&language);
    let snapshot = StatusSnapshot {
        connected: true,
        uptime_seconds: 40,
        telegram_tl_layer: 233,
    };
    let status = registered
        .iter()
        .find(|r| r.handler == "status")
        .context("missing status registration")?;
    assert_eq!(status.metadata["parameters"], "");
    assert!(!registered
        .iter()
        .any(|r| r.parent.as_deref() == Some("status")));
    let mut status_event: Event = serde_json::from_value(serde_json::json!({
        "id":29, "chat_id":123, "sender_id":123, "outgoing":true, "text":",status health", "topic_id":6,
    }))?;
    let reply = services.invoke_status(&status_event, "health", &registered, snapshot)?;
    assert!(reply[0].text.contains("grammers (TL 233)"));
    assert!(reply[0]
        .text
        .contains(language.text("status_uptime_under_day", "less than a day")));
    assert_eq!(reply[0].extra["topic_id"], 6);
    status_event.raw = Some(serde_json::json!({"forwarded":true}));
    assert!(services
        .invoke_status(&status_event, "health", &registered, snapshot)?
        .is_empty());
    let before = run(",prefix")?;
    if scenario == "unset" {
        assert!(before.starts_with("Active prefixes:"));
        assert_eq!(run(",prefix set !!")?, "Active prefixes: !!\n!!prefix set PREFIX ... | add PREFIX ... | remove PREFIX ... | reset");
        assert!(run("!!help_raw")?.starts_with("Commands:"));
        assert_local_status(&run_action("!!status")?, &language)?;
        return Ok(());
    }
    let prefix_row = registered.iter().find(|r| r.handler == "prefix").unwrap();
    for (command, usage, description) in [
        ("help", "help_parameters", "help_des"),
        ("help_raw", "help_parameters", "help_raw_des"),
        ("lang", "lang_parameters", "lang_des"),
        ("alias", "alias_parameters", "alias_des"),
    ] {
        let row = registered.iter().find(|r| r.handler == command).unwrap();
        assert_eq!(row.metadata["parameters"], t(usage));
        assert_eq!(row.metadata["description"], t(description));
        let detail = run(&format!(",help {command}"))?;
        assert!(
            detail.contains(t(usage)) && detail.contains(t(description)),
            "{detail}"
        );
    }
    assert_eq!(
        run(",id")?,
        format!(
            "{}: 123\n{}: 123\n{}: 5",
            t("id_chat"),
            t("id_sender"),
            t("id_message")
        )
    );
    assert_eq!(run(",alias set status time")?, t("alias_exist"));
    assert_eq!(run(",alias del status")?, t("alias_no_exist"));
    assert_eq!(run(",sudo add 0")?, t("sudo_invalid_id"));
    if scenario == "japanese" {
        assert!(run(",lang")?.starts_with("現在の言語： ja"));
        assert!(run(",lang ja")?.starts_with("現在の言語： ja"));
        assert!(run(",help lang")?.contains("[言語コード]"));
        assert!(run(",id")?.starts_with("チャット: 123"));
    }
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
    let mut plugin =
        Registration::command(Dialect::Modify, "sample", "pluginprefix", "pluginprefix");
    plugin
        .metadata
        .insert("description".into(), "Plugin-owned description!".into());
    registered.push(plugin);
    let help_event: Event = serde_json::from_value(serde_json::json!({
        "id":30,"chat_id":123,"sender_id":123,"outgoing":true,"text":"!!help pluginprefix",
    }))?;
    let help = services.invoke_builtin(&help_event, "help", "pluginprefix", &registered)?;
    assert!(help[0].text.contains("Plugin-owned description!"));
    assert!(!help[0].text.contains(t("prefix_des")));
    services.set_sudo_member(999, true)?;
    services.set_sudo_enabled(true)?;
    let incoming: Event = serde_json::from_value(serde_json::json!({
        "id":31,"chat_id":999,"sender_id":999,"text":"/help prefix",
    }))?;
    assert_eq!(services.handle(&incoming)?[0].text, t("help_no_permission"));

    assert_local_status(&run_action("!!status")?, &language)?;
    services.set_config("application_language", &serde_json::json!("en"))?;
    let next = run("!!status")?;
    if scenario == "override" {
        assert!(next.contains(t("status_hint")));
    } else {
        assert!(next.contains("RustMaid running status"));
    }
    if scenario == "english" {
        let languages = temp.path().join("languages");
        fs::create_dir_all(&languages)?;
        fs::write(
            languages.join("custom.yml"),
            concat!(
                "status_parameters: '[obsolete-argument]'\n",
                "id_parameters: '[obsolete-argument]'\n",
                "ping_parameters: '[obsolete-argument]'\n",
                "time_parameters: '<Old Area>'\n",
                "help_des: 'Custom help'\n",
                "id_chat: 'Chat 🗨'\n",
                "lang_current_lang: 'Active language:'\n",
                "status_uptime_days: '🕰️ **{count}** `days` <literal>'\n",
            ),
        )?;
        assert!(run("!!lang")?.contains("custom"));
        run("!!lang custom")?;
        assert!(run("!!lang")?.starts_with("Active language: custom"));
        assert!(run("!!help help_raw")?.contains("Custom help"));
        assert!(run("!!id")?.starts_with("Chat 🗨: 123\nSender: 123"));
        let plain: Event = serde_json::from_value(serde_json::json!({
            "id":32, "chat_id":123, "sender_id":123, "topic_id":6, "outgoing":true, "text":"!!status",
        }))?;
        for name in ["status", "id", "ping"] {
            assert!(!run(&format!("!!help {name}"))?.contains("obsolete-argument"));
        }
        assert!(run("!!help time")?.contains("!!time [Old Area]"));
        let snapshot = StatusSnapshot {
            uptime_seconds: 12 * 86_400,
            connected: false,
            telegram_tl_layer: 233,
        };
        let actions = services.invoke_status(&plain, "", &registered, snapshot)?;
        let action = &actions[0];
        assert_eq!(action.extra["topic_id"], 6);
        let literal = "🕰️ **12** `days` <literal>";
        let offset = action.text.find(literal).context("missing custom uptime")?;
        let entities: Vec<TextEntity> = serde_json::from_value(action.extra["entities"].clone())?;
        assert!(entities.contains(&TextEntity {
            offset: action.text[..offset].encode_utf16().count(),
            length: literal.encode_utf16().count(),
            style: TextStyle::Code,
        }));
    }
    Ok(())
}
