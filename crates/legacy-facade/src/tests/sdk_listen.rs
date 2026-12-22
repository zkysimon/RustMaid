use super::{clients, install, issue_map, run};
use pyo3::prelude::*;
use std::fs;

const MANAGED_DISPATCHER_PLUGIN: &str = include_str!("../../tests/fixtures/sdk_dispatcher.py");

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn managed_dispatcher_keeps_groups_and_rolls_back_failed_owners() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        fs::create_dir(&plugins)?;
        fs::write(plugins.join("active.py"), MANAGED_DISPATCHER_PLUGIN)?;
        fs::write(
            plugins.join("broken.py"),
            r#"
from pagermaid import bot
from pyrogram.handlers import MessageHandler
bot.dispatcher.add_handler(MessageHandler(lambda *_: None), 7412, True)
bot.dispatcher.add_handler(MessageHandler(lambda *_: None), 8901)
raise RuntimeError("failed registration owner")
"#,
        )?;
        let clients = clients(py)?;
        let native = clients.pyro.getattr("dispatcher")?;
        let native_groups = native.getattr("groups")?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues["broken"].contains("failed registration owner"));
        let view = clients.pyro.getattr("sdk_registration_view")?;
        assert!(!view.is(&native));
        assert!(clients.pyro.getattr("dispatcher")?.is(&native));
        assert!(native.getattr("groups")?.is(&native_groups));
        assert!(!native_groups.contains(7412)?);
        let groups = view.getattr("groups")?;
        assert!(!groups.contains(8901)?);
        assert_eq!(groups.get_item(7412)?.len()?, 4);
        assert_eq!(runtime.call_method0("registrations")?.len()?, 5);
        assert!(view
            .getattr("handler_worker")?
            .getattr("__self__")?
            .is(&native));
        clients.drive(runtime.call_method0("shutdown")?)?;
        assert!(view.getattr("groups")?.eq(&native_groups)?);
        assert!(native.getattr("groups")?.is(&native_groups));
        assert_eq!(runtime.call_method0("registrations")?.len()?, 0);
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}

#[test]
#[ignore = "requires both pinned SDKs and the legacy service dependencies"]
fn listen_exports_and_dispatcher_use_real_sdk_instances() {
    run(|py| {
        let root = tempfile::tempdir()?;
        let plugins = root.path().join("plugins");
        let data = root.path().join("data");
        fs::create_dir(&plugins)?;
        fs::create_dir(&data)?;
        fs::write(
            data.join("plugin_dialects.json"),
            r#"{"sdk_pyro":"pyro","sdk_modify":"modify"}"#,
        )?;
        let fixture = include_str!("../../tests/fixtures/sdk_listen.py");
        for name in ["sdk_pyro.py", "sdk_modify.py"] {
            fs::write(plugins.join(name), fixture)?;
        }
        let clients = clients(py)?;
        let pyro = py.import("pyrogram")?.getattr("Client")?;
        let modify = py.import("telethon")?.getattr("TelegramClient")?;
        let dispatcher = py.import("pyrogram.dispatcher")?.getattr("Dispatcher")?;
        let saved = [
            (&pyro, "__init__", "old__init__"),
            (&modify, "__init__", "old__init__"),
            (&dispatcher, "add_handler", "oldadd_handler"),
        ]
        .map(|(class, name, backup)| {
            Ok((
                class,
                name,
                backup,
                class.getattr(name)?,
                class.hasattr(backup)?,
            ))
        })
        .into_iter()
        .collect::<PyResult<Vec<_>>>()?;
        let runtime = install(py, root.path(), &clients.bridge)?.into_bound(py);
        let issues = issue_map(&runtime)?;
        assert!(issues.is_empty(), "{issues:?}");
        for (class, _, name, original, _) in &saved {
            assert!(class.getattr(*name)?.is(original));
        }
        for (dialect, client) in [("pyro", &clients.pyro), ("modify", &clients.modify)] {
            let evidence = py
                .import("json")?
                .call_method1("dumps", (client.getattr("sdk_listen_evidence")?,))?;
            println!("SDK listen {dialect} {}", evidence.str()?);
        }
        clients.drive(runtime.call_method0("shutdown")?)?;
        for (class, name, backup, original, had_backup) in saved {
            assert!(class.getattr(name)?.is(&original));
            assert_eq!(class.hasattr(backup)?, had_backup);
        }
        clients.event_loop.call_method0("close")?;
        Ok(())
    });
}
