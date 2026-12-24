use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;

use crate::{Action, Event};

#[cfg(feature = "telegram-entities")]
mod telegram;
#[cfg(test)]
mod tests;

/// The formatting of one Telegram message entity. Text is always literal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextStyle {
    Bold,
    Italic,
    Underline,
    #[serde(rename = "strikethrough")]
    Strikethrough,
    Spoiler,
    Code,
    Pre(#[serde(with = "pre_language")] String),
    TextLink(#[serde(with = "link_url")] String),
    Blockquote,
    ExpandableBlockquote,
}

// The Bot API names each payload on the entity alongside its type and range.
mod pre_language {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        language: &str,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_map([("language", language)])
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<String, D::Error> {
        #[derive(Deserialize)]
        struct Pre {
            #[serde(default)]
            language: String,
        }
        Ok(Pre::deserialize(deserializer)?.language)
    }
}

mod link_url {
    use super::*;

    pub(super) fn serialize<S: Serializer>(url: &str, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map([("url", url)])
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<String, D::Error> {
        #[derive(Deserialize)]
        struct Link {
            url: String,
        }
        Ok(Link::deserialize(deserializer)?.url)
    }
}

/// A Bot API style entity in an action's `extra.entities` array.
/// Offset and length are measured in UTF-16 code units.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEntity {
    pub offset: usize,
    pub length: usize,
    #[serde(flatten)]
    pub style: TextStyle,
}

/// Append-only message text and its explicit formatting, in Telegram entity order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormattedText {
    text: String,
    utf16_len: usize,
    entities: Vec<TextEntity>,
}

impl FormattedText {
    pub fn new() -> Self {
        Self::default()
    }

    /// The literal message body, also suitable for plain-text exports.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Append literal text, including any Markdown or HTML delimiters.
    pub fn push(&mut self, text: &str) {
        self.text.push_str(text);
        self.utf16_len += text.encode_utf16().count();
    }

    /// Append a styled literal. Empty fragments produce no entity.
    pub fn styled(&mut self, style: TextStyle, text: &str) {
        if !text.is_empty() {
            let offset = self.utf16_len;
            self.push(text);
            self.entities.push(TextEntity {
                offset,
                length: self.utf16_len - offset,
                style,
            });
        }
    }

    /// Format the entire fragment produced by the closure, including nested styles.
    pub fn span(&mut self, style: TextStyle, build: impl FnOnce(&mut Self)) {
        let mut body = Self::new();
        build(&mut body);
        if !body.text.is_empty() {
            self.entities.push(TextEntity {
                offset: self.utf16_len,
                length: body.utf16_len,
                style,
            });
            self.append(body);
        }
    }

    /// Append another fragment, shifting each entity by the current UTF-16 length.
    pub fn append(&mut self, other: Self) {
        let offset = self.utf16_len;
        self.text.push_str(&other.text);
        self.utf16_len += other.utf16_len;
        self.entities
            .extend(other.entities.into_iter().map(|mut entity| {
                entity.offset += offset;
                entity
            }));
    }
}

impl From<String> for FormattedText {
    fn from(text: String) -> Self {
        Self {
            utf16_len: text.encode_utf16().count(),
            text,
            entities: Vec::new(),
        }
    }
}

impl From<&str> for FormattedText {
    fn from(text: &str) -> Self {
        Self::from(text.to_owned())
    }
}

impl Event {
    /// Respond with literal text and Bot API style entities. A styled native
    /// response also lets a Premium account choose a layer-233 rich message.
    pub fn formatted_response(&self, text: FormattedText) -> Action {
        let mut action = self.response(text.text);
        if !text.entities.is_empty() {
            action.extra["entities"] = json!(text.entities);
            let rich_editable = self
                .raw
                .as_ref()
                .and_then(|raw| raw["rich_editable"].as_bool())
                .unwrap_or(true);
            if action.op != "edit" || rich_editable {
                action.extra["native_rich"] = true.into();
            }
        }
        action
    }
}
