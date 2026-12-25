//! Global reload uses the same full logical generation transition as apt.
use super::Runtime;
use anyhow::Result;
impl Runtime {
    pub(super) async fn reload_all_command_locked(&self) -> Result<()> {
        self.publish_locked(super::Loading::HotReload).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{instance::Instance, transport::Transport};
    use anyhow::Context;
    use async_trait::async_trait;
    use pagermaid_model::{Action, Event};
    use serde_json::{json, Value};
    use std::{fs, path::Path, sync::Arc};
    struct Mock;
    #[async_trait]
    impl Transport for Mock {
        async fn invoke(&self, _: Action) -> Result<Value> {
            Ok(Value::Null)
        }
    }
    fn event() -> Event {
        serde_json::from_value(json!({"id":13,"chat_id":-7,"sender_id":3,"outgoing":true,"kind":"message","text":"-reload","raw":{"self_id":3}})).unwrap()
    }
    #[tokio::test]
    #[ignore = "requires rebuilt legacy host and pinned SDKs"]
    async fn real_global_reload_replaces_all_routed_handlers_in_one_worker() -> Result<()> {
        let host = std::env::var_os("PAGERMAID_LEGACY_HOST").context("select rebuilt worker")?;
        let root = tempfile::tempdir()?;
        let instance = Instance::open(root.path())?;
        fs::write(
            root.path().join("data/plugin_dialects.json"),
            r#"{"first":"modify","second":"pyro"}"#,
        )?;
        let source = |name: &str| {
            format!("from pagermaid.listener import listener\n@listener(command={name:?})\nasync def cmd(message): pass\n")
        };
        for id in ["first", "second"] {
            fs::write(root.path().join(format!("plugins/{id}.py")), source(id))?;
        }
        let retired = root.path().join("plugins/retired");
        fs::create_dir(&retired)?;
        fs::write(retired.join("plugin.toml"), b"former component")?;
        fs::write(retired.join("__init__.py"), b"raise AssertionError")?;
        let runtime = Runtime::open(instance, Some(Path::new(&host)), Arc::new(Mock))?;
        runtime.start_plugins().await?;
        let mut warm = event();
        warm.text = "-first".into();
        runtime.dispatch(warm).await?;
        let old = runtime.generation().await?;
        fs::write(root.path().join("plugins/first.py"), source("new_first"))?;
        runtime.dispatch(event()).await?;
        let after = runtime.generation().await?;
        assert!(
            old.extensions.shares_worker(&after.extensions),
            "global reload started another interpreter"
        );
        assert!(after
            .registrations
            .iter()
            .any(|r| r["command"] == "new_first"));
        assert!(!after.registrations.iter().any(|r| r["command"] == "first"));
        assert!(!Arc::ptr_eq(&old.extensions, &after.extensions));
        assert!(after.registrations.iter().any(|r| r["command"] == "second"));
        runtime.close_plugins().await?;
        Ok(())
    }
}
