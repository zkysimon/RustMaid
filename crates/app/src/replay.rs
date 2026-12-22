use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    path::Path,
    sync::Mutex,
};

use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use pagermaid_model::{Action, Event};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::transport::Transport;

const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

pub struct Events {
    reader: Box<dyn BufRead + Send>,
    line: usize,
}

impl Events {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            reader: reader(path)?,
            line: 0,
        })
    }

    pub fn next(&mut self) -> Result<Option<Event>> {
        let Some(value) = read_value(&mut self.reader, &mut self.line)? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_value(value)
                .with_context(|| format!("event at line {}", self.line))?,
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedRpc {
    /// Partial object match; unspecified fields can vary between SDK versions.
    expect: Value,
    #[serde(default)]
    value: Value,
    error: Option<String>,
}

struct Script {
    pending: VecDeque<ExpectedRpc>,
    mismatch: Option<String>,
}

pub struct Replay {
    script: Mutex<Script>,
    scripted: bool,
}

impl Replay {
    pub fn new(path: Option<&Path>) -> Result<Self> {
        let mut script = VecDeque::new();
        if let Some(path) = path {
            let mut reader = reader(path)?;
            let mut line = 0;
            while let Some(record) = read_value(&mut reader, &mut line)? {
                let entry: ExpectedRpc = serde_json::from_value(record)
                    .with_context(|| format!("RPC response at line {line}"))?;
                ensure!(
                    entry.expect.is_object(),
                    "RPC expectation at line {line} must be an object"
                );
                script.push_back(entry);
            }
        }
        Ok(Self {
            script: Mutex::new(Script {
                pending: script,
                mismatch: None,
            }),
            scripted: path.is_some(),
        })
    }

    pub fn finish(&self) -> Result<()> {
        let script = self.script.lock().unwrap();
        if let Some(message) = &script.mismatch {
            bail!("{message}");
        }
        let left = script.pending.len();
        ensure!(left == 0, "{left} expected RPC calls did not occur");
        Ok(())
    }
}

#[async_trait]
impl Transport for Replay {
    async fn invoke_as_owner(&self, _owner: i64, action: Action) -> Result<Value> {
        self.invoke(action).await
    }

    async fn invoke(&self, action: Action) -> Result<Value> {
        let actual = serde_json::to_value(&action)?;
        let mut queue = self.script.lock().unwrap();
        let stdout = io::stdout();
        let mut out = stdout.lock();
        serde_json::to_writer(&mut out, &json!({ "type": "action", "action": &actual }))?;
        writeln!(out)?;
        out.flush()?;
        let mismatch = if let Some(step) = queue.pending.pop_front() {
            if matches_value(&step.expect, &actual) {
                if let Some(error) = step.error {
                    bail!("{error}");
                }
                return Ok(step.value);
            }
            format!(
                "unexpected offline action; expected {}, got {}",
                step.expect, actual
            )
        } else if self.scripted {
            format!("unexpected additional offline action {actual}")
        } else if !matches!(action.op.as_str(), "send" | "edit" | "reply" | "delete") {
            format!(
                "{} in offline replay requires an explicit --responses fixture",
                action.op
            )
        } else {
            return Ok(Value::Null);
        };
        queue.mismatch.get_or_insert_with(|| mismatch.clone());
        bail!("{mismatch}")
    }
}

fn matches_value(expected: &Value, actual: &Value) -> bool {
    if let Value::Object(map) = expected {
        actual.is_object()
            && map
                .iter()
                .all(|(key, value)| actual.get(key).is_some_and(|v| matches_value(value, v)))
    } else {
        actual == expected
    }
}

fn reader(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    if path == Path::new("-") {
        Ok(Box::new(BufReader::new(io::stdin())))
    } else {
        Ok(Box::new(BufReader::new(
            File::open(path).with_context(|| format!("open {}", path.display()))?,
        )))
    }
}

fn read_value(reader: &mut dyn BufRead, number: &mut usize) -> Result<Option<Value>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if (&mut *reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut bytes)?
            == 0
        {
            return Ok(None);
        }
        *number += 1;
        ensure!(
            bytes.len() as u64 <= MAX_LINE_BYTES,
            "line {number} exceeds the replay input limit"
        );
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        return Ok(Some(
            serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid JSON at line {number}"))?,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_matching_checks_null_and_nested_fields() {
        let actual = json!({"extra":{"topic_id":11,"peer":"group"}});
        assert!(matches_value(&json!({"extra":{"topic_id":11}}), &actual));
        assert!(!matches_value(&json!({"extra":{"missing":null}}), &actual));
    }

    #[test]
    fn invalid_event_reports_line() {
        let mut stream = Events {
            reader: Box::new(io::Cursor::new(b"\n{}\n")),
            line: 0,
        };
        assert!(stream.next().unwrap_err().to_string().contains("2"));
    }
}
