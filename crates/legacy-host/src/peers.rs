//! UpdateShort and differences may omit entities from a previously delivered
//! batch. Keep a bounded cache of their original boxed bytes for either SDK.
use std::collections::{HashMap, VecDeque};

use pagermaid_model::Event;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::tl::{decode, Dialect};

const CHANNEL_MARK: i64 = -1_000_000_000_000;

#[derive(Default)]
pub struct Peers {
    boxed: HashMap<i64, Vec<u8>>,
    order: VecDeque<i64>,
    bytes: usize,
}

impl Peers {
    pub fn remember(&mut self, value: &Bound<'_, PyAny>, bytes: &[u8]) -> PyResult<()> {
        let id: i64 = value.getattr("id")?.extract()?;
        if id <= 0 {
            return Ok(());
        }
        let key = match value.get_type().name()?.to_str()? {
            "User" => id,
            "Chat" | "ChatForbidden" => -id,
            "Channel" | "ChannelForbidden" | "Community" | "CommunityForbidden" => {
                match CHANNEL_MARK.checked_sub(id) {
                    Some(key) => key,
                    None => return Ok(()),
                }
            }
            _ => return Ok(()),
        };
        // A min entity's access hash is scoped to its source message.
        if value
            .getattr("min")
            .is_ok_and(|v| v.is_truthy().unwrap_or(false))
        {
            return Ok(());
        }
        if let Some(old) = self.boxed.insert(key, bytes.to_vec()) {
            self.bytes -= old.len();
        } else {
            self.order.push_back(key);
        }
        self.bytes += bytes.len();
        while self.bytes > 8 * 1024 * 1024 || self.boxed.len() > 4096 {
            let oldest = self
                .order
                .pop_front()
                .expect("cache entry has an insertion order");
            self.bytes -= self.boxed.remove(&oldest).unwrap().len();
        }
        Ok(())
    }

    pub fn fill(
        &self,
        py: Python<'_>,
        dialect: Dialect,
        event: &Event,
        users: &Bound<'_, PyDict>,
        chats: &Bound<'_, PyDict>,
    ) -> PyResult<()> {
        let self_id = event
            .raw
            .as_ref()
            .and_then(|v| v["self_id"].as_i64())
            .unwrap_or(0);
        for marked in [event.chat_id, event.sender_id, self_id] {
            let Some(boxed) = self.boxed.get(&marked) else {
                continue;
            };
            let (map, id) = if marked > 0 {
                (users, marked)
            } else if marked < CHANNEL_MARK {
                (chats, CHANNEL_MARK - marked)
            } else {
                (chats, -marked)
            };
            if !map.contains(id)? {
                map.set_item(id, decode(py, dialect, boxed, None)?)?;
            }
        }
        Ok(())
    }
}
