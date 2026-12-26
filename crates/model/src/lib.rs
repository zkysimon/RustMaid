//! Data shared by the Telegram connection, dispatcher and plugin transports.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Limits shared by the two sides of the resident plugin protocol.
pub mod worker {
    pub const DEFAULT_CONCURRENCY: usize = 64;
    pub const MAX_CONCURRENCY: usize = 256;
    pub const MAX_PENDING_RPCS: usize = 2 * MAX_CONCURRENCY;
}

/// Version carried by Linux release artifacts, including numbered main prereleases.
pub const VERSION: &str = match option_env!("RUSTMAID_RELEASE_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

mod formatted;
pub mod plugin_format;
pub use formatted::{FormattedText, TextEntity, TextStyle};

#[cfg(feature = "telegram-entities")]
mod saved_message;
#[cfg(feature = "telegram-entities")]
pub use saved_message::direct_saved_message;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Telegram message id within its peer, or zero for a non-message update.
    pub id: i64,
    /// Bot API marked peer id, as seen by both legacy plugin ecosystems.
    pub chat_id: i64,
    #[serde(default)]
    pub sender_id: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub outgoing: bool,
    #[serde(default = "message_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<i64>,
    /// Optional boxed Telegram update and associated entity data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

fn message_kind() -> String {
    "message".to_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub op: String,
    pub chat_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub extra: Value,
}

impl Action {
    /// Disable Telegram's link preview for this text action.
    pub fn no_link_preview(mut self) -> Self {
        // Preserve malformed plugin parameters for the transport to report.
        if self.extra.is_null() || self.extra.is_object() {
            self.extra["no_webpage"] = Value::Bool(true);
        }
        self
    }
}

impl Event {
    /// Make a response in the triggering conversation. Explicit peer/topic overrides
    /// remain possible through the action interface.
    pub fn response(&self, text: impl Into<String>) -> Action {
        Action {
            op: if self.outgoing { "edit" } else { "reply" }.to_owned(),
            chat_id: self.chat_id,
            message_id: Some(self.id),
            text: text.into(),
            extra: match self.topic_id {
                Some(topic) => serde_json::json!({ "topic_id": topic }),
                None => Value::Null,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_reply_preserves_marked_peer_message_and_topic() {
        let event: Event =
            serde_json::from_str(r#"{"id":42,"chat_id":-1001234567890,"topic_id":17}"#).unwrap();
        assert_eq!(event.kind, "message");
        let reply = event.response("hello");
        assert_eq!(reply.op, "reply");
        assert_eq!(reply.chat_id, -1001234567890);
        assert_eq!(reply.message_id, Some(42));
        assert_eq!(reply.extra["topic_id"], 17);
        assert_eq!(
            event,
            serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap()
        );
    }
}
