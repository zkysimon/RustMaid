use std::{io::ErrorKind, path::Path, time::Duration};

use anyhow::{anyhow, Context, Result};
use serde_yaml_ng::{Mapping, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkerDeadlines {
    pub(super) callback: Option<Duration>,
    pub(super) command: Option<Duration>,
    pub(super) watchdog: Option<Duration>,
    /// Grace after EOF before the client forcefully reaps the child.
    pub(super) shutdown: Duration,
}

impl WorkerDeadlines {
    pub(super) async fn load(root: &Path) -> Result<Self> {
        let path = root.join("data/config.yml");
        let config = match tokio::fs::read(&path).await {
            Ok(bytes) => serde_yaml_ng::from_slice(&bytes)
                .map_err(|_| anyhow!("invalid YAML in data/config.yml"))?,
            Err(error) if error.kind() == ErrorKind::NotFound => Value::Null,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        Self::from_config(config)
    }

    fn from_config(mut config: Value) -> Result<Self> {
        config
            .apply_merge()
            .map_err(|_| anyhow!("invalid YAML merge in data/config.yml"))?;
        let mapping = match config.get("health") {
            None | Some(Value::Null) => None,
            Some(section) => Some(
                section
                    .as_mapping()
                    .context("health must be a YAML mapping")?,
            ),
        };
        let optional = |name, default| {
            seconds(mapping, name, default)
                .map(|duration| (!duration.is_zero()).then_some(duration))
        };
        Ok(Self {
            callback: optional("callback_timeout", 120)?,
            command: optional("command_timeout", 3600)?,
            watchdog: optional("watchdog_timeout", 60)?,
            shutdown: seconds(mapping, "shutdown_timeout", 30)?,
        })
    }
}

fn seconds(health: Option<&Mapping>, name: &str, default: u64) -> Result<Duration> {
    let Some(raw) = health.and_then(|mapping| mapping.get(name)) else {
        return Ok(Duration::from_secs(default));
    };
    let invalid = || {
        anyhow!("invalid health.{name}: expected finite, nonnegative seconds within the supported timer range")
    };
    let value = match raw {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .ok_or_else(invalid)?;
    if value == 0.0 {
        return Ok(Duration::ZERO);
    }
    // A positive subnanosecond budget should still expire.
    let duration = Duration::try_from_secs_f64(value)
        .map_err(|_| invalid())?
        .max(Duration::from_nanos(1));
    std::time::Instant::now()
        .checked_add(duration)
        .ok_or_else(invalid)?;
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_configs_and_partial_overrides_keep_their_defaults() -> Result<()> {
        let defaults = WorkerDeadlines {
            callback: Some(Duration::from_secs(120)),
            command: Some(Duration::from_secs(3600)),
            watchdog: Some(Duration::from_secs(60)),
            shutdown: Duration::from_secs(30),
        };
        for yaml in ["{}", "health: null", "health: {probe_interval: 5}"] {
            assert_eq!(
                WorkerDeadlines::from_config(serde_yaml_ng::from_str(yaml)?)?,
                defaults
            );
        }
        let config = serde_yaml_ng::from_str(
            "inherited: &timeouts {callback_timeout: ' 0.25 '}\nhealth: {<<: *timeouts, watchdog_timeout: 0}",
        )?;
        assert_eq!(
            WorkerDeadlines::from_config(config)?,
            WorkerDeadlines {
                callback: Some(Duration::from_millis(250)),
                watchdog: None,
                ..defaults
            }
        );
        let config = serde_yaml_ng::from_str(
            "health: {callback_timeout: 0, command_timeout: '0', watchdog_timeout: 1e-12, shutdown_timeout: 0}",
        )?;
        assert_eq!(
            WorkerDeadlines::from_config(config)?,
            WorkerDeadlines {
                callback: None,
                command: None,
                watchdog: Some(Duration::from_nanos(1)),
                shutdown: Duration::ZERO
            }
        );
        Ok(())
    }

    #[test]
    fn invalid_worker_deadlines_report_the_setting() {
        for value in [
            "true", "null", "[]", "-1", ".nan", ".inf", "'NaN'", "1e300", "soon",
        ] {
            let yaml = format!("health: {{command_timeout: {value}}}");
            let config = serde_yaml_ng::from_str(&yaml).unwrap();
            let error = WorkerDeadlines::from_config(config).unwrap_err();
            assert!(
                error.to_string().contains("health.command_timeout"),
                "{value}: {error}"
            );
        }
        let invalid = serde_yaml_ng::from_str("health: []").unwrap();
        assert!(WorkerDeadlines::from_config(invalid).is_err());
    }
}
