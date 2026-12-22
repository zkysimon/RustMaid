//! Use the SDKs' generated TL codecs. Session state and MTProto live in the parent.
use std::collections::BTreeSet;

use base64::{engine::general_purpose::STANDARD, Engine};
use pagermaid_model::Event;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyModule};
use serde::Deserialize;
use serde_json::Value;

use crate::protocol::invalid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    Pyro,
    Modify,
}

impl Dialect {
    pub fn parse(name: &str) -> PyResult<Self> {
        match name {
            "pyro" => Ok(Self::Pyro),
            "modify" => Ok(Self::Modify),
            _ => Err(PyValueError::new_err(format!(
                "unknown legacy dialect: {name}"
            ))),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Pyro => "pyro",
            Self::Modify => "modify",
        }
    }
}

pub(crate) fn wire_bytes(text: &str) -> PyResult<Vec<u8>> {
    STANDARD.decode(text).map_err(invalid)
}

pub(crate) fn decode<'py>(
    py: Python<'py>,
    dialect: Dialect,
    bytes: &[u8],
    request: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let data = PyBytes::new(py, bytes);
    if bytes.len() < 4 {
        return Err(PyValueError::new_err("truncated TL payload"));
    }
    let vector = bytes.starts_with(&0x1cb5c415u32.to_le_bytes());
    // Wrapper requests inherit the result type of their inner query.
    let mut query = request.cloned();
    while let Some(inner) = query.as_ref().and_then(|r| r.getattr("query").ok()) {
        if !inner.hasattr("ID")? && !inner.hasattr("CONSTRUCTOR_ID")? {
            break;
        }
        query = Some(inner);
    }
    let mut typed_reader = None;
    if vector {
        if bytes.len() < 8 {
            return Err(PyValueError::new_err("truncated TL vector"));
        }
        let count = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if count < 0 || count as usize > (bytes.len() - 8) / 4 {
            return Err(PyValueError::new_err("invalid TL vector length"));
        }
        if let Some(query) = &query {
            let constructor = match dialect {
                Dialect::Modify => query.get_type().into_any(),
                Dialect::Pyro => py
                    .import("telethon.tl.alltlobjects")?
                    .getattr("tlobjects")?
                    .get_item(query.getattr("ID")?)?,
            };
            let reader = constructor.getattr("read_result")?;
            let default = py
                .import("telethon.tl")?
                .getattr("TLRequest")?
                .getattr("read_result")?;
            if !reader.is(&default) {
                // These generated overrides read bare vectors of int32 or int64.
                // Both SDKs expose those elements as Python integers.
                typed_reader = Some(reader);
            }
        }
    }
    let (value, position) = if dialect == Dialect::Modify || typed_reader.is_some() {
        let reader = py
            .import("telethon.extensions")?
            .getattr("BinaryReader")?
            .call1((data,))?;
        let result = match typed_reader {
            Some(parser) => parser.call1((&reader,))?,
            None => reader.call_method0("tgread_object")?,
        };
        (result, reader.call_method0("tell_position")?)
    } else {
        let buffer = Bound::new(py, crate::buffer::TlBuffer::new(data))?;
        let read = py
            .import("pyrogram.raw.core")?
            .getattr("TLObject")?
            .getattr("read")?;
        let result = if vector {
            // A boxed vector can contain constructors whose entire payload is four bytes.
            // Select the boxed codec from the request instead of guessing by item width.
            let count = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
            buffer.call_method1("seek", (8,))?;
            let items = PyList::empty(py);
            for _ in 0..count {
                items.append(read.call1((&buffer,))?)?;
            }
            items.into_any()
        } else {
            read.call1((&buffer,))?
        };
        (result, buffer.call_method0("tell")?)
    };
    if position.extract::<usize>()? != bytes.len() {
        return Err(PyValueError::new_err("unconsumed bytes in TL payload"));
    }
    if vector && dialect == Dialect::Pyro {
        return py
            .import("pyrogram.raw.core")?
            .getattr("List")?
            .call1((value,));
    }
    Ok(value)
}

pub fn read_response(
    py: Python<'_>,
    dialect: Dialect,
    request: &Bound<'_, PyAny>,
    result: &Value,
) -> PyResult<Py<PyAny>> {
    let tl = result
        .get("tl")
        .and_then(Value::as_str)
        .ok_or_else(|| PyValueError::new_err("raw RPC result needs a base64 tl field"))?;
    Ok(decode(py, dialect, &wire_bytes(tl)?, Some(request))?.unbind())
}

pub fn rpc_error(py: Python<'_>, request: Option<&(Dialect, Py<PyAny>)>, error: &Value) -> PyErr {
    let Some((dialect, query)) = request else {
        return plain_error(error);
    };
    // Older parents carry the grammers Display string; newer ones preserve
    // code, normalized name and value directly from TransportError::as_json.
    let nested = error
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object);
    let error = nested.as_ref().unwrap_or(error);
    let Some((code, name, parameter)) = error_parts(error) else {
        return plain_error(error);
    };
    let native = || -> PyResult<PyErr> {
        let message = telegram_message(py, name, parameter)?;
        match dialect {
            Dialect::Modify => {
                let rpc = py
                    .import("telethon.tl.types")?
                    .getattr("RpcError")?
                    .call1((code, message))?;
                let error = py
                    .import("telethon.errors")?
                    .call_method1("rpc_message_to_error", (rpc, query))?;
                Ok(PyErr::from_value(error))
            }
            Dialect::Pyro => {
                let kw = PyDict::new(py);
                kw.set_item("error_code", code)?;
                kw.set_item("error_message", message)?;
                let rpc = py
                    .import("pyrogram.raw.types")?
                    .getattr("RpcError")?
                    .call((), Some(&kw))?;
                py.import("pyrogram.errors")?
                    .getattr("RPCError")?
                    .call_method1("raise_it", (rpc, query.bind(py).get_type()))?;
                Ok(plain_error(error))
            }
        }
    };
    native().unwrap_or_else(|exc| exc)
}

fn error_parts(error: &Value) -> Option<(i64, &str, Option<u64>)> {
    if let Some(code) = error.get("code").and_then(Value::as_i64) {
        let name = error.get("name").and_then(Value::as_str);
        let message = name.or_else(|| error.get("message").and_then(Value::as_str))?;
        return Some((
            code,
            message,
            name.and_then(|_| error.get("value")?.as_u64()),
        ));
    }
    let (code, details) = error
        .as_str()?
        .strip_prefix("rpc error ")?
        .split_once(": ")?;
    let name = details.split_ascii_whitespace().next()?;
    let value = details
        .rsplit_once(" (value: ")
        .and_then(|(_, v)| v.strip_suffix(')')?.parse().ok());
    Some((code.parse().ok()?, name, value))
}

fn telegram_message(py: Python<'_>, name: &str, value: Option<u64>) -> PyResult<String> {
    let Some(value) = value else {
        return Ok(name.to_owned());
    };
    for entry in py
        .import("telethon.errors.rpcerrorlist")?
        .getattr("rpc_errors_re")?
        .try_iter()?
    {
        let pattern: String = entry?.get_item(0)?.extract()?;
        if pattern.replace(r"_(\d+)", "") == name {
            return Ok(pattern.replace(r"(\d+)", &value.to_string()));
        }
    }
    Ok(format!("{name}_{value}"))
}

fn plain_error(error: &Value) -> PyErr {
    let message = error
        .as_str()
        .or_else(|| error.get("message").and_then(Value::as_str));
    PyRuntimeError::new_err(
        message
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string()),
    )
}

#[derive(Default, Deserialize)]
struct Metadata {
    #[serde(default, alias = "update")]
    tl: Option<String>,
    #[serde(default)]
    users: Vec<String>,
    #[serde(default)]
    chats: Vec<String>,
    self_id: Option<i64>,
    date: Option<i64>,
}

struct Packet {
    update: Vec<u8>,
    users: Vec<Vec<u8>>,
    chats: Vec<Vec<u8>>,
}

pub fn packet(
    py: Python<'_>,
    dialect: Dialect,
    event: &Event,
    peers: &mut crate::peers::Peers,
) -> PyResult<Py<PyAny>> {
    let metadata: Metadata = match event.raw.as_ref() {
        None | Some(Value::Null) => Metadata::default(),
        Some(raw) => serde_json::from_value(raw.clone()).map_err(invalid)?,
    };
    let packet = if let Some(tl) = &metadata.tl {
        Packet {
            update: wire_bytes(tl)?,
            users: metadata
                .users
                .iter()
                .map(|s| wire_bytes(s))
                .collect::<PyResult<_>>()?,
            chats: metadata
                .chats
                .iter()
                .map(|s| wire_bytes(s))
                .collect::<PyResult<_>>()?,
        }
    } else {
        fixture(py, event, &metadata)?
    };
    let mut entities = |items: &[Vec<u8>]| -> PyResult<_> {
        let list = PyList::empty(py);
        for bytes in items {
            let value = decode(py, dialect, bytes, None)?;
            if metadata.tl.is_some() {
                peers.remember(&value, bytes)?;
            }
            list.append(value)?;
        }
        Ok(list)
    };
    let update = decode(py, dialect, &packet.update, None)?;
    Ok((update, entities(&packet.users)?, entities(&packet.chats)?)
        .into_pyobject(py)?
        .into_any()
        .unbind())
}

pub(crate) fn encode(value: Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    value.call_method0("__bytes__")?.extract()
}

/// Replay input contains marked IDs. Construct a real boxed Update so both
/// SDKs go through the same deserializers, parsers, and bound methods as live input.
fn fixture(py: Python<'_>, event: &Event, meta: &Metadata) -> PyResult<Packet> {
    if !matches!(event.kind.as_str(), "message" | "edited") {
        return Err(PyValueError::new_err("a non-message event requires raw.tl"));
    }
    let types = py.import("telethon.tl.types")?;
    let resolve = py.import("telethon.utils")?.getattr("resolve_id")?;
    let peer = |marked: i64| -> PyResult<_> {
        let (id, constructor) = resolve
            .call1((marked,))?
            .extract::<(i64, Bound<'_, PyAny>)>()?;
        constructor.call1((id,))
    };
    let chat = peer(event.chat_id)?;
    // The SDK treats timestamp zero as an absent date (including on edits).
    let date = meta.date.unwrap_or(1);
    let kw = PyDict::new(py);
    kw.set_item("out", event.outgoing)?;
    if event.sender_id != 0 {
        kw.set_item("from_id", peer(event.sender_id)?)?;
    }
    if event.kind == "edited" {
        kw.set_item("edit_date", date)?;
    }
    if let Some(topic) = event.topic_id {
        let header = PyDict::new(py);
        header.set_item("forum_topic", true)?;
        header.set_item("reply_to_msg_id", topic)?;
        header.set_item("reply_to_top_id", topic)?;
        kw.set_item(
            "reply_to",
            types
                .getattr("MessageReplyHeader")?
                .call((), Some(&header))?,
        )?;
    }
    let message = types
        .getattr("Message")?
        .call((event.id, &chat, date, &event.text), Some(&kw))?;
    let channel = chat.hasattr("channel_id")?;
    let constructor = match (event.kind.as_str(), channel) {
        ("edited", true) => "UpdateEditChannelMessage",
        ("edited", false) => "UpdateEditMessage",
        (_, true) => "UpdateNewChannelMessage",
        (_, false) => "UpdateNewMessage",
    };
    let update = encode(types.getattr(constructor)?.call1((message, 0, 0))?)?;
    let mut users = Vec::new();
    let mut chats = Vec::new();
    let self_id = meta
        .self_id
        .or_else(|| (event.outgoing && event.sender_id > 0).then_some(event.sender_id));
    let ids = BTreeSet::from([event.chat_id, event.sender_id, self_id.unwrap_or(0)]);
    for marked in ids.into_iter().filter(|id| *id != 0) {
        let entity = peer(marked)?;
        if let Ok(id) = entity.getattr("user_id") {
            let kw = PyDict::new(py);
            kw.set_item("access_hash", 0)?;
            kw.set_item("is_self", Some(marked) == self_id)?;
            users.push(encode(types.getattr("User")?.call((id,), Some(&kw))?)?);
        } else {
            chats.push(encode(fixture_chat(
                &types,
                &entity,
                date,
                event.topic_id.is_some(),
            )?)?);
        }
    }
    Ok(Packet {
        update,
        users,
        chats,
    })
}

fn fixture_chat<'py>(
    types: &Bound<'py, PyModule>,
    peer: &Bound<'py, PyAny>,
    date: i64,
    forum: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let photo = types.getattr("ChatPhotoEmpty")?.call0()?;
    if let Ok(id) = peer.getattr("channel_id") {
        let kw = PyDict::new(types.py());
        kw.set_item("megagroup", true)?;
        kw.set_item("forum", forum)?;
        kw.set_item("access_hash", 0)?;
        types
            .getattr("Channel")?
            .call((id, "", photo, date), Some(&kw))
    } else {
        types
            .getattr("Chat")?
            .call1((peer.getattr("chat_id")?, "", photo, 0, date, 0))
    }
}
