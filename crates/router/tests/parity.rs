use std::collections::{BTreeMap, BTreeSet};

use pagermaid_model::Event;
use pagermaid_router::{
    default_prefixes, update_prefixes, validate_prefixes, Dialect, Invocation, Propagation,
    Registration, Router, RouterConfig,
};
use serde_json::json;

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

fn event(text: &str, outgoing: bool, kind: &str) -> Event {
    Event {
        id: 8,
        chat_id: -100_000_123,
        sender_id: if outgoing { 77 } else { 42 },
        text: text.into(),
        outgoing,
        kind: kind.into(),
        topic_id: Some(51),
        raw: Some(json!({"sample": "preserve"})),
    }
}

fn config() -> RouterConfig {
    RouterConfig {
        prefixes: names(&["-", ",", "，", "."]),
        owner_id: Some(77),
        sudo_enabled: true,
        sudo: BTreeMap::from([(42, BTreeSet::from(["plugins".to_owned()]))]),
        ..RouterConfig::default()
    }
}

fn command(dialect: Dialect, plugin: &str, name: &str) -> Registration {
    Registration::command(dialect, plugin, name, name)
}

fn calls(router: &Router, text: &str, outgoing: bool) -> Vec<Invocation> {
    router.route(&event(text, outgoing, "message")).collect()
}

fn plugins(calls: Vec<Invocation>) -> Vec<String> {
    calls
        .into_iter()
        .map(|call| call.registration.plugin.clone())
        .collect()
}

#[test]
fn all_prefixes_and_sudo_select_the_same_legacy_implementation() {
    let pyro = command(Dialect::Pyro, "p", "name");
    let modify = command(Dialect::Modify, "m", "name");
    let mut cfg = config();
    cfg.prefixes.push("!!".into());
    for (rows, expected) in [
        (vec![modify.clone(), pyro.clone()], "p"),
        (vec![pyro.clone(), modify.clone()], "p"),
        (vec![modify], "m"),
        (vec![pyro], "p"),
    ] {
        let router = Router::new(cfg.clone(), rows).unwrap();
        for (text, outgoing) in [
            (",name", true),
            ("-name", true),
            (".name", true),
            ("，name", true),
            ("!!name", true),
            ("/name", false),
        ] {
            assert_eq!(
                plugins(calls(&router, text, outgoing)),
                [expected],
                "{text}"
            );
        }
    }
}

#[test]
fn old_qualifiers_and_wrong_direction_prefixes_do_not_invoke_commands() {
    let router = Router::new(
        config(),
        vec![
            command(Dialect::Modify, "m", "stamp"),
            command(Dialect::Pyro, "p", "stamp"),
        ],
    )
    .unwrap();
    for (text, outgoing) in [
        (".PYRO:stamp", true),
        (",mOdİfY:stamp", true),
        ("-PM:stamp", true),
        ("/modıfy:stamp", false),
        ("/pyro:stamp", false),
        ("/pm:stamp", false),
        ("/stamp", true),
        (".stamp", false),
    ] {
        assert!(calls(&router, text, outgoing).is_empty(), "{text}");
    }
}

#[test]
fn builtins_precede_pyro_and_modify_without_an_external_pm_dialect() {
    let mut cfg = config();
    cfg.sudo.insert(42, ["modules.ping".into()].into());
    let mut builtin = command(Dialect::Pm, "@pagermaid", "ping");
    builtin.builtin = true;
    let mut router = Router::new(
        cfg,
        vec![
            command(Dialect::Modify, "m", "ping"),
            command(Dialect::Pyro, "p", "ping"),
            builtin,
        ],
    )
    .unwrap();
    assert!(router
        .replace_registrations(vec![command(Dialect::Pm, "external", "ping")])
        .is_err());
    for (text, outgoing) in [
        (",ping", true),
        ("-ping", true),
        ("，PiNg", true),
        ("/ping", false),
    ] {
        assert_eq!(
            plugins(calls(&router, text, outgoing)),
            ["@pagermaid"],
            "{text}"
        );
    }
}

#[test]
fn former_qualifiers_can_be_part_of_a_registered_spelling() {
    let mut cfg = config();
    cfg.aliases.insert("echo".into(), "pyro:echo".into());
    let mut named = command(Dialect::Modify, "literal", "echo");
    named.aliases = names(&["pm:echo"]);
    let router = Router::new(
        cfg,
        vec![named, command(Dialect::Pyro, "pattern", r"modify:e\d+")],
    )
    .unwrap();
    for (prefix, spelling, outgoing, plugin) in [
        (".", "PyRo:eChO", true, "literal"),
        ("/", "PM:Echo", false, "literal"),
        ("，", "MoDiFy:e42", true, "pattern"),
    ] {
        let matches = calls(&router, &format!("{prefix}{spelling}  payload "), outgoing);
        assert_eq!(matches.len(), 1);
        let call = &matches[0];
        assert_eq!(call.registration.plugin, plugin);
        assert_eq!(call.prefix, prefix);
        assert_eq!(call.matched_command, spelling);
        assert_eq!(call.arguments, " payload ");
    }
}

#[test]
fn sender_membership_precedes_chat_and_grants_use_original_permissions() {
    let mut pyro = command(Dialect::Pyro, "p", "book");
    pyro.need_admin = true;
    let modify = command(Dialect::Modify, "m", "book");
    let mut cfg = config();
    cfg.aliases.insert("book".into(), "notes".into());
    cfg.sudo
        .insert(-100_000_123, BTreeSet::from(["plugins_root.book".into()]));
    cfg.sudo
        .get_mut(&42)
        .unwrap()
        .insert("plugins_root.notes".into());
    let router = Router::new(cfg.clone(), vec![pyro.clone(), modify.clone()]).unwrap();

    // The sender can use Modify and has a grant named after the alias. Pyro
    // owns the slash spelling and requires its original plugins_root.book.
    assert!(calls(&router, "/notes", false).is_empty());
    assert!(calls(&router, "/book", false).is_empty());
    let mut incoming = event("/notes", false, "message");
    incoming.sender_id = 91;
    assert_eq!(plugins(router.route(&incoming).collect()), ["p"]); // listed chat
    incoming.chat_id = -8;
    assert!(router.route(&incoming).next().is_none()); // neither is listed
    incoming.sender_id = 77;
    incoming.text = ".notes".into();
    assert_eq!(plugins(router.route(&incoming).collect()), ["p"]);

    cfg.sudo
        .get_mut(&42)
        .unwrap()
        .extend(names(&["plugins_root", "-plugins_root.book"]));
    let router = Router::new(cfg.clone(), vec![pyro.clone(), modify.clone()]).unwrap();
    assert!(calls(&router, "/notes", false).is_empty());
    cfg.sudo.get_mut(&42).unwrap().remove("-plugins_root.book");
    cfg.sudo_enabled = false;
    let router = Router::new(cfg, vec![pyro, modify]).unwrap();
    assert!(calls(&router, "/notes", false).is_empty());
}

#[test]
fn prefix_edits_validate_visible_characters_and_never_backtrack() {
    let mut router = Router::new(
        RouterConfig::default(),
        vec![
            command(Dialect::Modify, "m", "bcgo"),
            command(Dialect::Pyro, "p", "go"),
        ],
    )
    .unwrap();
    let values = names(&["a", "abc", "a", "👩‍💻", "!.*[\\", "Aß"]);
    assert_eq!(
        validate_prefixes(&values).unwrap(),
        names(&["a", "abc", "👩‍💻", "!.*[\\", "Aß"])
    );
    router.set_prefixes(values).unwrap();
    assert_eq!(plugins(calls(&router, "abcgo", true)), ["p"]);
    assert_eq!(plugins(calls(&router, "👩‍💻bcgo", true)), ["m"]);
    assert_eq!(plugins(calls(&router, "!.*[\\GO", true)), ["p"]);
    assert!(calls(&router, "aẞgo", true).is_empty());
    assert!(calls(&router, ",go", true).is_empty());
    for invalid in [
        "", "/sudo", "\u{fe0f}", "👩‍", "\u{200b}", "\u{2800}", "\u{3164}", "\0", "a b",
    ] {
        assert!(
            router.set_prefixes(names(&[invalid])).is_err(),
            "{invalid:?}"
        );
    }
    assert_eq!(plugins(calls(&router, "abcgo", true)), ["p"]);
    let old = names(&[".", "!!"]);
    assert_eq!(
        update_prefixes(&old, "add", &names(&["!!", "🙂"])).unwrap(),
        names(&[".", "!!", "🙂"])
    );
    assert_eq!(
        update_prefixes(&old, "remove", &names(&["."])).unwrap(),
        names(&["!!"])
    );
    assert!(update_prefixes(&old, "remove", &old).is_err());
    assert!(update_prefixes(&old, "remove", &names(&["?"])).is_err());
    assert!(update_prefixes(&old, "set", &[]).is_err());
    assert_eq!(
        update_prefixes(&old, "reset", &[]).unwrap(),
        default_prefixes()
    );
}

#[test]
fn literal_boundaries_and_unicode_do_not_consume_payload_whitespace() {
    let router = Router::new(
        config(),
        vec![
            command(Dialect::Modify, "root", "ski"),
            command(Dialect::Modify, "child", "ski now"),
        ],
    )
    .unwrap();
    for text in [
        ",ſKİ!",
        ",ski\r\n",
        ",ski\nx",
        ",ski\t",
        ",ski\u{a0}",
        ",ski\n\n",
        ", ski",
    ] {
        assert!(calls(&router, text, true).is_empty(), "{text:?}");
    }
    let output = calls(&router, ",ſKİ NoW  a  b\nc ", true);
    assert_eq!(output.len(), 2);
    assert_eq!(output[0].arguments, "NoW  a  b\nc ");
    assert_eq!(output[1].matched_command, "ſKİ NoW");
    assert_eq!(output[1].arguments, " a  b\nc ");
    assert_eq!(output[1].parameter, ["", "a", "", "b\nc", ""]);
    assert_eq!(calls(&router, ",ski\n", true)[0].arguments, "\n");
    assert_eq!(calls(&router, ",ski", true)[0].parameter.len(), 0);
}

#[test]
fn regex_renames_and_declared_aliases_deliver_only_once() {
    let mut cfg = config();
    cfg.aliases.insert("book".into(), r"(?:notes|b\d+)".into());
    let mut book = command(Dialect::Modify, "m", "book");
    book.aliases = names(&["notes", "notes own"]);
    let mut child = command(Dialect::Modify, "m", "page");
    child.parent = Some("book".into());
    let router = Router::new(cfg, vec![book, child]).unwrap();
    assert!(calls(&router, ".book", true).is_empty());
    assert_eq!(calls(&router, ".B421", true).len(), 1);
    assert!(calls(&router, ".modify:B421", true).is_empty());
    assert!(calls(&router, "/modify:B421", false).is_empty());
    assert_eq!(calls(&router, ".notes", true).len(), 1);
    assert_eq!(calls(&router, ".notes own", true).len(), 1);
    let calls = calls(&router, ".NOTES page  x", true);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registration.handler, "page");
    assert_eq!(calls[0].parameter, ["page", "", "x"]);
    assert_eq!(calls[0].arguments, " x");
    assert_eq!(calls[0].legacy_arguments(), "page  x");
}

fn listener(dialect: Dialect, handler: &str, kind: &str, priority: i32) -> Registration {
    let mut row = Registration::listener(dialect, "sample", handler, kind);
    row.priority = priority;
    row
}

#[test]
fn one_update_interleaves_sdks_and_obeys_filter_continue_group_and_global_stop() {
    let rows = vec![
        listener(Dialect::Pyro, "p-skip", "message", 5),
        listener(Dialect::Modify, "m", "raw", 5),
        listener(Dialect::Pyro, "p-continue", "new", 5),
        listener(Dialect::Modify, "n", "message", 5),
        listener(Dialect::Pyro, "p-handled", "*", 5),
        listener(Dialect::Pyro, "closed", "message", 5),
        listener(Dialect::Modify, "m2", "message", 5),
        listener(Dialect::Pyro, "next-group", "raw", 6),
        listener(Dialect::Modify, "stop", "message", 7),
        listener(Dialect::Modify, "after-stop", "message", 8),
    ];
    let router = Router::new(config(), rows).unwrap();
    let original = event("unrelated", false, "message");
    let mut dispatch = router.route(&original);
    let mut seen = Vec::new();
    while let Some(call) = dispatch.next() {
        let name = call.registration.handler.as_str();
        seen.push(name.to_owned());
        dispatch.complete(match name {
            "p-skip" => Propagation::Skipped,
            "p-continue" => Propagation::Continue,
            "stop" => Propagation::Stop,
            _ => Propagation::Handled,
        });
    }
    assert_eq!(
        seen,
        [
            "p-skip",
            "m",
            "p-continue",
            "n",
            "p-handled",
            "m2",
            "next-group",
            "stop"
        ]
    );
    assert_eq!(original, event("unrelated", false, "message"));
    let unknown = event("", false, "other");
    let ids: Vec<_> = router
        .route(&unknown)
        .map(|c| c.registration.handler.clone())
        .collect();
    assert_eq!(ids, ["m", "p-handled", "next-group"]);
}

#[test]
fn priorities_include_legacy_edit_and_sudo_groups_and_skipped_handlers_do_not_stop() {
    let mut stop = command(Dialect::Pyro, "p", "work");
    stop.priority = 7;
    stop.stop = true;
    let router = Router::new(
        config(),
        vec![
            stop,
            listener(Dialect::Modify, "before", "edited", 57),
            listener(Dialect::Modify, "after", "edited", 59),
        ],
    )
    .unwrap();
    let mut dispatch = router.route(&event("/work", false, "edit"));
    assert_eq!(dispatch.next().unwrap().registration.handler, "before");
    let work = dispatch.next().unwrap();
    assert_eq!(work.priority, 58);
    dispatch.complete(Propagation::Skipped);
    assert_eq!(dispatch.next().unwrap().registration.handler, "after");
    let runs: Vec<_> = router.route(&event(".work", true, "edit")).collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].priority, 8);
}

#[test]
fn registrations_from_the_winning_sdk_keep_their_filters_grants_and_groups() {
    let pyro = |handler, kind: &str, permission: &str, priority| {
        let mut row = Registration::command(Dialect::Pyro, "p", handler, "work");
        row.kind = kind.into();
        row.permission = Some(permission.into());
        row.priority = priority;
        row
    };
    let router = Router::new(
        config(),
        vec![
            pyro("denied", "edited", "plugins_root.work", -5),
            pyro("new", "message", "plugins.work", -4),
            pyro("duplicate", "edited", "plugins.work", 9),
            pyro("filter", "edited", "plugins.work", 1),
            pyro("accepted", "edited", "plugins.work", 1),
            listener(Dialect::Pyro, "same-group", "raw", 52),
            listener(Dialect::Pyro, "next-group", "raw", 53),
            command(Dialect::Modify, "m", "work"),
        ],
    )
    .unwrap();
    let mut dispatch = router.route(&event("/work", false, "edited"));
    assert_eq!(dispatch.next().unwrap().registration.handler, "filter");
    dispatch.complete(Propagation::Skipped);
    assert_eq!(dispatch.next().unwrap().registration.handler, "accepted");
    dispatch.complete(Propagation::Handled);
    assert_eq!(dispatch.next().unwrap().registration.handler, "next-group");
    assert!(dispatch.next().is_none());
}

#[test]
fn running_packet_pins_rows_and_failed_reloads_leave_the_previous_generation_intact() {
    let old = listener(Dialect::Modify, "old", "message", 4);
    let fresh = listener(Dialect::Modify, "new", "message", 3);
    let mut router = Router::new(config(), vec![old]).unwrap();
    let packet = event("notice", false, "message");
    let mut pinned = router.route(&packet);
    router.replace_registrations(vec![fresh.clone()]).unwrap();
    router.replace_registrations(vec![fresh]).unwrap();
    assert!(router
        .replace_registrations(vec![command(Dialect::Pyro, "invalid", "(")])
        .is_err());
    assert_eq!(pinned.next().unwrap().registration.handler, "old");
    let next: Vec<_> = router.route(&packet).collect();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].registration.handler, "new");
}

#[test]
fn wire_fields_roundtrip_with_explicit_kind_and_sudo() {
    let row: Registration = serde_json::from_value(json!({
        "plugin":"example","handler":"0","dialect":"pyro","command":"ping","kind":"edited","sudo":false
    })).unwrap();
    assert_eq!(serde_json::to_value(&row).unwrap()["dialect"], "pyro");
    let router = Router::new(config(), vec![row]).unwrap();
    assert!(calls(&router, ",ping", true).is_empty());
    assert_eq!(router.route(&event(",ping", true, "edit")).count(), 1);
    assert_eq!(router.route(&event("/ping", false, "edited")).count(), 0);
}

#[test]
fn regex_aliases_see_the_original_prefix_and_preserve_its_capture() {
    let mut cfg = config();
    cfg.aliases.insert("echo".into(), r"(?<=[,/])x\1".into());
    let router = Router::new(
        cfg,
        vec![
            command(Dialect::Pyro, "p", "echo"),
            command(Dialect::Modify, "anchor", "^absent"),
        ],
    )
    .unwrap();
    assert_eq!(plugins(calls(&router, ",x, payload", true)), ["p"]);
    assert_eq!(plugins(calls(&router, "/X/ payload", false)), ["p"]);
    assert!(calls(&router, ".x,", true).is_empty());
    assert!(calls(&router, ".absent", true).is_empty());
}

#[test]
fn each_unicode_scalar_matches_one_command_character() {
    let router = Router::new(
        config(),
        vec![
            command(Dialect::Pyro, "mixed", "βθκπρφ"),
            command(Dialect::Modify, "ligature", "ﬆ"),
            command(Dialect::Modify, "sharp", "ß"),
        ],
    )
    .unwrap();
    assert_eq!(plugins(calls(&router, ",ϐϑϰϖϱϕ", true)), ["mixed"]);
    assert_eq!(plugins(calls(&router, ".ﬅ", true)), ["ligature"]);
    assert_eq!(plugins(calls(&router, ".ẞ", true)), ["sharp"]);
    assert!(calls(&router, ".ss", true).is_empty());
    assert!(calls(&router, ".st", true).is_empty());
}

#[test]
fn builtin_commands_precede_observers_and_ordinary_events_keep_their_order() {
    let mut prefix = command(Dialect::Pm, "@pagermaid", "prefix");
    prefix.builtin = true;
    prefix.sudo = false;
    let router = Router::new(
        config(),
        vec![
            listener(Dialect::Pyro, "early", "raw", -100),
            listener(Dialect::Modify, "earlier", "messages", i32::MIN),
            listener(Dialect::Modify, "late-observer", "raw", -1),
            command(Dialect::Pyro, "legacy", "old"),
            prefix,
            {
                let mut ping = command(Dialect::Pm, "@pagermaid", "ping");
                ping.builtin = true;
                ping.permission = Some("plugins.ping".into());
                ping
            },
        ],
    )
    .unwrap();
    let handlers = |text, outgoing| {
        calls(&router, text, outgoing)
            .into_iter()
            .map(|call| call.registration.handler.clone())
            .collect::<Vec<_>>()
    };
    for (text, outgoing, handler) in [
        (",prefix", true, "prefix"),
        (".PiNg", true, "ping"),
        ("/ping", false, "ping"),
    ] {
        assert_eq!(
            handlers(text, outgoing),
            [handler, "earlier", "early", "late-observer"],
            "{text}"
        );
    }
    assert_eq!(
        handlers(".old", true),
        ["earlier", "early", "late-observer", "old"]
    );
    for (text, outgoing) in [("/prefix", false), (",pm:prefix", true), ("notice", false)] {
        assert_eq!(
            handlers(text, outgoing),
            ["earlier", "early", "late-observer"]
        );
    }
    let mut stopped = router.route(&event(".ping", true, "message"));
    assert_eq!(stopped.next().unwrap().registration.plugin, "@pagermaid");
    stopped.complete(Propagation::Stop);
    assert!(stopped.next().is_none());
}

#[test]
fn multiline_owner_code_preserves_payload_and_legacy_boundaries() {
    for name in ["sh", "eval"] {
        let mut builtin = command(Dialect::Pm, "@pagermaid", name);
        builtin.builtin = true;
        builtin.sudo = false;
        let router = Router::new(
            config(),
            vec![builtin, command(Dialect::Pyro, "ordinary", "probe")],
        )
        .unwrap();
        let code = "\nfor i in range(3):\n    print(i)";
        let routed = calls(&router, &format!("-{name}{code}"), true);
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].arguments, code);
        assert!(calls(&router, &format!("-probe{code}"), true).is_empty());
        assert!(calls(&router, &format!("/{name}{code}"), false).is_empty());
    }
}
