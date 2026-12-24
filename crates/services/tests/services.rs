use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

use anyhow::Result;
use pagermaid_model::Event;
use pagermaid_router::{Dialect, Registration, Router};
use pagermaid_services::{builtin_registrations, Services};
use rusqlite::{params, Connection};
use serde_json::json;
use tempfile::tempdir;

const FIXTURE: &[u8] = include_bytes!("fixtures/sqlitedict-2.1.0.sqlite");

fn event(text: &str, outgoing: bool, sender: i64, chat: i64) -> Event {
    Event {
        id: 17,
        chat_id: chat,
        sender_id: sender,
        text: text.into(),
        outgoing,
        kind: "message".into(),
        topic_id: Some(9),
        raw: None,
    }
}

fn legacy_instance(path: &Path) -> Result<()> {
    fs::write(path.join("data.sqlite"), FIXTURE)?;
    fs::write(
        path.join("config.yml"),
        "timezone: UTC\nunknown:\n  tag: keep\n",
    )?;
    fs::write(path.join("alias.json"), "{ \"status\": \"st\" }\n")?;
    fs::write(path.join("gm_policy.csv"),
        "# production Casbin policy\np, default, plugins, access, allow\np, default, modules.ping, access, allow\n\
         p, operators, modules, access, allow\ng, operators, default\ng, 42, operators\n\
         g, -1000000000100, operators\np, 42, modules.status, ejection, allow\n\
         p, 77, modules.status, access, allow\np, 77, modules.status, access, deny\n")?;
    Ok(())
}

fn original_rows(db: &Connection) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut stmt = db.prepare("SELECT key, value FROM unnamed")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[test]
fn real_sqlitedict_migrates_without_reencoding_any_original_row() -> Result<()> {
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let path = dir.path().join("data.sqlite");
    let before = original_rows(&pagermaid_sqlite::open(&path)?)?;
    let policy_before = fs::read(dir.path().join("gm_policy.csv"))?;
    let alias_before = fs::read(dir.path().join("alias.json"))?;

    let services = Services::open(dir.path())?;
    assert_eq!(services.prefixes()?, ["!", "!!", "\u{1f375}"]);
    assert_eq!(services.sudo_members()?, [42, -1000000000100, 77]);
    assert!(services.sudo_enabled()?);
    assert_eq!(services.config()?["unknown"], json!({"tag":"keep"}));
    assert_eq!(services.aliases()?["status"], "st");
    assert_eq!(services.ignored_groups()?, [1212, -555]);
    assert_eq!(
        services.legacy_get_raw("plugin.private-object")?.as_ref(),
        before.get("plugin.private-object")
    );

    let other = pagermaid_sqlite::open(&path)?;
    assert_eq!(original_rows(&other)?, before);
    let data: Vec<u8> =
        other.query_row("SELECT value FROM third_party WHERE id=7", [], |r| r.get(0))?;
    assert_eq!(data, b"untouched");
    assert_eq!(
        other.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        37
    );
    assert_eq!(fs::read(dir.path().join("gm_policy.csv"))?, policy_before);
    assert_eq!(fs::read(dir.path().join("alias.json"))?, alias_before);

    // A second legacy connection and Rust operate on the same live row.
    let py_true: &[u8] = &[0x80, 5, 0x88, b'.'];
    other.execute(
        "INSERT INTO unnamed VALUES (?1, ?2)",
        params!["plugin.new", py_true],
    )?;
    assert_eq!(
        services.legacy_get_raw("plugin.new")?.as_deref(),
        Some(py_true)
    );
    services.update_prefixes("set", &["::".into()])?;
    let bytes: Vec<u8> = other.query_row(
        "SELECT value FROM unnamed WHERE key='pagermaid.command_prefixes'",
        [],
        |r| r.get(0),
    )?;
    let stored = serde_pickle::value_from_slice(&bytes, Default::default())?;
    assert_eq!(
        stored,
        serde_pickle::Value::Tuple(vec![serde_pickle::Value::String("::".into())])
    );
    drop(services);
    assert_eq!(Services::open(dir.path())?.prefixes()?, ["::"]);
    assert_eq!(
        original_rows(&other)?["plugin.private-object"],
        before["plugin.private-object"]
    );
    Ok(())
}

#[test]
fn legacy_user_chat_roles_denials_and_owner_only_prefix_survive_restart() -> Result<()> {
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let s = Services::open(dir.path())?;
    let chat = -1000000000100;
    let listed = event("/st", false, 42, chat);
    assert!(s.handle(&listed)?.is_empty()); // Listed sender's ejection wins over chat grant.
    assert!(!s.authorized(&event("/st", false, 77, chat), "modules.status")?);
    let unlisted = event("/st", false, 101, chat);
    let reply = &s.handle(&unlisted)?[0];
    assert_eq!(
        (reply.op.as_str(), reply.chat_id, reply.message_id),
        ("reply", chat, Some(17))
    );
    assert_eq!(reply.extra["topic_id"], 9);
    assert!(reply.extra["entities"].is_array());
    assert!(s.handle(&event("!!st", false, 101, chat))?.is_empty());
    assert!(s.handle(&event("/st", true, 42, chat))?.is_empty());
    assert!(s.handle(&event("/st", false, 0, chat))?.is_empty());

    s.set_permission("42", "system.prefix", true)?;
    assert!(s
        .handle(&event("/prefix set /", false, 42, chat))?
        .is_empty());
    assert_eq!(s.prefixes()?, ["!", "!!", "\u{1f375}"]);

    s.set_permission("42", "system.sudo", true)?;
    assert!(s
        .handle(&event("/sudo add 991", false, 42, chat))?
        .is_empty());
    assert!(!s.sudo_members()?.contains(&991));
    s.set_permission("42", "system.add", true)?;
    assert_eq!(s.handle(&event("/sudo add 991", false, 42, chat))?.len(), 1);
    assert!(s.sudo_members()?.contains(&991));
    assert!(s.authorized(&event("/ping", false, 991, 991), "modules.ping")?);
    assert!(fs::read_to_string(dir.path().join("gm_policy.csv"))?.contains("g, 991, default"));
    drop(s);
    let s = Services::open(dir.path())?;
    assert!(s.sudo_members()?.contains(&991));
    assert!(s.handle(&event("/sudo off", false, 991, 991))?.is_empty());
    assert!(s.sudo_enabled()?);
    Ok(())
}

#[test]
fn help_uses_the_selected_command_owner_before_checking_sudo_grants() -> Result<()> {
    let dir = tempdir()?;
    let services = Services::open(dir.path())?;
    services.update_prefixes("add", &["!!".into()])?;
    let language = services.language()?;
    let mut catalog = builtin_registrations();
    let plugin = |dialect, name: &str, label: &str| {
        let mut row = Registration::command(dialect, label, name, name);
        row.metadata.insert("description".into(), label.into());
        row
    };
    let mut other = plugin(Dialect::Modify, "flip", "Modify implementation");
    other.permission = Some("plugins.alternate_flip".into());
    catalog.extend([
        other,
        plugin(Dialect::Pyro, "flip", "Pyro implementation"),
        plugin(Dialect::Pyro, "ping", "Legacy ping"),
    ]);
    let help = |prefix: &str, name: &str, rows: &[Registration]| -> Result<String> {
        let text = format!("{prefix}help {name}");
        let packet = event(text.trim_end(), prefix != "/", 42, -7);
        Ok(services.invoke_builtin(&packet, "help", name, rows)?[0]
            .text
            .clone())
    };
    assert!(help(",", "ping", &catalog)?.contains("modules.ping"));
    let router = Router::new(services.router_config(None, &catalog)?, catalog.clone())?;
    let selected = router
        .route(&event(",flip", true, 42, -7))
        .next()
        .unwrap()
        .registration;
    for prefix in ["-", ",", "!!", "\u{ff0c}"] {
        let packet = event(&format!("{prefix}flip"), true, 42, -7);
        let matches: Vec<_> = router
            .route(&packet)
            .map(|call| call.registration)
            .collect();
        assert_eq!(matches, [selected.clone()]);
        assert!(help(prefix, "flip", &catalog)?.contains(&selected.plugin));
        assert!(help(prefix, "ping", &catalog)?.contains("modules.ping"));
    }
    let list = help(",", "", &catalog)?;
    assert_eq!(
        list.lines().next().unwrap(),
        format!("{}:", language.text("help_list", "Commands"))
    );
    assert_eq!(list.lines().nth(1), Some("flip"));

    services.set_sudo_member(42, true)?;
    services.set_sudo_enabled(true)?;
    for grant in [
        "modules.help",
        "plugins.ping",
        "plugins.flip",
        "plugins.alternate_flip",
        "-modules.ping",
    ] {
        services.set_permission("42", grant, true)?;
    }
    assert!(help("/", "flip", &catalog)?.contains(&selected.plugin));
    assert_eq!(
        help("/", "ping", &catalog)?,
        language.text("help_no_permission", "Unknown or unavailable command.")
    );
    assert_eq!(help("/", "", &catalog)?.lines().nth(1), Some("flip"));
    services.set_permission(
        "42",
        &format!("-{}", selected.permission_name().unwrap()),
        true,
    )?;
    assert_eq!(
        help("/", "flip", &catalog)?,
        language.text("help_no_permission", "Unknown or unavailable command.")
    );
    assert!(!help("/", "", &catalog)?
        .lines()
        .skip(1)
        .any(|line| line.contains("flip")));
    Ok(())
}

#[test]
fn builtin_actions_check_prefix_arguments_forwarding_and_live_configuration() -> Result<()> {
    let dir = tempdir()?;
    let s = Services::open(dir.path())?;
    let owner = |body| event(body, true, 11, -900);
    let action = &s.handle(&owner(",prefix set ! !p"))?[0];
    assert_eq!(action.op, "edit");
    assert!(action.text.contains("!pprefix"));
    assert!(s.handle(&owner(",ping"))?.is_empty());
    assert!(s.handle(&owner("!prefix reset"))?.is_empty()); // !p is the longest prefix.
    assert!(s.handle(&owner("!ping"))?.is_empty()); // !p consumes the start of ping.
    assert_eq!(s.handle(&owner("!pping"))?[0].text, "Pong!");
    assert!(s
        .invoke_builtin(
            &owner("!phelp"),
            "prefix",
            "reset",
            &builtin_registrations()
        )?
        .is_empty());
    let mut forwarded = owner("!pprefix reset");
    forwarded.raw = Some(json!({"forwarded":true}));
    assert!(s.handle(&forwarded)?.is_empty());
    s.handle(&owner("!palias set status sys"))?;
    assert_eq!(s.aliases()?["status"], "sys");
    assert!(s.handle(&owner("!pstatus"))?.is_empty());
    assert!(s.handle(&owner("!psys"))?[0].text.contains("RustMaid"));
    assert!(s.handle(&owner("!phelp_raw"))?[0].text.contains("sys"));
    s.set_config("disabled_cmd", &json!(["status"]))?;
    assert!(s.handle(&owner("!psys"))?.is_empty());
    assert!(s.handle(&owner("!psh echo hello"))?.is_empty());
    Ok(())
}

#[test]
fn invalid_prefix_recovery_and_invalid_policy_import_are_nondestructive() -> Result<()> {
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let path = dir.path().join("data.sqlite");
    fs::write(dir.path().join("gm_policy.csv"), "p, missing, fields\n")?;
    let before = original_rows(&pagermaid_sqlite::open(&path)?)?;
    assert!(Services::open(dir.path()).is_err());
    let db = pagermaid_sqlite::open(&path)?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'pm_%'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    assert_eq!(original_rows(&db)?, before);
    fs::write(dir.path().join("gm_policy.csv"), "")?;
    let s = Services::open(dir.path())?;
    s.legacy_put_raw("pagermaid.command_prefixes", b"broken")?;
    assert_eq!(s.prefixes()?, ["-", ",", "\u{ff0c}"]);
    assert_eq!(
        s.legacy_get_raw("pagermaid.command_prefixes")?.unwrap(),
        b"broken"
    );
    assert!(s.update_prefixes("set", &["/sudo".into()]).is_err());
    s.handle(&event(",prefix reset", true, 1, 1))?;
    assert_ne!(
        s.legacy_get_raw("pagermaid.command_prefixes")?.unwrap(),
        b"broken"
    );
    Ok(())
}

#[test]
fn historical_source_overrides_preserve_other_rows_and_ignore_retired_entries() -> Result<()> {
    let dir = tempdir()?;
    let services = Services::open(dir.path())?;
    let old = "https://old.example/";
    let mixed = "https://mixed.example/";
    let primary = json!({"pyro": old, "native": "https://primary.example/"});
    services.set_config("plugin_sources", &primary)?;
    services.set_config("plugin_catalog_remotes", &json!([[mixed, "native"]]))?;
    assert!(services.change_plugin_source(old, Some("modify"))?);
    assert!(services
        .change_plugin_source(mixed, Some("native"))
        .is_err());
    assert!(services.change_plugin_source(mixed, Some("pyro"))?);
    assert!(!services.change_plugin_source(mixed.trim_end_matches('/'), Some("modify"))?);
    assert!(services
        .change_plugin_source(mixed, Some("unknown"))
        .is_err());
    let config = services.config()?;
    assert_eq!(
        config["plugin_catalog_remotes"],
        json!([[mixed, "native"], [old, "modify"], [mixed, "pyro"]])
    );
    assert!(services.change_plugin_source(mixed, None)?);
    assert!(!services.change_plugin_source(mixed, None)?);
    let config = services.config()?;
    assert_eq!(config["plugin_catalog_remotes"], json!([[old, "modify"]]));
    assert_eq!(config["plugin_sources"], primary);
    Ok(())
}

#[test]
fn independent_connections_commit_without_lost_updates() -> Result<()> {
    let dir = tempdir()?;
    let count = 8i64;
    let gate = Arc::new(Barrier::new(count as usize));
    let mut tasks = Vec::new();
    for i in 1..=count {
        let dir = dir.path().to_owned();
        let gate = gate.clone();
        tasks.push(thread::spawn(move || -> Result<()> {
            gate.wait();
            let s = Services::open(&dir)?;
            s.update_prefixes("add", &[format!("!{i}")])?;
            s.set_sudo_member(i, true)?;
            s.set_alias(&format!("cmd{i}"), &format!("alias{i}"))?;
            s.set_config(&format!("k{i}"), &json!(i))?;
            s.set_plugin_setting(&format!("plugin{i}"), "same", Some(&i.to_string()))?;
            Ok(())
        }));
    }
    for task in tasks {
        task.join().unwrap()?;
    }
    let s = Services::open(dir.path())?;
    assert_eq!(s.sudo_members()?.len(), count as usize);
    assert_eq!(s.prefixes()?.len(), count as usize + 3);
    assert_eq!(s.aliases()?.len(), count as usize);
    assert_eq!(s.config()?.as_object().unwrap().len(), count as usize);
    let json_aliases: BTreeMap<String, String> =
        serde_json::from_slice(&fs::read(dir.path().join("alias.json"))?)?;
    assert_eq!(json_aliases, s.aliases()?);
    for i in 1..=count {
        assert_eq!(
            s.plugin_setting(&format!("plugin{i}"), "same")?,
            Some(i.to_string())
        );
    }
    Ok(())
}

#[test]
fn scoped_plugin_settings_and_legacy_dialects_persist() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("plugin_origins.json"),
        r#"{"clock":"modify","reader":"pyro"}"#,
    )?;
    fs::write(
        dir.path().join("plugin_dialects.json"),
        r#"{"clock":"pyro","reader":"modify","opaque":{"source":1}}"#,
    )?;
    let s = Services::open(dir.path())?;
    s.set_config("plugin_dialects", &json!({"clock":"modify"}))?;
    s.set_plugin_dialect("reader", Some("pyro"))?;
    s.set_plugin_setting("clock", "key", Some("clock-value"))?;
    s.set_plugin_setting("reader", "key", Some("reader-value"))?;
    drop(s);
    let s = Services::open(dir.path())?;
    assert_eq!(
        s.plugin_dialects()?,
        BTreeMap::from([
            ("clock".into(), "modify".into()),
            ("reader".into(), "pyro".into())
        ])
    );
    let data: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("plugin_dialects.json"))?)?;
    assert_eq!(data["opaque"], json!({"source":1}));
    assert_eq!(
        s.plugin_setting("clock", "key")?.as_deref(),
        Some("clock-value")
    );
    assert_eq!(
        s.plugin_setting("reader", "key")?.as_deref(),
        Some("reader-value")
    );
    Ok(())
}

#[test]
fn live_legacy_file_updates_and_interrupted_exports_reconcile() -> Result<()> {
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let s = Services::open(dir.path())?;
    fs::write(dir.path().join("alias.json"), r#"{"ping":"pong"}"#)?;
    assert_eq!(
        s.aliases()?,
        BTreeMap::from([("ping".into(), "pong".into())])
    );
    let user = event("/pong", false, 42, 42);
    assert_eq!(s.handle(&user)?[0].text, "Pong!");
    fs::write(dir.path().join("gm_policy.csv"), "g, 42, restricted\n")?;
    assert!(s.handle(&user)?.is_empty());

    // Same database state as an interrupted process immediately after COMMIT
    // and before publishing alias.json. Only the compatibility export remains.
    let db = pagermaid_sqlite::open(dir.path().join("data.sqlite"))?;
    db.execute("UPDATE pm_aliases SET alias='p' WHERE command='ping'", [])?;
    drop(s);
    let s = Services::open(dir.path())?;
    assert_eq!(s.aliases()?["ping"], "p");
    let file: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("alias.json"))?)?;
    assert_eq!(file["ping"], "p");
    Ok(())
}

#[test]
fn cached_rules_see_committed_sqlitedict_writes_and_current_permission_file() -> Result<()> {
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let s = Services::open(dir.path())?;
    let rows = builtin_registrations();
    let slash = event("/ping", false, 42, 42);
    let before = s.rules_for(&slash, &rows)?;
    assert!(before.sudo.contains("modules.ping"));
    assert!(!before.sudo.contains("modules.status"));

    let db = pagermaid_sqlite::open(dir.path().join("data.sqlite"))?;
    let prefixes = serde_pickle::to_vec(&vec!["?"], Default::default())?;
    db.execute(
        "UPDATE unnamed SET value=?1 WHERE key='pagermaid.command_prefixes'",
        [prefixes],
    )?;
    assert_eq!(s.rules_for(&slash, &rows)?.prefixes, ["?"]);
    assert_eq!(before.prefixes, ["!", "!!", "\u{1f375}"]);

    let policy = dir.path().join("gm_policy.csv");
    let mut old = fs::read_to_string(&policy)?;
    let at = fs::metadata(&policy)?.modified()?;
    old = old.replace("g, 42, operators", "g, 43, operators");
    fs::write(&policy, old)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&policy)?
        .set_modified(at)?;
    assert!(!s.rules_for(&slash, &rows)?.sudo.contains("modules.ping"));
    s.set_permission("42", "modules.ping", true)?;
    assert!(s.rules_for(&slash, &rows)?.sudo.contains("modules.ping"));
    s.set_sudo_enabled(false)?;
    assert!(s.rules_for(&slash, &rows)?.sudo.is_empty());
    Ok(())
}

#[test]
fn scoped_group_changes_preserve_the_other_marked_chat_and_invalid_changes_roll_back() -> Result<()>
{
    let dir = tempdir()?;
    legacy_instance(dir.path())?;
    let s = Services::open(dir.path())?;
    let rows = builtin_registrations();
    let mut user = event("!!ping", true, 10, -1212);
    assert!(s.rules_for(&user, &rows)?.ignored);
    s.set_group_ignored(-1212, false)?;
    assert!(!s.rules_for(&user, &rows)?.ignored);
    user.chat_id = -1_000_000_001_212;
    assert!(s.rules_for(&user, &rows)?.ignored);
    let file = fs::read(dir.path().join("alias.json"))?;
    let before = s.aliases()?;
    assert!(s
        .replace_aliases(&BTreeMap::from([
            ("a".into(), "b".into()),
            ("z".into(), "/ping".into()),
        ]))
        .is_err());
    assert_eq!(before, s.aliases()?);
    assert_eq!(file, fs::read(dir.path().join("alias.json"))?);
    assert!(s.set_role("42", "admin,extra", true).is_err());
    Ok(())
}

#[test]
fn owner_commands_observe_in_place_config_and_alias_updates_with_identical_metadata() -> Result<()>
{
    let dir = tempdir()?;
    let conf = dir.path().join("config.yml");
    let aliases = dir.path().join("alias.json");
    fs::write(&conf, "disabled_cmd: [help]\n")?;
    fs::write(&aliases, r#"{"ping":"a"}"#)?;
    let s = Services::open(dir.path())?;
    let rows = builtin_registrations();
    let owner = event(",a", true, 1, 1);
    assert_eq!(s.rules_for(&owner, &rows)?.aliases["ping"], "a");
    assert_eq!(s.handle(&owner)?[0].text, "Pong!");
    let stamp = fs::metadata(&aliases)?.modified()?;
    fs::write(&aliases, r#"{"ping":"b"}"#)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&aliases)?
        .set_modified(stamp)?;
    let stamp = fs::metadata(&conf)?.modified()?;
    fs::write(&conf, "disabled_cmd: [ping]\n")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&conf)?
        .set_modified(stamp)?;
    let update = event(",b", true, 1, 1);
    let live = s.rules_for(&update, &rows)?;
    assert_eq!(live.aliases["ping"], "b");
    assert!(live.disabled.contains("ping"));
    assert!(s.handle(&update)?.is_empty());
    Ok(())
}

#[test]
fn retired_component_state_survives_upgrade_and_normal_writes() -> Result<()> {
    let dir = tempdir()?;
    drop(Services::open(dir.path())?);
    let path = dir.path().join("data.sqlite");
    let db = pagermaid_sqlite::open(&path)?;
    db.execute("INSERT INTO pm_timers VALUES ('retired','due',0)", [])?;
    db.execute("INSERT INTO pm_kv VALUES ('retired','key','private')", [])?;
    drop(db);
    let services = Services::open(dir.path())?;
    services.set_plugin_setting("current", "key", Some("value"))?;
    drop(services);
    let db = pagermaid_sqlite::open(path)?;
    assert_eq!(
        db.query_row(
            "SELECT due_ms FROM pm_timers WHERE plugin='retired'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    assert_eq!(
        db.query_row("SELECT value FROM pm_kv WHERE plugin='retired'", [], |r| {
            r.get::<_, String>(0)
        })?,
        "private"
    );
    Ok(())
}

#[test]
fn plugin_help_emits_entities_for_markdown_not_html_or_raw_examples() -> Result<()> {
    let dir = tempdir()?;
    std::fs::write(dir.path().join("alias.json"), r#"{"openai":"ai"}"#)?;
    let s = Services::open(dir.path())?;
    for dialect in [Dialect::Modify, Dialect::Pyro] {
        let mut row = Registration::command(dialect, "pgm_openai", "openai", "openai");
        row.metadata
            .insert("parameters".into(), "[问题] &lt;选项&gt;".into());
        row.metadata.insert("description".into(), "🚀 **配置** __提示__\n`-ai set_api_key &lt;密钥&gt;`\n```x ** y\nz```\n<tag>literal</tag> 服务__a__b `unmatched".into());
        for handler in ["help", "help_raw"] {
            let a = &s.invoke_builtin(
                &event(&format!("-{handler} ai"), true, 25, -900),
                handler,
                "ai",
                std::slice::from_ref(&row),
            )?[0];
            let utf16: Vec<_> = a.text.encode_utf16().collect();
            let ranges: Vec<_> = a.extra["entities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| {
                    let i = e["offset"].as_u64().unwrap() as usize;
                    let end = i + e["length"].as_u64().unwrap() as usize;
                    (
                        e["type"].as_str().unwrap(),
                        String::from_utf16(&utf16[i..end]).unwrap(),
                    )
                })
                .collect();
            for (kind, text) in [
                ("code", "-ai [问题] <选项>"),
                ("bold", "配置"),
                ("italic", "提示"),
                ("code", "-ai set_api_key <密钥>"),
                ("pre", "x ** y\nz"),
            ] {
                assert!(ranges.contains(&(kind, text.to_owned())), "{ranges:?}");
            }
            assert!(a.text.contains("<tag>literal</tag> 服务__a__b `unmatched"));
            assert_eq!(a.extra["topic_id"], 9);
            assert_eq!(a.message_id, Some(17));
        }
    }
    Ok(())
}
