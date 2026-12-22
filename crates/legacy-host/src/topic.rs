//! Outbound forum operations inherit the initiating callback's context, which
//! asyncio also copies into its child tasks. Explicit topics and peers win.
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::tl::Dialect;

pub fn route<'py>(
    py: Python<'py>,
    dialect: Dialect,
    query: &Bound<'py, PyAny>,
    (chat, topic, source): (i64, i64, i64),
) -> PyResult<Bound<'py, PyAny>> {
    let name = query.get_type().name()?;
    let name = name.to_str()?.trim_end_matches("Request");
    let forward = name == "ForwardMessages";
    if !forward
        && !matches!(
            name,
            "SendMessage" | "SendMedia" | "SendMultiMedia" | "SendInlineBotResult"
        )
    {
        if let Ok(inner) = query.getattr("query") {
            if inner.hasattr("CONSTRUCTOR_ID")? || inner.hasattr("ID")? {
                let routed = route(py, dialect, &inner, (chat, topic, source))?;
                if !routed.is(&inner) {
                    let outer = py.import("copy")?.call_method1("copy", (query,))?;
                    outer.setattr("query", routed)?;
                    return Ok(outer);
                }
            }
        }
        return Ok(query.clone());
    }
    // Some namespaces (e.g. ephemeral) have different schemas for the same short name.
    let module = query
        .get_type()
        .getattr("__module__")?
        .extract::<String>()?;
    if !module.starts_with("pyrogram.raw.functions.messages.")
        && module != "telethon.tl.functions.messages"
    {
        return Ok(query.clone());
    }
    let peer = query.getattr(if forward { "to_peer" } else { "peer" })?;
    let channel = peer
        .getattr("channel_id")
        .and_then(|v| v.extract::<i64>())
        .ok();
    if channel.and_then(|id| (-1_000_000_000_000i64).checked_sub(id)) != Some(chat)
        || (forward && !query.getattr("top_msg_id")?.is_none())
    {
        return Ok(query.clone());
    }
    let reply = query.getattr("reply_to")?;
    let sdk = py.import(match dialect {
        Dialect::Modify => "telethon.tl.types",
        Dialect::Pyro => "pyrogram.raw.types",
    })?;
    let constructor = sdk.getattr("InputReplyToMessage")?;
    let reply = if reply.is_none() {
        let args = PyDict::new(py);
        args.set_item("reply_to_msg_id", topic)?;
        constructor.call((), Some(&args))?
    } else if reply.is_instance(&constructor)?
        && reply.getattr("reply_to_msg_id")?.extract::<i64>()? == source
        && source != topic
        && reply.getattr("top_msg_id")?.is_none()
        && reply.getattr("reply_to_peer_id")?.is_none()
        && reply.getattr("monoforum_peer_id")?.is_none()
    {
        let copy = py.import("copy")?.call_method1("copy", (reply,))?;
        copy.setattr("top_msg_id", topic)?;
        copy
    } else {
        return Ok(query.clone());
    };
    let copy = py.import("copy")?.call_method1("copy", (query,))?;
    copy.setattr("reply_to", reply)?;
    if forward {
        copy.setattr("top_msg_id", topic)?;
    }
    Ok(copy)
}
