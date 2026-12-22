use std::{sync::mpsc, time::Duration};

use pagermaid_model::Action;
use pyo3::{
    exceptions::{PyPermissionError, PyRuntimeError, PyValueError},
    prelude::*,
};
use serde::Serialize;
use serde_json::{json, Value};

use super::Wire;
use crate::tl;

impl Wire {
    pub(super) fn web_listener_request(&mut self, py: Python<'_>, op: &str) -> PyResult<Action> {
        let packet = self.running()?.packet(py)?.ok_or_else(|| {
            PyPermissionError::new_err("Web lifecycle requires an active owner callback")
        })?;
        Ok(Action {
            op: op.to_owned(),
            chat_id: 0,
            message_id: None,
            text: String::new(),
            extra: json!(packet),
        })
    }

    // Web.stop and the synchronous file helpers must see their parent's receipt
    // before returning on the worker's event loop. Only the reader resolves it.
    pub(super) fn sync_unit_request(
        slf: &Bound<'_, Self>,
        action: impl Serialize,
        operation: &'static str,
    ) -> PyResult<()> {
        let py = slf.py();
        let (send, receive) = mpsc::sync_channel(1);
        let (id, replies) = {
            let mut wire = slf.borrow_mut();
            let count = wire.running()?.pending.len();
            let id = wire.next_rpc;
            wire.next_rpc = id
                .checked_add(1)
                .ok_or_else(|| PyRuntimeError::new_err("RPC id overflow"))?;
            let replies = wire.sync_replies.clone();
            {
                let mut pending = replies.lock().unwrap_or_else(|e| e.into_inner());
                if pending.len() + count >= 16 {
                    return Err(PyRuntimeError::new_err("too many outstanding RPCs"));
                }
                pending.insert(id, send);
                if let Err(error) = wire
                    .output
                    .emit(json!({"type":"rpc","id":id,"action":action}))
                {
                    pending.remove(&id);
                    return Err(error);
                }
            }
            (id, replies)
        };
        let response = py.allow_threads(move || receive.recv_timeout(Duration::from_secs(30)));
        replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        let body =
            response.map_err(|e| PyRuntimeError::new_err(format!("parent {operation}: {e}")))?;
        match (body.get("value"), body.get("error")) {
            (Some(Value::Null), None) => Ok(()),
            (None, Some(error)) => Err(tl::rpc_error(py, None, error)),
            _ => Err(PyValueError::new_err(format!(
                "invalid {operation} receipt"
            ))),
        }
    }
}
