//! Restart receipt validation and literal edits shared by the parent and the SDK adapters.
use anyhow::{Context, Result};
use grammers_session::types::PeerId;
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_services::restart::Receipt;

use super::entities;
use crate::{
    peer::{marked, Dialog},
    Command,
};

/// A cold start without a Python worker can still acknowledge the old cid/mid marker.
/// Only the verified message is edited; its contents are never returned to the caller.
pub async fn complete_saved_restart(
    owner: i64,
    row: &Receipt,
    host: &dyn crate::Host,
) -> Result<()> {
    anyhow::ensure!(row.notice.is_none(), "expected an SDK restart receipt");
    complete_restart_receipt(owner, row, host, |_| false).await
}

/// Complete the same, freshly verified message under the parent's account lease.
pub async fn complete_restart_receipt(
    owner: i64,
    row: &Receipt,
    host: &dyn crate::Host,
    is_not_modified: fn(&anyhow::Error) -> bool,
) -> Result<()> {
    let target = &row.target;
    check_owner(owner, row)?;
    let event = pagermaid_model::Event {
        id: target.mid.into(),
        chat_id: target.cid,
        sender_id: owner,
        text: String::new(),
        outgoing: true,
        kind: "message".into(),
        topic_id: None,
        raw: Some(serde_json::json!({"self_id":owner})),
    };
    let cmd = Command {
        event: &event,
        host,
        lang: Default::default(),
    };
    let dialog = cmd.dialog(target.cid).await?;
    let receipt = RestartDialog::new(owner, row, dialog.input)?;
    let page = cmd.message_page(&receipt.dialog, target.mid).await?;
    let message = page
        .messages
        .into_iter()
        .find_map(|m| match m {
            e::Message::Message(m)
                if receipt.matches(m.id, &m.peer_id)
                    && cmd.outgoing_message(&m)
                    && !m.post
                    && cmd.author(&m) == Some(owner) =>
            {
                Some(m)
            }
            _ => None,
        })
        .context("saved restart message is unavailable or belongs to another sender")?;
    let Some(edit) = receipt.edit(message.into())? else {
        return Ok(());
    };
    // Reads and authorization failures must never acknowledge a receipt. Only
    // this final, account-bound edit can have already succeeded on Telegram.
    match cmd.rpc(&edit).await {
        Ok(_) => Ok(()),
        Err(error) if is_not_modified(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

fn check_owner(owner: i64, row: &Receipt) -> Result<()> {
    let target = &row.target;
    anyhow::ensure!(
        owner > 0
            && (target.account == Some(owner)
                || (target.account.is_none() && row.notice.is_none()))
            && target.mid > 0
            && target.cid != 0,
        "invalid saved restart receipt"
    );
    Ok(())
}

/// The literal text and original TL entities of a fetched text or caption.
pub struct RestartBody {
    pub id: i32,
    pub peer: e::Peer,
    pub text: String,
    pub caption: bool,
    pub invert_media: bool,
    pub entities: Vec<e::MessageEntity>,
}

impl From<t::Message> for RestartBody {
    fn from(message: t::Message) -> Self {
        let caption = !matches!(
            message.media,
            None | Some(
                e::MessageMedia::Empty | e::MessageMedia::WebPage(_) | e::MessageMedia::Game(_)
            )
        );
        Self {
            id: message.id,
            peer: message.peer_id,
            text: message.message,
            caption,
            invert_media: message.invert_media,
            entities: message.entities.unwrap_or_default(),
        }
    }
}

/// A resolved peer bound to one account's persisted receipt. Callers verify the
/// fetched message's authorship before preparing an edit or confirming a retry.
pub struct RestartDialog {
    row: Receipt,
    dialog: Dialog,
}

impl RestartDialog {
    pub fn new(owner: i64, row: &Receipt, input: e::InputPeer) -> Result<Self> {
        check_owner(owner, row)?;
        let peer = match &input {
            e::InputPeer::Empty => None,
            e::InputPeer::PeerSelf => PeerId::user(owner),
            e::InputPeer::User(p) => PeerId::user(p.user_id),
            e::InputPeer::UserFromMessage(p) => PeerId::user(p.user_id),
            e::InputPeer::Chat(p) => PeerId::chat(p.chat_id),
            e::InputPeer::Channel(p) => PeerId::channel(p.channel_id),
            e::InputPeer::ChannelFromMessage(p) => PeerId::channel(p.channel_id),
        };
        let id = row.target.cid;
        anyhow::ensure!(
            peer.and_then(PeerId::bot_api_dialog_id) == Some(id),
            "restart peer changed"
        );
        Ok(Self {
            row: row.clone(),
            dialog: Dialog { id, input },
        })
    }

    pub fn matches(&self, id: i32, peer: &e::Peer) -> bool {
        id == self.row.target.mid && marked(peer) == Some(self.dialog.id)
    }

    pub fn input_channel(&self) -> Option<e::InputChannel> {
        self.dialog.channel()
    }

    pub fn edit(&self, message: RestartBody) -> Result<Option<f::messages::EditMessage>> {
        anyhow::ensure!(
            self.matches(message.id, &message.peer),
            "restart message does not match its receipt"
        );
        let original = message.entities;
        let completed = self
            .row
            .completion(&message.text, message.caption, |offset, length| {
                original.iter().any(|e| {
                    matches!(e, e::MessageEntity::Blockquote(q)
            if !q.collapsed && q.offset == offset && q.length == length)
                })
            });
        let Some(completed) = completed else {
            return Ok(None);
        };
        let mut entities = Vec::with_capacity(original.len() + 1);
        for mut entity in original {
            let Some(length) = completed.retained_length(entity.offset(), entity.length()) else {
                continue;
            };
            if length != entity.length() {
                // Text styling survives a shortened label. A partial emoji, URL,
                // date or other token is no longer the original semantic entity.
                use e::MessageEntity::*;
                if !matches!(
                    entity,
                    Bold(_)
                        | Italic(_)
                        | Underline(_)
                        | Strike(_)
                        | Spoiler(_)
                        | Code(_)
                        | Pre(_)
                        | Blockquote(_)
                        | TextUrl(_)
                        | MentionName(_)
                        | InputMessageEntityMentionName(_)
                        | DiffInsert(_)
                        | DiffDelete(_)
                ) {
                    continue;
                }
                *entities::range_mut(&mut entity).1 = length;
            }
            entities.push(entity);
        }
        entities::prepare_mentions(&mut entities, &self.dialog.input, self.row.target.mid);
        entities.push(
            t::MessageEntityBlockquote {
                collapsed: false,
                offset: completed.quote_offset,
                length: completed.quote_length,
            }
            .into(),
        );
        let edit = f::messages::EditMessage {
            no_webpage: true,
            invert_media: message.invert_media,
            peer: self.dialog.input.clone(),
            id: self.row.target.mid,
            message: Some(completed.text),
            media: None,
            reply_markup: None,
            entities: Some(entities),
            schedule_date: None,
            schedule_repeat_period: None,
            quick_reply_shortcut_id: None,
            rich_message: None,
        };
        Ok(Some(edit))
    }
}
