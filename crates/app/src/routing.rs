//! Bind a generation of wire registrations to the instance's live routing rules.

use std::sync::RwLock;

use anyhow::{anyhow, Context, Result};
use pagermaid_model::Event;
use pagermaid_router::{
    default_prefixes, Dispatch, Propagation, Registration, Router, RouterConfig,
};
use serde_json::Value;

use crate::contract::{is_builtin, Invoke, Rules};

pub struct Routes {
    wire: Vec<Value>,
    router: RwLock<Router>,
}

impl Routes {
    pub fn new(registrations: Vec<Value>) -> Result<Self> {
        let rows = registrations
            .iter()
            .enumerate()
            .map(|(slot, value)| {
                let mut row: Registration = serde_json::from_value(value.clone())
                    .with_context(|| format!("invalid registration at slot {slot}"))?;
                row.builtin = is_builtin(&row.plugin);
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            wire: registrations,
            router: RwLock::new(Router::new(RouterConfig::default(), rows)?),
        })
    }

    // Keep sender-specific grants and command disables out of the shared
    // index. The cursor owns its snapshot before any callback is awaited.
    pub(crate) fn plan(&self, event: &Event, rules: &Rules) -> Result<Dispatch> {
        let defaults;
        let prefixes = if rules.prefixes.is_empty() {
            defaults = default_prefixes();
            &defaults
        } else {
            &rules.prefixes
        };
        let current = |router: &Router| {
            router.config().prefixes == *prefixes && router.config().aliases == rules.aliases
        };
        let route = |router: &Router| {
            router.route_resolved(
                event,
                |row| {
                    row.command
                        .as_ref()
                        .is_none_or(|name| !rules.disabled.contains(name))
                        && !(row.plugin == crate::contract::MANAGEMENT
                            && row.parent.as_deref() == Some("apt")
                            && (rules.disabled.contains("apt")
                                || rules.disabled.contains(&row.handler)))
                },
                |row| rules.grants(row),
            )
        };
        {
            let reader = self
                .router
                .read()
                .map_err(|_| anyhow!("routing lock poisoned"))?;
            if current(&reader) {
                return Ok(route(&reader));
            }
        }
        let mut writer = self
            .router
            .write()
            .map_err(|_| anyhow!("routing lock poisoned"))?;
        if !current(&writer) {
            let config = RouterConfig {
                prefixes: prefixes.clone(),
                aliases: rules.aliases.clone(),
                ..RouterConfig::default()
            };
            *writer = Router::new(config, writer.registrations().cloned().collect())?;
        }
        Ok(route(&writer))
    }

    pub async fn dispatch(&self, event: &Event, rules: &Rules, invoker: &dyn Invoke) -> Result<()> {
        if rules.ignored {
            return Ok(());
        }
        let mut dispatch = self.plan(event, rules)?;
        let mut failures = Vec::new();
        while let Some(call) = dispatch.next() {
            let original = &self.wire[call.slot];
            let mut matched;
            let registration = if call.registration.command.is_some() {
                // Let the real SDK build its Match on the original event, even
                // if the instance renamed the command or used a multi-codepoint prefix.
                matched = original.clone();
                matched["matched_prefix"] = call.prefix.into();
                matched["matched_command"] = call.matched_command.into();
                &matched
            } else {
                original
            };
            match invoker.invoke(registration, event, &call.arguments).await {
                Ok(outcome) if outcome.stop => dispatch.complete(Propagation::Stop),
                Ok(outcome) if outcome.handled => dispatch.complete(Propagation::Handled),
                Ok(_) => dispatch.complete(Propagation::Skipped),
                Err(error) => {
                    dispatch.failed();
                    failures.push(error.context(format!(
                        "plugin {} handler {}",
                        call.registration.plugin, call.registration.handler
                    )));
                }
            }
        }
        if failures.len() == 1 {
            return Err(failures.pop().expect("one callback error"));
        }
        if !failures.is_empty() {
            let errors = failures
                .iter()
                .map(|e| format!("{e:#}"))
                .collect::<Vec<_>>();
            return Err(anyhow!(
                "{} callbacks failed\n{}",
                errors.len(),
                errors.join("\n")
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::contract::{CallbackResult, ACCOUNT_COMMANDS, MANAGEMENT};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(Value, Event, String)>>);

    #[async_trait]
    impl Invoke for Recorder {
        async fn invoke(&self, reg: &Value, event: &Event, args: &str) -> Result<CallbackResult> {
            self.0
                .lock()
                .unwrap()
                .push((reg.clone(), event.clone(), args.to_owned()));
            if reg["fail"] == true {
                return Err(anyhow!("lost the callback response"));
            }
            Ok(CallbackResult {
                actions: vec![],
                handled: reg["handler"] != "miss",
                stop: reg["handler"] == "stop",
            })
        }
    }

    impl Recorder {
        fn handlers(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(r, _, _)| r["handler"].as_str().unwrap().to_owned())
                .collect()
        }
    }

    fn event(text: &str, outgoing: bool) -> Event {
        serde_json::from_value(json!({"id":7,"chat_id":-12,"sender_id":77,"text":text,
            "kind":"message","outgoing":outgoing,"topic_id":42,"raw":{"test":"unchanged"}}))
        .unwrap()
    }

    #[tokio::test]
    async fn renamed_commands_use_per_registration_grants_on_original_packet() {
        let rows = vec![
            json!({"plugin":"one","handler":"p","dialect":"pyro","command":"stamp",
                   "permission":"plugins_root.stamp","sudo":true,"kind":"message","extra":true}),
            json!({"plugin":"two","handler":"m","dialect":"modify","command":"stamp",
                   "permission":"plugins.stamp","sudo":true,"kind":"message"}),
        ];
        let routes = Routes::new(rows).unwrap();
        let mut rules = Rules::default();
        rules.prefixes = vec!["👩‍💻".into(), "-".into()];
        rules.aliases.insert("stamp".into(), "mark".into());
        rules.sudo.insert("plugins.stamp".into());
        let recorder = Recorder::default();
        for (text, outgoing) in [
            ("/mark", false), // Only Modify is authorized. Pyro owns the shared alias.
            ("/stamp", false),
            ("👩‍💻mark", false),
            ("👩‍💻pyro:mark", true),
            ("-modify:mark", true),
        ] {
            routes
                .dispatch(&event(text, outgoing), &rules, &recorder)
                .await
                .unwrap();
        }
        assert!(recorder.handlers().is_empty());

        rules.sudo.insert("plugins_root.stamp".into());
        let original = event("/MaRk  x  y\n", false);
        routes.dispatch(&original, &rules, &recorder).await.unwrap();
        let owner = event("👩‍💻MARk owner", true);
        routes.dispatch(&owner, &rules, &recorder).await.unwrap();
        {
            let calls = recorder.0.lock().unwrap();
            assert_eq!(calls[0].1, original);
            assert_eq!(calls[0].2, " x  y\n");
            assert_eq!(calls[0].0["matched_prefix"], "/");
            assert_eq!(calls[0].0["matched_command"], "MaRk");
            assert_eq!(calls[1].1, owner);
            assert_eq!(calls[1].0["matched_prefix"], "👩‍💻");
            assert_eq!(calls[1].0["matched_command"], "MARk");
            assert_eq!(calls[1].0["extra"], true);
        }
        routes
            .dispatch(&event("-mark", true), &rules, &recorder)
            .await
            .unwrap();
        for grant in ["stamp", "*"] {
            rules.sudo = [grant.into()].into();
            routes
                .dispatch(&event("/mark", false), &rules, &recorder)
                .await
                .unwrap();
        }
        assert_eq!(recorder.handlers(), ["p"; 5]);
    }

    #[tokio::test]
    async fn native_alias_can_shadow_a_management_command_without_its_authority() {
        let routes = Routes::new(vec![
            json!({"plugin":MANAGEMENT,"handler":"restart","dialect":"pm","command":"restart",
                   "sudo":false,"need_admin":true}),
            json!({"plugin":"extension","handler":"custom","dialect":"pm","command":"bounce"}),
        ])
        .unwrap();
        let mut rules = Rules::default();
        rules.aliases.insert("bounce".into(), "restart".into());
        rules.sudo = ["system.restart".into(), "plugins.restart".into()].into();

        let owner = event(",restart", true);
        let protected = |rules: &Rules| {
            routes.plan(&owner, rules).unwrap().any(|call| {
                call.registration.plugin == MANAGEMENT && call.registration.handler == "restart"
            })
        };
        assert!(!protected(&rules));
        let recorder = Recorder::default();
        let incoming = event("/restart", false);
        routes.dispatch(&incoming, &rules, &recorder).await.unwrap();
        assert!(recorder.handlers().is_empty());
        rules.sudo.insert("plugins.bounce".into());
        routes.dispatch(&incoming, &rules, &recorder).await.unwrap();
        assert_eq!(recorder.handlers(), ["custom"]);

        rules.disabled.insert("bounce".into());
        assert!(protected(&rules));
        routes.dispatch(&incoming, &rules, &recorder).await.unwrap();
        routes.dispatch(&owner, &rules, &recorder).await.unwrap();
        assert_eq!(recorder.handlers(), ["custom", "restart"]);
    }

    #[tokio::test]
    async fn ignored_packets_and_disabled_commands_leave_sdk_filter_feedback_intact() {
        let rows = vec![
            json!({"plugin":"pm","handler":"command","dialect":"pm","command":"notify","kind":"message","priority":0}),
            json!({"plugin":"sdk","handler":"miss","dialect":"pyro","command":null,"kind":"raw","priority":1,"stop":true}),
            json!({"plugin":"sdk","handler":"taken","dialect":"pyro","command":null,"kind":"message","priority":1}),
            json!({"plugin":"sdk","handler":"closed","dialect":"pyro","command":null,"kind":"raw","priority":1}),
            json!({"plugin":"observe","handler":"observation","dialect":"pm","command":null,"kind":"message","priority":1}),
            json!({"plugin":"sdk2","handler":"stop","dialect":"modify","command":null,"kind":"raw","priority":2}),
            json!({"plugin":"after","handler":"late","dialect":"pm","command":null,"kind":"message","priority":3}),
        ];
        let routes = Routes::new(rows).unwrap();
        let mut rules = Rules::default();
        rules.disabled.insert("notify".into());
        let recorder = Recorder::default();
        let packet = event(",notify", true);
        routes.dispatch(&packet, &rules, &recorder).await.unwrap();
        assert_eq!(
            recorder.handlers(),
            ["miss", "taken", "observation", "stop"]
        );
        rules.ignored = true;
        routes.dispatch(&packet, &rules, &recorder).await.unwrap();
        assert_eq!(recorder.handlers().len(), 4);
    }

    #[tokio::test]
    async fn failed_observer_releases_other_dialects_and_reports_failure_after_delivery() {
        let rows = vec![
            json!({"plugin":"legacy","handler":"broken","dialect":"pyro","command":null,"kind":"raw","priority":-100,"stop":true,"fail":true}),
            json!({"plugin":"legacy","handler":"same-group","dialect":"pyro","command":null,"kind":"message","priority":-100}),
            json!({"plugin":"other","handler":"observe","dialect":"modify","command":null,"kind":"message","priority":2}),
            json!({"plugin":ACCOUNT_COMMANDS,"handler":"builtin","dialect":"pm","command":"ping","kind":"message","priority":3}),
        ];
        let mut installed = rows.clone();
        installed.push(json!({"plugin":"ping","handler":"component","dialect":"pm","command":"ping","kind":"message","priority":3}));
        for (registrations, handler) in [(installed, "component"), (rows, "builtin")] {
            let routes = Routes::new(registrations).unwrap();
            let recorder = Recorder::default();
            let err = routes
                .dispatch(&event(",ping", true), &Rules::default(), &recorder)
                .await
                .unwrap_err();
            assert_eq!(recorder.handlers(), [handler, "broken", "observe"]);
            assert!(format!("{err:#}").contains("lost the callback response"));
        }
    }

    #[tokio::test]
    async fn failed_and_skipped_commands_do_not_fall_back_to_a_shadowed_owner() {
        let routes = Routes::new(vec![
            json!({"plugin":"pyro","handler":"legacy-write","dialect":"pyro","command":"save","priority":1,"fail":true}),
            json!({"plugin":"other","handler":"duplicate","dialect":"pyro","command":"save","priority":2}),
            json!({"plugin":"modify","handler":"legacy-fallback","dialect":"modify","command":"save"}),
            json!({"plugin":ACCOUNT_COMMANDS,"handler":"builtin","dialect":"pm","command":"ping"}),
            json!({"plugin":"ping","handler":"native-write","dialect":"pm","command":"ping","fail":true}),
            json!({"plugin":ACCOUNT_COMMANDS,"handler":"builtin","dialect":"pm","command":"check"}),
            json!({"plugin":"extension","handler":"miss","dialect":"pm","command":"check"}),
            json!({"plugin":"three","handler":"observe","dialect":"pm","command":null,"kind":"raw","priority":3}),
        ]).unwrap();
        for (text, handler, fails) in [
            (",save", "legacy-write", true),
            ("-save", "legacy-write", true),
            (",ping", "native-write", true),
            (",check", "miss", false),
        ] {
            let recorder = Recorder::default();
            let result = routes
                .dispatch(&event(text, true), &Rules::default(), &recorder)
                .await;
            assert_eq!(result.is_err(), fails, "{text}");
            assert_eq!(recorder.handlers(), [handler, "observe"], "{text}");
        }
    }

    #[tokio::test]
    async fn prefix_switch_reuses_routes_and_management_stays_owner_only() {
        let routes = Routes::new(vec![
            json!({"plugin":MANAGEMENT,"handler":"reload","dialect":"pm",
            "command":"reload","kind":"message","sudo":false}),
        ])
        .unwrap();
        let mut rules = Rules::default();
        rules.sudo.insert("*".into());
        let recorder = Recorder::default();
        routes
            .dispatch(&event(",reload", true), &rules, &recorder)
            .await
            .unwrap();
        rules.prefixes = vec!["!!".into()];
        for (text, outgoing) in [(",reload", true), ("!!reload", false), ("/reload", false)] {
            routes
                .dispatch(&event(text, outgoing), &rules, &recorder)
                .await
                .unwrap();
        }
        routes
            .dispatch(&event("!!reload", true), &rules, &recorder)
            .await
            .unwrap();
        assert_eq!(recorder.handlers(), ["reload", "reload"]);
    }
}
