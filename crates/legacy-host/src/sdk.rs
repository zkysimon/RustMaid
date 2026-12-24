//! Construction and binding of genuine, loop-local SDK objects.
use pagermaid_model::Event;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use serde_json::Value;

use crate::tl::{self, Dialect};

mod format;
mod requests;
pub(crate) mod session;

pub fn configure(
    py: Python<'_>,
    wire: &Bound<'_, PyAny>,
    bridge: &Bound<'_, PyAny>,
    pyro_type: &Bound<'_, PyAny>,
    modify_type: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let pyro_layer: u32 = py.import("pyrogram.raw.all")?.getattr("layer")?.extract()?;
    let tele_layer: u32 = py
        .import("telethon.tl.alltlobjects")?
        .getattr("LAYER")?
        .extract()?;
    if (pyro_layer, tele_layer) != (233, 233) {
        return Err(PyRuntimeError::new_err(format!(
            "expected TL layers (233, 233), found ({pyro_layer}, {tele_layer})"
        )));
    }
    let adapters = py.import("_pagermaid_legacy_sdk")?;
    adapters.add_function(wrap_pyfunction!(session::_business_query, &adapters)?)?;
    adapters.add_function(wrap_pyfunction!(session::_session_endpoint, &adapters)?)?;
    adapters.add_function(wrap_pyfunction!(requests::_resolve_request, &adapters)?)?;
    adapters.add_function(wrap_pyfunction!(requests::_batch_result, &adapters)?)?;
    adapters.add_function(wrap_pyfunction!(_parse_hydrated, &adapters)?)?;
    adapters.add_function(wrap_pyfunction!(_get_me_result, &adapters)?)?;
    let kw = PyDict::new(py);
    kw.set_item("api_id", 1)?;
    kw.set_item("api_hash", "managed")?;
    kw.set_item("in_memory", true)?;
    kw.set_item("fetch_topics", false)?;
    let pyro = pyro_type.call(("pagermaid",), Some(&kw))?;
    let session = py
        .import("telethon.sessions")?
        .getattr("MemorySession")?
        .call0()?;
    let modify = modify_type.call1((session, 1, "managed"))?;
    format::install(py, &adapters, &pyro, &modify)?;
    let event_loop = py.import("asyncio")?.call_method0("get_running_loop")?;
    pyro.setattr("_loop", &event_loop)?;
    modify.setattr("_loop", &event_loop)?;
    crate::lifecycle::install(py, wire.extract()?, &pyro, &modify, &event_loop)?;
    pyro.setattr("is_connected", true)?;
    pyro.setattr("is_initialized", true)?;
    modify.setattr("me", py.None())?;
    bridge.setattr("pyro", pyro)?;
    bridge.setattr("modify", modify)?;
    bridge.setattr("wire", wire)?;
    bridge.setattr("action", wire.getattr("action")?)?;
    bridge.setattr("packet", wire.getattr("packet")?)?;
    Ok(())
}

/// Return an SDK packet, all awaitable cache writes, and whether operation zero
/// parses the Pyrogram account identity. Python awaits these on the active loop.
pub fn load(
    py: Python<'_>,
    client: &Bound<'_, PyAny>,
    dialect: Dialect,
    event: &Event,
    peers_cache: &mut crate::peers::Peers,
) -> PyResult<Py<PyAny>> {
    let packet = tl::packet(py, dialect, event, peers_cache)?;
    let (mut update, users, chats): (Bound<'_, PyAny>, Bound<'_, PyList>, Bound<'_, PyList>) =
        packet.bind(py).extract()?;
    if update.get_type().name()?.to_str()? == "UpdateShort" {
        update = update.getattr("update")?;
    }
    let self_id = event.raw.as_ref().and_then(|r| r["self_id"].as_i64());
    let dc = event.raw.as_ref().and_then(|r| r["dc_id"].as_i64());
    let mut owner = None;
    for user in users.iter() {
        if user.hasattr("bot")?
            && (user.getattr("is_self")?.is_truthy()?
                || (self_id.is_some() && user.getattr("id")?.extract::<Option<i64>>()? == self_id))
        {
            owner = Some(user);
            break;
        }
    }
    let operations = PyList::empty(py);
    let identity = dialect == Dialect::Pyro && owner.is_some();
    let view = if dialect == Dialect::Modify {
        let cache = client.getattr("_mb_entity_cache")?;
        if let Some(user) = owner {
            cache_self_user(&cache, &user)?;
            client.setattr("me", user)?;
        } else if let Some(id) = self_id {
            if cache.getattr("self_id")?.is_none() {
                cache.call_method1("set_self_user", (id, py.None(), py.None()))?;
            }
        }
        if let Some(dc) = dc {
            client
                .getattr("session")?
                .call_method1("set_dc", (dc, py.None(), py.None()))?;
        }
        let one_update = PyList::new(py, [&update])?;
        let users = by_id(&users)?;
        let chats = by_id(&chats)?;
        peers_cache.fill(py, dialect, event, &users, &chats)?;
        operations.append(client.call_method1(
            "_preprocess_updates",
            (one_update, users.values(), chats.values()),
        )?)?;
        py.import("telethon.client.updates")?
            .getattr("EventBuilderDict")?
            .call1((client, update, py.None()))?
    } else {
        let storage = client.getattr("storage")?;
        if let Some(user) = owner {
            operations.append(
                py.import("pyrogram.types")?
                    .getattr("User")?
                    .call_method1("_parse", (client, &user))?,
            )?;
            operations.append(storage.call_method1("user_id", (user.getattr("id")?,))?)?;
            operations
                .append(storage.call_method1("is_bot", (user.getattr("bot")?.is_truthy()?,))?)?;
        } else if let Some(id) = self_id {
            operations.append(storage.call_method1("user_id", (id,))?)?;
        }
        if let Some(dc) = dc {
            operations.append(storage.call_method1("dc_id", (dc,))?)?;
        }
        let peers = PyList::empty(py);
        peers.call_method1("extend", (&users,))?;
        peers.call_method1("extend", (&chats,))?;
        let raw = (update, by_id(&users)?, by_id(&chats)?)
            .into_pyobject(py)?
            .into_any();
        operations.append(client.call_method1("fetch_peers", (peers,))?)?;
        raw
    };
    Ok((view, operations, identity)
        .into_pyobject(py)?
        .into_any()
        .unbind())
}

fn cache_self_user(cache: &Bound<'_, PyAny>, user: &Bound<'_, PyAny>) -> PyResult<()> {
    cache.call_method1(
        "set_self_user",
        (
            user.getattr("id")?,
            user.getattr("bot")?,
            user.getattr("access_hash")?,
        ),
    )?;
    Ok(())
}

#[pyfunction]
fn _get_me_result<'py>(
    client: &Bound<'py, PyAny>,
    user: &Bound<'py, PyAny>,
    input_peer: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    client.setattr("me", user)?;
    if !user.is_none() {
        cache_self_user(&client.getattr("_mb_entity_cache")?, user)?;
    }
    if input_peer.is_truthy()? && user.is_truthy()? {
        let py = client.py();
        let options = PyDict::new(py);
        options.set_item("allow_self", false)?;
        py.import("telethon.utils")?
            .call_method("get_input_peer", (user,), Some(&options))
    } else {
        Ok(user.clone())
    }
}

fn by_id<'py>(items: &Bound<'py, PyList>) -> PyResult<Bound<'py, PyDict>> {
    let map = PyDict::new(items.py());
    for entity in items.iter() {
        map.set_item(entity.getattr("id")?, entity)?;
    }
    Ok(map)
}

pub fn parse_message(
    py: Python<'_>,
    client: &Bound<'_, PyAny>,
    packet: &Bound<'_, PyAny>,
    event: &Event,
    peers: &crate::peers::Peers,
) -> PyResult<Py<PyAny>> {
    let (update, users, chats): (Bound<'_, PyAny>, Bound<'_, PyDict>, Bound<'_, PyDict>) =
        packet.extract()?;
    // Preserve the exact original dictionaries delivered to raw handlers.
    let (users, chats) = (users.copy()?, chats.copy()?);
    peers.fill(py, Dialect::Pyro, event, &users, &chats)?;
    let kind = update.get_type().name()?;
    let raw = event
        .raw
        .as_ref()
        .and_then(|r| r.get("tl").or_else(|| r.get("update")))
        .and_then(Value::as_str);
    let message = if matches!(
        kind.to_str()?,
        "UpdateShortMessage" | "UpdateShortChatMessage"
    ) {
        let encoded =
            raw.ok_or_else(|| PyValueError::new_err("short update requires wire data"))?;
        let original = tl::decode(py, Dialect::Modify, &tl::wire_bytes(encoded)?, None)?;
        let original = if original.get_type().name()?.to_str()? == "UpdateShort" {
            original.getattr("update")?
        } else {
            original
        };
        let self_id = event.raw.as_ref().and_then(|r| r["self_id"].as_i64());
        let built = py
            .import("telethon.events")?
            .getattr("NewMessage")?
            .call_method1("build", (original, py.None(), self_id))?;
        let bytes = tl::encode(built.getattr("message")?)?;
        tl::decode(py, Dialect::Pyro, &bytes, None)?
    } else {
        update.getattr("message")?
    };
    let kw = PyDict::new(py);
    kw.set_item("replies", i32::from(raw.is_some()))?;
    kw.set_item(
        "is_scheduled",
        kind.to_str()? == "UpdateNewScheduledMessage",
    )?;
    for (field, argument) in [
        ("connection_id", "business_connection_id"),
        ("reply_to_message", "raw_reply_to_message"),
        ("query_id", "guest_query_id"),
    ] {
        if let Ok(value) = update.getattr(field) {
            kw.set_item(argument, value)?;
        }
    }
    let parser = py
        .import("pyrogram.types")?
        .getattr("Message")?
        .getattr("_parse")?;
    let bare = message.getattr("peer_id").ok().and_then(|peer| {
        ["user_id", "chat_id", "channel_id"]
            .iter()
            .find_map(|name| peer.getattr(*name).ok()?.extract::<i64>().ok())
    });
    let args = (client, message, users, chats).into_pyobject(py)?;
    if let Some(bare) = bare.filter(|_| raw.is_some()) {
        let map = message_peers(&args, event.chat_id)?.downcast_into::<PyDict>()?;
        let missing = match map.get_item(bare)? {
            Some(entity) => matches!(
                entity.get_type().name()?.to_str()?,
                "UserEmpty" | "ChatEmpty"
            ),
            None => true,
        };
        if missing {
            return Ok(py
                .import("_pagermaid_legacy_sdk")?
                .getattr("hydrate_message")?
                .call1((parser, args, kw, event.chat_id, bare))?
                .unbind());
        }
    }
    Ok(parser.call(args, Some(&kw))?.unbind())
}

// Message._parse(client, message, users, chats) uses separate entity maps.
fn message_peers<'py>(args: &Bound<'py, PyTuple>, marked: i64) -> PyResult<Bound<'py, PyAny>> {
    args.get_item(if marked > 0 { 2 } else { 3 })
}

#[pyfunction]
fn _parse_hydrated<'py>(
    parser: &Bound<'py, PyAny>,
    args: &Bound<'py, PyTuple>,
    options: &Bound<'py, PyDict>,
    marked: i64,
    bare: i64,
    peer: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if peer.is_none() {
        return Err(PyValueError::new_err(format!(
            "Telegram did not return event peer {marked}"
        )));
    }
    message_peers(args, marked)?.set_item(bare, peer.getattr("raw")?)?;
    parser.call(args, Some(options))
}

pub fn notify<'py>(
    py: Python<'py>,
    built: &Bound<'py, PyAny>,
    conversations: &Bound<'py, PyList>,
) -> PyResult<Bound<'py, PyList>> {
    let events = py.import("telethon.events")?;
    let tasks = PyList::empty(py);
    for conv in conversations.iter() {
        for (builder, callback) in [
            ("NewMessage", "_on_new_message"),
            ("MessageEdited", "_on_edit"),
            ("MessageRead", "_on_read"),
        ] {
            let event = built.get_item(events.getattr(builder)?)?;
            if !event.is_none() {
                conv.call_method1(callback, (event,))?;
            }
        }
        if conv.getattr("_custom")?.is_truthy()? {
            tasks.append(conv.call_method1("_check_custom", (built,))?)?;
        }
    }
    Ok(tasks)
}
