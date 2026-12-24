use std::{env, fs, process::Command};

use anyhow::{Context, Result};
use pagermaid_model::{Action, Event, TextStyle};
use pagermaid_router::{Dialect, Registration};
use pagermaid_services::{builtin_registrations, Services};
use serde_json::{json, Value};
use sysinfo::System;
use tempfile::tempdir;

mod support;
use support::assert_spans;

fn packet(text: &str, outgoing: bool) -> Event {
    Event {
        id: 61,
        chat_id: -300,
        sender_id: 42,
        outgoing,
        text: text.into(),
        kind: "message".into(),
        topic_id: Some(17),
        raw: None,
    }
}

fn response(s: &Services, text: &str) -> Result<Action> {
    let action = s
        .handle(&packet(text, true))?
        .pop()
        .context("missing command reply")?;
    assert_eq!(
        (action.op.as_str(), action.chat_id, action.message_id),
        ("edit", -300, Some(61))
    );
    assert_eq!(action.extra["topic_id"], 17);
    Ok(action)
}

#[test]
fn help_lists_and_details_style_only_the_intended_literal_fragments() -> Result<()> {
    use TextStyle::{Bold, Code, TextLink};

    let dir = tempdir()?;
    let services = Services::open(dir.path().join("data"))?;
    services.set_config("application_language", &json!("en"))?;
    services.set_alias("help", "🧭guide")?;
    let alias = "🔎<a>&_`[name]";
    services.set_alias("search", alias)?;
    let parameters = "<🔣ARG> **literal** `&`";
    let description = "📚 [read](https://example.org/) **literal**\n<b>& more</b>";
    let mut plugin = Registration::command(Dialect::Modify, "sample", "search", "search");
    plugin
        .metadata
        .insert("parameters".into(), parameters.into());
    plugin
        .metadata
        .insert("description".into(), description.into());
    let mut rows = builtin_registrations();
    rows.retain(|row| row.handler == "id");
    rows.push(plugin);
    let run = |handler: &str, spelling: &str, args: &str| -> Result<Action> {
        let command = format!(",{spelling} {args}");
        services
            .invoke_builtin(&packet(command.trim_end(), true), handler, args, &rows)?
            .pop()
            .context("missing help response")
    };
    let lang = services.language()?;
    let title = format!("{}:", lang.text("help_list", "Commands"));
    let hint = format!(
        "{} \",🧭guide <{}>\" {}",
        lang.text("help_send", "Use"),
        lang.text("command", "command"),
        lang.text("help_see", "for details.")
    );
    let source = lang.text("help_source", "Source");
    let plugins = lang.text("help_plugin", "Plugins");
    let modules = lang.text("help_module", "Modules");
    let source_link = TextLink("https://github.com/zkysimon/RustMaid".into());
    let help = run("help", "🧭guide", "")?;
    assert_eq!(help.extra["no_webpage"], true);
    assert_eq!(help.extra["topic_id"], 17);
    assert_eq!(
        help.text,
        format!("{title}\n{alias}\n{hint}\n{source} {plugins} {modules}")
    );
    assert_spans(
        &help,
        &[
            (Bold, &title),
            (Code, alias),
            (Bold, &hint),
            (source_link.clone(), source),
            (TextLink("https://index.xtaolabs.com/".into()), plugins),
            (
                TextLink(
                    "https://github.com/zkysimon/RustMaid/blob/main/crates/services/README.md"
                        .into(),
                ),
                modules,
            ),
        ],
    );
    let raw = run("help_raw", "help_raw", "")?;
    assert_eq!(raw.extra["no_webpage"], true);
    assert_eq!(raw.text, format!("{title}\nid, {alias}\n{hint} {source}"));
    assert_spans(
        &raw,
        &[
            (Bold, &title),
            (Code, "id"),
            (Code, alias),
            (Bold, &hint),
            (source_link, source),
        ],
    );

    let usage = format!("{}:", lang.text("use_method", "Usage"));
    let required = format!("{}:", lang.text("need_permission", "Permission"));
    let example = format!(",{alias} {parameters}");
    for detail in [
        run("help", "🧭guide", alias)?,
        run("help_raw", "help_raw", alias)?,
    ] {
        assert_eq!(
            detail.text,
            format!("{usage} {example}\n{required} plugins.search\n📚 [read](https://example.org/) **literal**\n& more")
        );
        assert_eq!(detail.extra["no_webpage"], true);
        assert_spans(
            &detail,
            &[
                (Bold, &usage),
                (Code, &example),
                (Bold, &required),
                (Code, "plugins.search"),
                (Bold, "& more"),
            ],
        );
    }
    Ok(())
}

#[test]
fn ids_aliases_and_sudo_preserve_numeric_and_user_supplied_values() -> Result<()> {
    use TextStyle::{Bold, Code, Italic};

    let root = tempdir()?;
    let services = Services::open(root.path().join("data"))?;
    let ids = response(&services, ",id")?;
    assert_eq!(ids.text, "Chat: -300\nSender: 42\nMessage: 61\nTopic: 17");
    assert_spans(
        &ids,
        &[
            (Bold, "Chat"),
            (Code, "-300"),
            (Bold, "Sender"),
            (Code, "42"),
            (Bold, "Message"),
            (Code, "61"),
            (Bold, "Topic"),
            (Code, "17"),
        ],
    );
    let alias = "🧩_`**<raw>&";
    services.set_alias("status", alias)?;
    let aliases = response(&services, ",alias list")?;
    assert!(aliases.text.ends_with(&format!("\nstatus > {alias}")));
    assert_spans(&aliases, &[(Code, "status"), (Code, alias)]);

    let language = services.language()?;
    let on = response(&services, ",sudo on")?;
    let state = language.text("sudo_enable", "Sudo is enabled.");
    let empty = language.text("sudo_no_sudo", "No sudo administrators have been added.");
    assert_eq!(on.text, format!("{state}\n{empty}"));
    assert_spans(&on, &[(Italic, state), (Bold, empty)]);
    assert!(response(&services, ",sudo on")?
        .extra
        .get("entities")
        .is_none());
    let missing = language.text("sudo_no", "The peer is not in the sudo list.");
    for command in [",sudo remove 812", ",sudo uaddp modules.id 812"] {
        let denied = response(&services, command)?;
        assert_eq!(denied.text, format!("{missing} 812"));
        assert_spans(&denied, &[(Italic, missing), (Code, "812")]);
    }
    let add = response(&services, ",sudo add 812")?;
    assert_spans(
        &add,
        &[
            (
                Italic,
                language.text("sudo_add", "Updated sudo membership for"),
            ),
            (Code, "812"),
        ],
    );
    let group = "🐈_`**";
    let rule = "plugins.<😺>&";
    services.set_role("812", group, true)?;
    services.set_permission(group, rule, true)?;
    let members = response(&services, ",sudo list")?;
    assert!(members.text.contains(&format!("812 - default {group}")));
    assert_spans(
        &members,
        &[
            (Bold, language.text("sudo_list", "Sudo administrators:")),
            (Code, "812"),
        ],
    );
    let group_list = response(&services, &format!(",sudo glist {group}"))?;
    let heading = format!(
        "{group} {}",
        language.text("sudo_group_list", "permissions:")
    );
    assert_eq!(group_list.text, format!("{heading}\n  • {rule}"));
    assert_spans(&group_list, &[(Bold, &heading), (Code, rule)]);

    let prefix = response(&services, ",prefix set 🧩_`**")?;
    assert!(prefix.text.contains("🧩_`**"));
    assert!(prefix.extra.get("entities").is_none());
    Ok(())
}

#[test]
fn sudo_usage_uses_the_active_alias_and_the_registered_subcommands() -> Result<()> {
    let root = tempdir()?;
    let services = Services::open(root.path().join("data"))?;
    services.set_alias("sudo", "admins")?;
    let children: Vec<_> = builtin_registrations()
        .into_iter()
        .filter(|row| row.parent.as_deref() == Some("sudo"))
        .filter_map(|row| row.command)
        .collect();
    let example = format!(",admins {}", children.join("|"));
    for command in [",admins", ",admins add one two"] {
        let usage = response(&services, command)?;
        assert!(usage.text.contains(&example));
        assert_eq!(
            usage.extra["entities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entity| entity["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["bold", "code"]
        );
    }
    Ok(())
}

#[test]
fn registered_commands_keep_their_owner_and_sudo_boundaries() -> Result<()> {
    let root = tempdir()?;
    let s = Services::open(root.path().join("data"))?;
    let rows = builtin_registrations();
    for (name, grant, sudo) in [
        ("time", "modules.time", true),
        ("lang", "system.lang", false),
        ("sysinfo", "modules.sysinfo", true),
    ] {
        let row = rows.iter().find(|r| r.handler == name).unwrap();
        assert!(row.builtin);
        assert_eq!(row.permission.as_deref(), Some(grant));
        assert_eq!(row.sudo, sudo);
    }
    s.set_sudo_member(42, true)?;
    s.set_sudo_enabled(true)?;
    let sudo_time = s.handle(&packet("/time UTC", false))?;
    assert_eq!(sudo_time.len(), 1);
    assert_eq!(sudo_time[0].op, "reply");
    assert_eq!(sudo_time[0].extra["topic_id"], 17);
    assert!(s.handle(&packet("/sysinfo", false))?.is_empty());
    s.set_permission("42", "modules.sysinfo", true)?;
    assert_eq!(s.handle(&packet("/sysinfo", false))?[0].op, "reply");
    s.set_permission("42", "system.lang", true)?;
    let denied = packet("/lang zh-cn", false);
    assert!(!s.authorized(&denied, "system.lang")?);
    assert!(!s.rules_for(&denied, &rows)?.sudo.contains("system.lang"));
    assert!(s.handle(&denied)?.is_empty());
    assert!(s
        .invoke_builtin(&denied, "lang", "zh-cn", &rows)?
        .is_empty());
    let mut forwarded = packet(",lang zh-cn", true);
    forwarded.raw = Some(json!({"forwarded":true}));
    assert!(s.handle(&forwarded)?.is_empty());
    assert!(!root.path().join("data/config.yml").exists());
    Ok(())
}

#[test]
fn language_changes_preserve_the_values_of_aliased_and_nested_external_keys() -> Result<()> {
    let root = tempdir()?;
    let data = root.path().join("data");
    fs::create_dir(&data)?;
    let file = data.join("config.yml");
    fs::write(&file, "application_language: &shared en\nplugin_language: *shared\nplugin:\n  application_language: en\n  ports: [1, 2]\n")?;
    let s = Services::open(&data)?;
    let mut expected: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&fs::read(&file)?)?;
    response(&s, ",lang ja")?;
    expected["application_language"] = "ja".into();
    let after: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&fs::read(&file)?)?;
    assert_eq!(after, expected);
    assert_eq!(Services::open(&data)?.config()?["plugin_language"], "en");
    Ok(())
}

#[test]
fn native_clock_language_and_system_info_through_live_commands() -> Result<()> {
    const PROBE: &str = "PAGERMAID_NATIVE_COMMAND_LOCALE_PROBE";
    let Some(scenario) = env::var_os(PROBE) else {
        for scenario in ["en", "zh-cn", "env"] {
            let mut child = Command::new(env::current_exe()?);
            child
                .args([
                    "--exact",
                    "native_clock_language_and_system_info_through_live_commands",
                    "--nocapture",
                ])
                .env(PROBE, scenario);
            for name in [
                "PGM_LANGUAGE",
                "PGM_REGION",
                "PGM_TIME_ZONE",
                "PGM_TIME_FORM",
                "PGM_DATE_FORM",
            ] {
                child.env_remove(name);
            }
            if scenario == "env" {
                child
                    .env("PGM_LANGUAGE", "zh-cn")
                    .env("PGM_REGION", "GB")
                    .env("PGM_TIME_FORM", "%z")
                    .env("PGM_DATE_FORM", "FROM_ENV");
            }
            let result = child.output()?;
            assert!(
                result.status.success(),
                "{scenario}: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return Ok(());
    };
    let scenario = scenario.to_str().unwrap();
    let source_lang = if scenario == "zh-cn" { "zh-cn" } else { "en" };
    let current_lang = if scenario == "env" {
        "zh-cn"
    } else {
        source_lang
    };
    let text: Value = serde_yaml_ng::from_str(if current_lang == "en" {
        include_str!("../../../languages/built-in/en.yml")
    } else {
        include_str!("../../../languages/built-in/zh-cn.yml")
    })?;
    let tr = |key: &str| text[key].as_str().unwrap();
    let dir = tempdir()?;
    let data = dir.path().join("data");
    fs::create_dir(&data)?;
    let file = data.join("config.yml");
    let original = format!("# Keep this comment and CRLFs.\r\napplication_language: \"{source_lang}\" # owner's preference\r\napplication_region: Invalid/Area\r\ndate_form: '📅`FROM_FILE` & <date>'\r\ntime_form: '%z'\r\napi_hash: 'private-fixture'\r\nplugin:\r\n  application_language: en\r\n");
    fs::write(&file, &original)?;
    let services = Services::open(&data)?;
    // Represents another program editing deployment configuration after startup.
    let external =
        format!("{original}external: {{enabled: true, token: 'keep this exact value'}}\r\n");
    fs::write(&file, &external)?;
    let lang_reply = response(&services, ",lang")?;
    assert_spans(
        &lang_reply,
        &[
            (TextStyle::Bold, tr("lang_current_lang")),
            (TextStyle::Code, current_lang),
            (TextStyle::Bold, tr("lang_all_lang")),
            (TextStyle::Code, "en"),
            (TextStyle::Code, "ja"),
            (TextStyle::Code, "zh-cn"),
            (TextStyle::Code, "zh-tw"),
        ],
    );
    let report = lang_reply.text;
    assert!(report.contains(tr("lang_current_lang")) && report.contains(current_lang));
    let codes = ["en", "ja", "zh-cn", "zh-tw"].join(tr("lang_separator"));
    assert!(report.contains(tr("lang_all_lang")) && report.contains(&codes));
    for bad in ["../zh-cn", "zz-missing", "en extra"] {
        assert_eq!(response(&services, &format!(",lang {bad}"))?.text, report);
        assert_eq!(fs::read(&file)?, external.as_bytes());
    }

    let clock = response(&services, ",time Asia/Kathmandu")?;
    let heading = format!("Asia/Kathmandu {}：", tr("time_time"));
    let stamp = if scenario == "env" {
        "FROM_ENV +0545"
    } else {
        "📅`FROM_FILE` & <date> +0545"
    };
    assert_eq!(clock.text, format!("{heading}\n{stamp}"));
    assert_spans(
        &clock,
        &[(TextStyle::Bold, &heading), (TextStyle::Code, stamp)],
    );
    let bad_time = response(&services, ",time Missing/Test")?;
    assert_eq!(bad_time.text, tr("arg_error"));
    assert!(bad_time.extra.get("entities").is_none());
    if scenario == "env" {
        assert!(response(&services, ",time")?
            .text
            .starts_with("Britain (UK)"));
    } else {
        assert_eq!(response(&services, ",time")?.text, tr("time_config"));
    }

    let help = response(&services, ",help sysinfo")?.text;
    assert!(
        help.contains(tr("status_platform"))
            && !help.contains("fastfetch")
            && !help.contains("neofetch")
    );
    let before = System::uptime();
    let info = response(&services, ",sysinfo")?;
    let after = System::uptime();
    assert_spans(&info, &[(TextStyle::Code, &info.text)]);
    let info = info.text;
    assert!(!info.contains("private-fixture") && !info.contains("keep this exact value"));
    let fields: std::collections::HashMap<_, _> =
        info.lines().filter_map(|l| l.split_once(": ")).collect();
    assert!(fields[tr("status_platform")].contains(&System::cpu_arch()));
    if let Some(name) = System::host_name().filter(|n| !n.is_empty()) {
        assert_eq!(fields[tr("status_name")], name);
    }
    if let Some(kernel) = System::kernel_version().filter(|n| !n.is_empty()) {
        assert_eq!(fields[tr("status_release")], kernel);
    }
    let seconds: Vec<u64> = fields[tr("status_uptime")]
        .split_whitespace()
        .map(|field| field[..field.len() - 1].parse())
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(seconds.len(), 4);
    let measured = seconds[0] * 86400 + seconds[1] * 3600 + seconds[2] * 60 + seconds[3];
    assert!((before..=after).contains(&measured));
    let mut os = System::new();
    os.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
    os.refresh_memory();
    if !os.cpus().is_empty() {
        assert!(fields["CPU"].ends_with(&format!("× {}", os.cpus().len())));
    }
    if os.total_memory() > 0 {
        let (_, total) = fields[tr("status_ram")]
            .split_once(" / ")
            .context("missing total RAM")?;
        let mut parts = total.split_whitespace();
        let number: f64 = parts.next().unwrap().parse()?;
        let unit = parts.next().unwrap();
        let power = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"]
            .iter()
            .position(|v| *v == unit)
            .unwrap() as i32;
        assert!((os.total_memory() as f64 / 1024f64.powi(power) - number).abs() <= 0.051);
    }
    if fs2::total_space(&data).is_ok_and(|total| total > 0) {
        assert!(fields[tr("sysinfo_disk")].contains(" / "));
    }

    let changed = response(&services, ",lang ja")?.text;
    if scenario == "env" {
        assert!(
            changed.contains("PGM_LANGUAGE") && changed.contains("ja") && changed.contains("zh-cn")
        );
    } else {
        assert!(changed.contains(tr("lang_change_to")) && changed.contains("ja"));
    }
    assert_eq!(
        fs::read_to_string(&file)?,
        external.replacen(
            &format!("\"{source_lang}\" # owner's preference"),
            "\"ja\" # owner's preference",
            1
        )
    );
    drop(services);
    let reopened = Services::open(&data)?;
    assert_eq!(reopened.config()?["application_language"], "ja");
    let effective = response(&reopened, ",lang")?.text;
    let next_lang = if scenario == "env" { "zh-cn" } else { "ja" };
    assert!(effective.lines().next().unwrap().ends_with(next_lang));
    Ok(())
}
