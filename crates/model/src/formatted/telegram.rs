use std::num::TryFromIntError;

use grammers_tl_types::{enums::MessageEntity, types};

use super::{FormattedText, TextEntity, TextStyle};

impl TextEntity {
    /// Encode a Bot API style entity for the Telegram user API.
    pub fn to_tl(&self) -> Result<MessageEntity, TryFromIntError> {
        let offset = i32::try_from(self.offset)?;
        let end = i32::try_from(self.offset.saturating_add(self.length))?;
        let length = end - offset;
        Ok(match &self.style {
            TextStyle::Bold => types::MessageEntityBold { offset, length }.into(),
            TextStyle::Italic => types::MessageEntityItalic { offset, length }.into(),
            TextStyle::Underline => types::MessageEntityUnderline { offset, length }.into(),
            TextStyle::Strikethrough => types::MessageEntityStrike { offset, length }.into(),
            TextStyle::Spoiler => types::MessageEntitySpoiler { offset, length }.into(),
            TextStyle::Code => types::MessageEntityCode { offset, length }.into(),
            TextStyle::Pre(language) => types::MessageEntityPre {
                offset,
                length,
                language: language.clone(),
            }
            .into(),
            TextStyle::TextLink(url) => types::MessageEntityTextUrl {
                offset,
                length,
                url: url.clone(),
            }
            .into(),
            TextStyle::Blockquote | TextStyle::ExpandableBlockquote => {
                types::MessageEntityBlockquote {
                    offset,
                    length,
                    collapsed: self.style == TextStyle::ExpandableBlockquote,
                }
                .into()
            }
        })
    }
}

impl FormattedText {
    /// Encode the same entities for a native TL request such as a media caption.
    /// Returns an error if an entity range exceeds the signed 32-bit TL limit.
    pub fn tl_entities(&self) -> Result<Vec<MessageEntity>, TryFromIntError> {
        self.entities.iter().map(TextEntity::to_tl).collect()
    }
}
