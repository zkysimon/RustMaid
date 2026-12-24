use anyhow::Result;
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use pagermaid_services::Services;
use serde_json::Value;

use crate::{contract::CallbackResult, transport::Transport};

pub use pagermaid_user_commands::registrations;

pub(crate) fn registrations_for(lang: &pagermaid_services::i18n::Catalog) -> Vec<Value> {
    if lang.is_configured() {
        pagermaid_user_commands::registrations_for(lang)
    } else {
        registrations()
    }
}

#[cfg(test)]
pub async fn configured_registrations(services: &Services) -> Result<Vec<Value>> {
    let services = services.clone();
    tokio::task::spawn_blocking(move || Ok(registrations_for(&services.language()?))).await?
}

/// Account commands share the runtime's active Telegram session and instance
/// services. Ordinary plugins receive only the underlying Telegram transport.
pub struct CommandTransport<'a> {
    telegram: &'a dyn Transport,
    services: &'a Services,
    owner: Option<i64>,
}

impl<'a> CommandTransport<'a> {
    pub fn new(telegram: &'a dyn Transport, services: &'a Services, owner: Option<i64>) -> Self {
        Self {
            telegram,
            services,
            owner,
        }
    }
}

#[async_trait]
impl Transport for CommandTransport<'_> {
    async fn invoke(&self, action: Action) -> Result<Value> {
        if pagermaid_user_commands::is_local_operation(&action.op) {
            let services = self.services.clone();
            return tokio::task::spawn_blocking(move || {
                pagermaid_user_commands::local_operation(&services, &action)
            })
            .await?;
        }
        match self.owner {
            Some(owner) => self.telegram.invoke_as_owner(owner, action).await,
            None => self.telegram.invoke(action).await,
        }
    }
}

pub(crate) struct Managed<'a>(pub(crate) &'a dyn Transport);

#[async_trait]
impl pagermaid_user_commands::Host for Managed<'_> {
    async fn language(&self) -> Result<pagermaid_services::i18n::Catalog> {
        let value = self
            .0
            .invoke(Action {
                op: "account.language".into(),
                chat_id: 0,
                message_id: None,
                text: String::new(),
                extra: Value::Null,
            })
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn invoke(&self, action: Action) -> Result<Value> {
        self.0.invoke(action).await
    }
}

pub async fn invoke(
    reg: &Value,
    event: &Event,
    args: &str,
    transport: &dyn Transport,
) -> Result<CallbackResult> {
    Ok(
        match pagermaid_user_commands::invoke(reg, event, args, &Managed(transport)).await? {
            Some(actions) => CallbackResult::handled(actions),
            None => CallbackResult::default(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct NoRpc;
    #[async_trait]
    impl Transport for NoRpc {
        async fn invoke(&self, action: Action) -> Result<Value> {
            panic!("unexpected Telegram action {}", action.op)
        }
    }

    #[tokio::test]
    async fn instance_language_and_environment_apply_to_registrations_and_replies() {
        const CHILD: &str = "PAGERMAID_TEST_ACCOUNT_LANGUAGE_CHILD";
        const TEST: &str = "user_commands::tests::instance_language_and_environment_apply_to_registrations_and_replies";
        if std::env::var_os(CHILD).is_none() {
            // Isolate the process-wide environment override from parallel tests.
            for language in [None, Some("en")] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .arg("--exact")
                    .arg(TEST)
                    .env(CHILD, "1")
                    .env_remove("PGM_LANGUAGE");
                if let Some(name) = language {
                    child.env("PGM_LANGUAGE", name);
                }
                let output = child.output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let services = Services::open(temp.path().join("data")).unwrap();
        let managed = CommandTransport::new(&NoRpc, &services, None);
        let ev: Event = serde_json::from_value(json!({"id":10, "chat_id":-7,"sender_id":42,
            "outgoing":true, "topic_id":3,"raw":{"self_id":42}}))
        .unwrap();
        for configured in [None, Some("en"), Some("zh-cn")] {
            if let Some(name) = configured {
                services
                    .set_config("application_language", &json!(name))
                    .unwrap();
            }
            let rows = configured_registrations(&services).await.unwrap();
            let ghost = rows.iter().find(|r| r["command"] == "ghost").unwrap();
            let outcome = invoke(ghost, &ev, "status", &managed).await.unwrap();
            let effective = std::env::var("PGM_LANGUAGE").ok();
            let (desc, reply) = match effective.as_deref().or(configured) {
                Some("zh-cn") => (
                    "设置公开用户名，省略用户名可将其清除。",
                    "当前对话未启用自动已读。",
                ),
                Some("en") => (
                    "Set or clear your public username.",
                    "Automatic read acknowledgements are disabled for this chat.",
                ),
                _ => (
                    "Set or clear your public username.",
                    "ghost is disabled for this chat.",
                ),
            };
            assert_eq!(
                rows.iter().find(|r| r["command"] == "username").unwrap()["description"],
                desc
            );
            assert_eq!(outcome.actions, vec![ev.response(reply)]);
        }
    }

    #[tokio::test]
    async fn status_reads_require_the_owner_or_an_enabled_command_specific_sudo_grant() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Nearest(AtomicUsize);
        #[async_trait]
        impl Transport for Nearest {
            async fn invoke(&self, action: Action) -> Result<Value> {
                assert_eq!(action.op, "raw");
                // Layer-233 help.getNearestDc and nearestDc("US", 2, 4).
                assert_eq!(action.extra, json!({"tl":"JjCzHw=="}));
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"tl":"dRcajgJVUwACAAAABAAAAA=="}))
            }
        }
        let root = tempfile::tempdir().unwrap();
        let services = Services::open(root.path().join("data")).unwrap();
        let rpc = Nearest(AtomicUsize::new(0));
        let managed = CommandTransport::new(&rpc, &services, None);
        let mut row = registrations()
            .into_iter()
            .find(|r| r["command"] == "connection")
            .unwrap();
        assert_eq!(row["permission"], "modules.connection");
        row["matched_prefix"] = "/".into();
        let mut ev: Event = serde_json::from_value(json!({"id":44,"chat_id":-7,"sender_id":77,
            "text":"/connection","kind":"edited","topic_id":9,"raw":{"self_id":42}}))
        .unwrap();
        assert!(!invoke(&row, &ev, "", &managed).await.unwrap().handled);
        services.set_sudo_member(77, true).unwrap();
        services
            .set_permission("77", "modules.connection", true)
            .unwrap();
        assert!(!invoke(&row, &ev, "", &managed).await.unwrap().handled);
        services.set_sudo_enabled(true).unwrap();
        let outcome = invoke(&row, &ev, "", &managed).await.unwrap();
        assert!(outcome.handled);
        assert_eq!(
            (
                outcome.actions[0].op.as_str(),
                outcome.actions[0].chat_id,
                outcome.actions[0].message_id
            ),
            ("reply", -7, Some(44))
        );
        assert_eq!(outcome.actions[0].extra["topic_id"], 9);
        assert!(outcome.actions[0].text.contains("US"));
        services
            .set_permission("77", "-modules.connection", true)
            .unwrap();
        assert!(!invoke(&row, &ev, "", &managed).await.unwrap().handled);
        services
            .set_permission("77", "-modules.connection", false)
            .unwrap();
        ev.raw.as_mut().unwrap()["forwarded"] = true.into();
        assert!(!invoke(&row, &ev, "", &managed).await.unwrap().handled);
        ev.raw.as_mut().unwrap()["forwarded"] = false.into();
        ev.text = ",connection".into();
        assert!(!invoke(&row, &ev, "", &managed).await.unwrap().handled);
        ev.outgoing = true;
        ev.sender_id = 42;
        row["matched_prefix"] = ",".into();
        assert_eq!(
            invoke(&row, &ev, "", &managed).await.unwrap().actions[0].op,
            "edit"
        );
        assert_eq!(rpc.0.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn adapter_reads_the_instances_existing_chat_rule_and_returns_a_topic_edit() {
        let temp = tempfile::tempdir().unwrap();
        let services = Services::open(temp.path()).unwrap();
        services
            .legacy_put_raw("ghosted.chat_id.-7", &[0x80, 4, 0x88, 0x2e])
            .unwrap();
        let managed = CommandTransport::new(&NoRpc, &services, None);
        let row = registrations()
            .into_iter()
            .find(|r| r["command"] == "ghost")
            .unwrap();
        let event: Event = serde_json::from_value(json!({"id":10, "chat_id":-7,"sender_id":42,
            "outgoing":true, "topic_id":3, "raw":{"self_id":42}}))
        .unwrap();
        let outcome = invoke(&row, &event, "status", &managed).await.unwrap();
        assert!(outcome.handled);
        let catalog = services.language().unwrap();
        assert_eq!(
            outcome.actions,
            vec![event.response(catalog.text("ghost_e_exist", "ghost is enabled for this chat."))]
        );
    }
}
