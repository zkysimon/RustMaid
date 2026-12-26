use std::hash::{DefaultHasher, Hash, Hasher};

use anyhow::Result;
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::Action;
use serde_json::Value;

use crate::{
    peer::{chat_matches, chat_protected, Dialog, Reply},
    rpc, translated_error, Command,
};

mod entities;
mod note;
mod restart;
mod update_receipt;
pub use restart::{complete_restart_receipt, complete_saved_restart, RestartBody, RestartDialog};
pub use update_receipt::{complete_update_receipt, verify_update_notice, UpdateDisposition};

impl Command<'_> {
    pub(super) fn check_forward(&self, reply: &Reply) -> Result<()> {
        let ephemeral = match &reply.message.media {
            Some(e::MessageMedia::Photo(media)) => media.ttl_seconds.is_some(),
            Some(e::MessageMedia::Document(media)) => media.ttl_seconds.is_some(),
            _ => false,
        };
        if reply.message.noforwards
            || ephemeral
            || reply
                .chats
                .iter()
                .any(|c| chat_matches(c, self.event.chat_id) && chat_protected(c))
        {
            Err(translated_error(
                "re_forbidden",
                "This content is protected.",
            ))
        } else {
            Ok(())
        }
    }

    // A redelivered update gets the same send ID. The repeat operation needs
    // a distinct ID for each intentionally requested copy.
    pub(super) fn send_id(&self, purpose: &str, target: i64, sequence: u32) -> i64 {
        let mut hasher = DefaultHasher::new();
        (
            crate::PLUGIN,
            self.event.chat_id,
            self.event.id,
            target,
            purpose,
            sequence,
        )
            .hash(&mut hasher);
        hasher.finish() as i64
    }

    pub(super) fn destination_reply(
        &self,
        target: i64,
        reply_id: Option<i32>,
    ) -> Result<Option<e::InputReplyTo>> {
        let topic = if target == self.event.chat_id {
            self.topic()?
        } else {
            None
        };
        Ok(reply_id.or(topic).map(|id| {
            t::InputReplyToMessage {
                reply_to_msg_id: id,
                top_msg_id: topic.filter(|top| *top != id),
                reply_to_peer_id: None,
                quote_text: None,
                quote_entities: None,
                quote_offset: None,
                monoforum_peer_id: None,
                todo_item_id: None,
                poll_option: None,
                quote_rich: None,
            }
            .into()
        }))
    }

    async fn forward(&self, from: &Dialog, to: &Dialog, id: i32, sequence: u32) -> Result<()> {
        let topic = if from.id == to.id {
            self.topic()?
        } else {
            None
        };
        self.rpc(&f::messages::ForwardMessages {
            silent: false,
            background: false,
            with_my_score: false,
            drop_author: false,
            drop_media_captions: false,
            noforwards: false,
            allow_paid_floodskip: false,
            from_ephemeral: false,
            from_peer: from.input.clone(),
            id: vec![id],
            random_id: vec![self.send_id("forward", to.id, sequence)],
            to_peer: to.input.clone(),
            top_msg_id: topic,
            reply_to: None,
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            video_timestamp: None,
            allow_paid_stars: None,
            suggested_post: None,
        })
        .await?;
        Ok(())
    }

    pub(super) async fn repeat(&self, args: &str) -> Result<Vec<Action>> {
        let id = self
            .reply_id()?
            .ok_or_else(|| translated_error("not_reply", "Reply to the message to repeat."))?;
        let count = match args.trim() {
            "" => 1,
            text => {
                let count = text.parse::<u32>().map_err(|_| {
                    translated_error("re_arg_error", "Repeat count must be between 0 and 100.")
                })?;
                if count > 100 {
                    return Err(translated_error(
                        "re_too_big",
                        "Repeat count must be between 0 and 100.",
                    ));
                }
                count
            }
        };
        let dialog = self.dialog(self.event.chat_id).await?;
        let reply = self.reply(&dialog, id).await?;
        self.check_forward(&reply)?;
        for done in 0..count {
            if let Err(error) = self.forward(&dialog, &dialog, id, done).await {
                let cause = rpc::user_error(&error, &self.lang).unwrap_or_else(|| {
                    self.lang
                        .text(
                            "re_unconfirmed",
                            "Telegram did not confirm the next forward.",
                        )
                        .into()
                });
                if self.lang.is_configured() {
                    return Ok(self.response(if done == 0 {
                        cause
                    } else {
                        format!("{done} / {count}\n{cause}")
                    }));
                }
                return Ok(self.response(format!("Confirmed {done} of {count} forwards. {cause}")));
            }
        }
        self.delete_ids(&dialog, &[self.command_id()?]).await?;
        Ok(vec![])
    }

    async fn send_log_note(&self, dest: &Dialog, text: &str) -> Result<()> {
        let entities = self
            .original_message()?
            .filter(|message| message.message == self.event.text)
            .and_then(|message| message.entities)
            .unwrap_or_default();
        let (message, mut entities) = note::format(&self.event.text, text, entities);
        if entities
            .iter()
            .any(|e| matches!(e, e::MessageEntity::MentionName(_)))
        {
            let source = self.dialog(self.event.chat_id).await?;
            entities::prepare_mentions(&mut entities, &source.input, self.command_id()?);
        }
        self.rpc(&f::messages::SendMessage {
            peer: dest.input.clone(),
            message,
            random_id: self.send_id("log", dest.id, 0),
            reply_to: self.destination_reply(dest.id, None)?,
            no_webpage: false,
            silent: false,
            background: false,
            clear_draft: false,
            noforwards: false,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            reply_markup: None,
            entities: (!entities.is_empty()).then_some(entities),
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
            suggested_post: None,
            rich_message: None,
        })
        .await?;
        Ok(())
    }

    pub(super) async fn log_command(&self, remove: bool, args: &str) -> Result<Vec<Action>> {
        let target = self
            .op("account.log_target", self.event.chat_id, Value::Null)
            .await?;
        let Some(target) = target.as_str() else {
            return Err(translated_error(
                "uslog_log_disable",
                "Logging is disabled.",
            ));
        };
        let dest = self.target(target).await?;
        if let Some(id) = self.reply_id()? {
            let source = self.dialog(self.event.chat_id).await?;
            let reply = self.reply(&source, id).await?;
            self.check_forward(&reply)?;
            self.forward(&source, &dest, id, 0).await?;
        } else if !args.trim().is_empty() {
            self.send_log_note(&dest, args).await?;
        } else {
            return Err(translated_error(
                "arg_error",
                "Supply text or reply to a message to log.",
            ));
        }
        if remove {
            self.delete_ids(
                &self.dialog(self.event.chat_id).await?,
                &[self.command_id()?],
            )
            .await?;
            Ok(vec![])
        } else {
            Ok(self.response(self.lang.text("uslog_success", "Logged.")))
        }
    }
}
