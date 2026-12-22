//! Component fixture for metering and transactional host services.

use pagermaid_plugin_sdk::{export_plugin, host, Action, Event, Plugin, Trigger};

pub struct Services;

impl Plugin for Services {
    const ID: &'static str = "services-test";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    fn dispatch(event: Event, reason: Trigger) -> Result<(), String> {
        match reason {
            Trigger::Command(_) => {
                host::kv_put("message", &event.text)?;
                host::timer_set("reminder", 10)?;
                let label = host::setting_get("label")?.unwrap_or_default();
                host::emit(&Action::Reply(label))?;
                match event.text.as_str() {
                    "error" => return Err("intentional rollback".into()),
                    "cpu" => {
                        for i in 0..10_000_000u32 {
                            std::hint::black_box(i);
                        }
                    }
                    "memory" => {
                        let mut bytes: Vec<u8> = Vec::new();
                        bytes
                            .try_reserve_exact(20 * 1024 * 1024)
                            .map_err(|e| e.to_string())?;
                        std::hint::black_box(bytes);
                    }
                    _ => {}
                }
            }
            Trigger::Observed => {
                host::emit(&Action::Send(
                    event.raw_json.unwrap_or_else(|| "redacted".into()),
                ))?;
            }
            Trigger::Timer(key) => {
                let message = host::kv_get("message")?.unwrap_or_default();
                host::emit(&Action::Reply(format!("{key} {message}")))?;
                host::kv_delete("message")?;
            }
        }
        Ok(())
    }
}

export_plugin!(Services);
