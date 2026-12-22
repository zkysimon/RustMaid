use std::future::Future;

use grammers_client::{
    sender::RpcError,
    session::types::PeerRef,
    tl::{enums, functions::messages},
    Client, InvocationError,
};
use pagermaid_model::{Action, TextEntity, TextStyle};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{edit_request, required_message_id, send_request, sent_id};
use crate::{rich_messages, Result, TransportError};

#[cfg(test)]
mod tests;

pub(super) enum TextRequest {
    Edit(messages::EditMessage),
    Send(messages::SendMessage),
}

impl TextRequest {
    pub(super) async fn invoke(
        self,
        client: &Client,
    ) -> std::result::Result<enums::Updates, InvocationError> {
        match self {
            Self::Edit(request) => client.invoke(&request).await,
            Self::Send(request) => client.invoke(&request).await,
        }
    }
}

pub(super) async fn dispatch<F>(
    action: &Action,
    peer: PeerRef,
    premium: bool,
    premium_required: impl FnOnce(),
    mut invoke: impl FnMut(TextRequest) -> F,
) -> Result<Value>
where
    F: Future<Output = std::result::Result<enums::Updates, InvocationError>>,
{
    let id = match action.op.as_str() {
        "edit" => {
            let id = required_message_id(action.message_id)?;
            deliver(action, premium, premium_required, |body| {
                invoke(TextRequest::Edit(edit_request(peer, id, body)))
            })
            .await?;
            Some(id)
        }
        "reply" | "send" => {
            let reply = if action.op == "reply" {
                Some(required_message_id(action.message_id)?)
            } else {
                None
            };
            let topic = match action.extra.get("topic_id") {
                None | Some(Value::Null) => None,
                Some(value) => Some(required_message_id(value.as_i64())?),
            };
            let random_id = rand::random();
            let updates = deliver(action, premium, premium_required, |body| {
                invoke(TextRequest::Send(send_request(
                    peer, body, reply, topic, random_id,
                )))
            })
            .await?;
            sent_id(&updates, random_id, action.chat_id)
        }
        other => return Err(TransportError::UnsupportedAction(other.to_owned())),
    };
    Ok(json!({ "chat_id": action.chat_id, "message_id": id }))
}

pub(super) struct TextPayload {
    pub text: String,
    pub entities: Option<Vec<enums::MessageEntity>>,
    pub no_webpage: bool,
    pub rich_message: Option<enums::InputRichMessage>,
}

fn invalid_parameter(message: impl std::fmt::Display) -> TransportError {
    TransportError::Parameters(serde::de::Error::custom(message))
}

fn optional_bool(extra: &Value, key: &str) -> Result<Option<bool>> {
    extra
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| invalid_parameter(format_args!("extra.{key} must be a boolean")))
        })
        .transpose()
}

fn parse_entities(text: &str, value: &Value) -> Result<Vec<enums::MessageEntity>> {
    let values = value
        .as_array()
        .ok_or(TransportError::Invalid("extra.entities must be an array"))?;
    if values.is_empty() {
        return Ok(Vec::new());
    }

    // Index by UTF-16 position. A surrogate pair has one invalid boundary in its middle.
    let mut boundaries = vec![true];
    for ch in text.chars() {
        if ch.len_utf16() == 2 {
            boundaries.push(false);
        }
        boundaries.push(true);
    }
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let invalid =
                |reason: &str| invalid_parameter(format_args!("extra.entities[{index}]: {reason}"));
            let entity = TextEntity::deserialize(value).map_err(|e| invalid(&e.to_string()))?;
            if entity.length == 0 {
                return Err(invalid("length must be positive"));
            }
            let end = entity
                .offset
                .checked_add(entity.length)
                .filter(|end| *end < boundaries.len())
                .ok_or_else(|| invalid("range exceeds the UTF-16 length of the text"))?;
            if !boundaries[entity.offset] || !boundaries[end] {
                return Err(invalid("range splits a UTF-16 surrogate pair"));
            }
            if matches!(&entity.style, TextStyle::TextLink(url) if url.trim().is_empty()) {
                return Err(invalid("text_link requires a nonempty url"));
            }
            entity
                .to_tl()
                .map_err(|_| invalid("range exceeds the 32-bit TL limit"))
        })
        .collect()
}

fn rejects_rich_message(error: &RpcError) -> bool {
    // Only a capability or content rejection of the rich write permits another write.
    // Telegram documents 403 PREMIUM_ACCOUNT_REQUIRED on messages.sendMessage.
    // https://core.telegram.org/method/messages.sendMessage#possible-errors
    matches!(
        (error.code, error.name.as_str()),
        (403, "PREMIUM_ACCOUNT_REQUIRED")
            | (
                400,
                "RICH_MESSAGE_UNSUPPORTED"
                    | "RICH_MESSAGE_INVALID"
                    | "RICH_MESSAGE_EMPTY"
                    | "RICH_MESSAGE_CONTENT_REQUIRED"
                    | "RICH_MESSAGE_DEPTH_INVALID"
                    | "RICH_MESSAGE_URL_INVALID"
                    | "RICH_MESSAGE_EMAIL_INVALID"
                    | "RICH_MESSAGE_TEXT_TOO_LONG"
                    | "RICH_MESSAGE_TOO_LARGE"
                    | "RICH_MESSAGE_BLOCKS_TOO_MANY"
                    | "RICH_MESSAGE_MEDIA_TOO_MANY"
                    | "RICH_MESSAGE_TABLE_COLS_TOO_MANY"
                    | "RICH_MESSAGE_EMOJI_INVALID",
            )
    )
}

/// The caller owns the destination and the send's random_id across both attempts.
async fn deliver<F>(
    action: &Action,
    premium: bool,
    premium_required: impl FnOnce(),
    mut invoke: impl FnMut(TextPayload) -> F,
) -> Result<enums::Updates>
where
    F: Future<Output = std::result::Result<enums::Updates, InvocationError>>,
{
    let extra = &action.extra;
    if !extra.is_null() && !extra.is_object() {
        return Err(TransportError::Invalid(
            "Text action extra must be an object or null",
        ));
    }
    // The previous grammers edit_message(&str) disabled previews by default.
    let no_webpage = optional_bool(extra, "no_webpage")?.unwrap_or(action.op == "edit");
    let native_rich = optional_bool(extra, "native_rich")?.unwrap_or(false);
    let entities = extra
        .get("entities")
        .map(|value| parse_entities(&action.text, value))
        .transpose()?;
    let rich = if premium && native_rich {
        entities
            .as_deref()
            .filter(|entities| !entities.is_empty())
            .and_then(|entities| rich_messages::from_formatted(&action.text, entities))
    } else {
        None
    };
    if let Some(rich_message) = rich {
        let body = TextPayload {
            text: String::new(),
            entities: None,
            no_webpage,
            rich_message: Some(rich_message),
        };
        match invoke(body).await {
            Err(InvocationError::Rpc(error)) if rejects_rich_message(&error) => {
                if error.name == "PREMIUM_ACCOUNT_REQUIRED" {
                    premium_required();
                }
            }
            result => return Ok(result?),
        }
    }
    Ok(invoke(TextPayload {
        text: action.text.clone(),
        entities,
        no_webpage,
        rich_message: None,
    })
    .await?)
}
