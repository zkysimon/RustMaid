//! Telegram entity ranges and outgoing name mentions for message edits and sends.

use grammers_tl_types::{
    enums::{InputPeer, MessageEntity},
    types as t,
};

pub(super) fn range_mut(entity: &mut MessageEntity) -> (&mut i32, &mut i32) {
    // The TL enum exposes offset() and length() but no mutable accessors.
    macro_rules! fields {
        ($($kind:ident),+ $(,)?) => {
            match entity {
                $(MessageEntity::$kind(value) => (&mut value.offset, &mut value.length),)+
            }
        };
    }
    fields!(
        Unknown,
        Mention,
        Hashtag,
        BotCommand,
        Url,
        Email,
        Bold,
        Italic,
        Code,
        Pre,
        TextUrl,
        MentionName,
        InputMessageEntityMentionName,
        Phone,
        Cashtag,
        Underline,
        Strike,
        BankCard,
        Spoiler,
        CustomEmoji,
        Blockquote,
        FormattedDate,
        DiffInsert,
        DiffReplace,
        DiffDelete,
        TonAddress,
    )
}

/// Received name mentions need an InputUser on send. The original message
/// supplies the reference even when the mentioned user's access hash is absent.
pub(super) fn prepare_mentions(
    entities: &mut [MessageEntity],
    source: &InputPeer,
    message_id: i32,
) {
    for entity in entities {
        if let MessageEntity::MentionName(name) = entity {
            *entity = t::InputMessageEntityMentionName {
                offset: name.offset,
                length: name.length,
                user_id: t::InputUserFromMessage {
                    peer: source.clone(),
                    msg_id: message_id,
                    user_id: name.user_id,
                }
                .into(),
            }
            .into();
        }
    }
}
