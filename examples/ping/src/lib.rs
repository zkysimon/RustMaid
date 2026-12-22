use pagermaid_plugin_sdk::{export_plugin, host, Action, Event, Plugin, Trigger};

pub struct Ping;

impl Plugin for Ping {
    const ID: &'static str = "ping";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn dispatch(_event: Event, reason: Trigger) -> Result<(), String> {
        if matches!(reason, Trigger::Command(name) if name == "ping") {
            host::emit(&Action::Reply("pong".into()))?;
        }
        Ok(())
    }
}

export_plugin!(Ping);
