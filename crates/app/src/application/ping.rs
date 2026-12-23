//! Measure the actual MTProto round trip and message acknowledgement separately.
//! The built-in dispatcher has already checked grants, aliases and plugin precedence.
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums, functions, Cursor, Deserializable, Serializable};
use pagermaid_model::{Action, Event};
use pagermaid_services::i18n::Catalog;
use serde_json::json;
use tokio::time::{timeout, Instant};

use crate::transport::Transport;

const LIMIT: Duration = Duration::from_secs(10);

fn elapsed(start: Instant) -> String {
    format!("{:.1} ms", start.elapsed().as_secs_f64() * 1000.0)
}

pub(super) async fn measure(
    event: &Event,
    progress: Action,
    transport: &dyn Transport,
    lang: &Catalog,
) -> Result<()> {
    let owner = event
        .raw
        .as_ref()
        .and_then(|r| r["self_id"].as_i64())
        .or_else(|| event.outgoing.then_some(event.sender_id))
        .filter(|id| *id > 0)
        .context("ping: missing account identity")?;
    let request = Action {
        op: "raw".into(),
        chat_id: event.chat_id,
        message_id: None,
        text: String::new(),
        extra: json!({"tl": STANDARD.encode(functions::Ping { ping_id: 0 }.to_bytes())}),
    };
    let start = Instant::now();
    let rpc = timeout(LIMIT, transport.invoke_as_owner(owner, request)).await;
    let ping = elapsed(start);
    let valid = rpc.ok().and_then(Result::ok).and_then(|r| {
        let bytes = STANDARD.decode(r["tl"].as_str()?).ok()?;
        let mut cursor = Cursor::from_slice(&bytes);
        let enums::Pong::Pong(value) = enums::Pong::deserialize(&mut cursor).ok()?;
        (cursor.pos() == bytes.len() && value.ping_id == 0).then_some(())
    });
    if valid.is_none() {
        let mut error = progress;
        error.text = lang
            .text(
                "ping_probe_failed",
                "Telegram ping failed or timed out; MSG was not measured.",
            )
            .into();
        transport.invoke_as_owner(owner, error).await?;
        return Ok(());
    }
    let mut result = progress.clone();
    let start = Instant::now();
    let acknowledgement = timeout(LIMIT, transport.invoke_as_owner(owner, progress)).await;
    let message = elapsed(start);
    let Ok(Ok(ack)) = acknowledgement else {
        // Do not risk sending an additional reply after an unacknowledged send.
        if result.op == "edit" {
            result.text = format!(
                "PING: {ping} | MSG: {}",
                lang.text("ping_unavailable", "unavailable")
            );
            transport.invoke_as_owner(owner, result).await?;
        }
        return Ok(());
    };
    if result.op == "reply" {
        // An incoming authorized command belongs to someone else. Edit only our own
        // just-acknowledged reply in that conversation, never the incoming message.
        ensure!(
            ack["chat_id"].as_i64() == Some(event.chat_id),
            "ping: reply chat not acknowledged"
        );
        result.message_id = Some(
            ack["message_id"]
                .as_i64()
                .filter(|i| *i > 0 && *i != event.id)
                .context("ping: missing acknowledged reply id")?,
        );
        result.op = "edit".into();
    }
    result.text = format!("Pong! | PING: {ping} | MSG: {message}");
    transport.invoke_as_owner(owner, result).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
