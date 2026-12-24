use std::collections::BTreeMap;

use anyhow::{ensure, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::Action;

use crate::{
    peer::{Dialog, Page},
    rpc, translated_error, Command,
};

const MAX_PRUNE: i32 = 1000;
const PAGE_SIZE: i32 = 100;

struct Selection {
    first: i32,
    limit: usize,
    sender: Option<Dialog>,
    own_only: bool,
}

impl Command<'_> {
    pub(super) async fn delete_ids(&self, dialog: &Dialog, ids: &[i32]) -> Result<()> {
        ensure!(
            dialog.id == self.event.chat_id
                && !ids.is_empty()
                && ids.len() <= 100
                && ids.iter().all(|&id| id > 0),
            "invalid deletion batch"
        );
        if let Some(channel) = dialog.channel() {
            self.rpc(&f::channels::DeleteMessages {
                channel,
                id: ids.to_vec(),
            })
            .await?;
        } else {
            // Non-channel message IDs are account-wide. Callers only pass the
            // event itself or messages whose peer and thread they verified.
            self.rpc(&f::messages::DeleteMessages {
                revoke: true,
                id: ids.to_vec(),
            })
            .await?;
        }
        Ok(())
    }

    fn own_message(&self, m: &t::Message) -> bool {
        if !self.outgoing_message(m) || m.post {
            return false;
        }
        match &m.from_id {
            None => true,
            Some(e::Peer::User(u)) => {
                self.self_id()
                    .or_else(|| (self.event.sender_id > 0).then_some(self.event.sender_id))
                    == Some(u.user_id)
            }
            _ => false,
        }
    }

    async fn require_delete_rights(&self, dialog: &Dialog) -> Result<()> {
        if !self.can_delete_others(dialog).await? {
            return Err(
                self.delete_permission("Delete-messages permission is required in this chat.")
            );
        }
        Ok(())
    }

    pub(super) async fn delete_reply(&self, args: &str) -> Result<Vec<Action>> {
        if !args.trim().is_empty() {
            return Err(translated_error(
                "arg_error",
                "Usage: del (optionally reply to a message)",
            ));
        }
        let dialog = self.dialog(self.event.chat_id).await?;
        let command = self.command_id()?;
        let mut ids = vec![];
        if let Some(id) = self.reply_id()? {
            if id >= command {
                return Err(translated_error(
                    "not_reply",
                    "Reply to an earlier message.",
                ));
            }
            let reply = self.reply(&dialog, id).await?;
            if !self.own_message(&reply.message) {
                self.require_delete_rights(&dialog).await?;
            }
            ids.push(id);
        }
        ids.push(command);
        self.delete_ids(&dialog, &ids).await?;
        tracing::info!(count = ids.len(), "Deleted messages");
        Ok(vec![])
    }

    async fn history(&self, dialog: &Dialog, offset: i32, first: i32) -> Result<Page> {
        let max_id = self.command_id()?;
        let result = if let Some(topic) = self.topic()? {
            self.rpc(&f::messages::GetReplies {
                peer: dialog.input.clone(),
                msg_id: topic,
                offset_id: offset,
                offset_date: 0,
                add_offset: 0,
                limit: PAGE_SIZE,
                max_id,
                min_id: first - 1,
                hash: 0,
            })
            .await?
        } else {
            self.rpc(&f::messages::GetHistory {
                peer: dialog.input.clone(),
                offset_id: offset,
                offset_date: 0,
                add_offset: 0,
                limit: PAGE_SIZE,
                max_id,
                min_id: first - 1,
                hash: 0,
            })
            .await?
        };
        result.try_into()
    }

    async fn search(
        &self,
        dialog: &Dialog,
        sender: &Dialog,
        offset: i32,
        first: i32,
    ) -> Result<Page> {
        self.rpc(&f::messages::Search {
            peer: dialog.input.clone(),
            q: String::new(),
            from_id: Some(sender.input.clone()),
            saved_peer_id: None,
            saved_reaction: None,
            top_msg_id: self.topic()?,
            filter: e::MessagesFilter::InputMessagesFilterEmpty,
            min_date: 0,
            max_date: 0,
            offset_id: offset,
            add_offset: 0,
            limit: PAGE_SIZE,
            max_id: self.command_id()?,
            min_id: first - 1,
            hash: 0,
        })
        .await?
        .try_into()
    }

    async fn select(&self, dialog: &Dialog, selection: &Selection) -> Result<BTreeMap<i32, bool>> {
        let mut selected = BTreeMap::new();
        let mut offset = self.command_id()?;
        let topic = self.topic()?;
        // Collect before deleting. Fetch recent history first because a new
        // message may not be in Telegram's sender search index yet.
        let mut recent = true;
        for page_number in 1..=32 {
            if selected.len() >= selection.limit {
                break;
            }
            let page = match (recent, &selection.sender) {
                (false, Some(sender)) => {
                    self.search(dialog, sender, offset, selection.first).await?
                }
                _ => self.history(dialog, offset, selection.first).await?,
            };
            let mut oldest = offset;
            let more = page.more || page.messages.len() >= PAGE_SIZE as usize;
            for entry in page.messages {
                let id = entry.id();
                if id < 1 || id >= offset {
                    continue;
                }
                oldest = oldest.min(id);
                let e::Message::Message(m) = entry else {
                    continue;
                };
                if id < selection.first || !self.in_conversation(&m, topic) {
                    continue;
                }
                let own = self.own_message(&m);
                let matches = match &selection.sender {
                    None => true,
                    Some(_) if selection.own_only => own,
                    Some(sender) => self.author(&m) == Some(sender.id),
                };
                if matches {
                    selected.insert(id, own);
                }
            }
            if recent && selection.sender.is_some() {
                recent = false;
                // Search from the original upper bound, deduplicating the
                // recent messages, even when history returned an empty page.
                continue;
            }
            if oldest <= selection.first || !more || oldest == offset {
                break;
            }
            if page_number == 32 && selected.len() < selection.limit {
                return Err(translated_error(
                    "prune_page_limit",
                    "The requested selection requires more than 32 pages. Choose a smaller range.",
                ));
            }
            offset = oldest;
        }
        while selected.len() > selection.limit {
            selected.pop_first();
        }
        Ok(selected)
    }

    pub(super) async fn prune(&self, kind: &str, args: &str) -> Result<Vec<Action>> {
        let arg = args.trim();
        let command = self.command_id()?;
        let range = kind == "prune" || (kind == "selfprune" && arg.is_empty());
        let mut first = 1;
        let mut reply_id = None;
        if range || kind == "yourprune" {
            let id = self.reply_id()?.ok_or_else(|| {
                translated_error("not_reply", "Reply to a message in this chat or topic.")
            })?;
            if id >= command {
                return Err(translated_error(
                    "not_reply",
                    "Reply to an earlier message.",
                ));
            }
            reply_id = Some(id);
        }
        let limit = if range {
            if !arg.is_empty() {
                return Err(translated_error(
                    "arg_error",
                    "Use prune as a reply without a count.",
                ));
            }
            first = reply_id.unwrap();
            if command - first > MAX_PRUNE {
                return Err(translated_error(
                    "prune_range_limit",
                    "The prune range may span at most 1000 preceding message IDs.",
                ));
            }
            MAX_PRUNE as usize
        } else {
            arg.parse::<usize>()
                .ok()
                .filter(|n| *n <= MAX_PRUNE as usize)
                .ok_or_else(|| {
                    translated_error("arg_error", "Specify a message count from 0 to 1000.")
                })?
        };
        let dialog = self.dialog(self.event.chat_id).await?;
        let reply = match reply_id {
            Some(id) => Some(self.reply(&dialog, id).await?),
            None => None,
        };
        let sender = match kind {
            "selfprune" => Some(self.self_dialog().await?),
            "yourprune" => {
                let reply = reply.as_ref().unwrap();
                let id = self
                    .author(&reply.message)
                    .ok_or_else(|| translated_error("profile_e_no", "Unknown message sender."))?;
                Some(self.reply_peer(&dialog, reply, id)?)
            }
            _ => None,
        };
        let selection = Selection {
            first,
            limit,
            sender,
            own_only: kind == "selfprune",
        };
        // Only range operations lack the existing count-based mutation
        // receipt. Wrap selection, not deletion/receipt cleanup: by then the
        // original command may already have been deleted.
        let selection_work = self.select(&dialog, &selection);
        let selected = if range {
            self.with_progress(crate::progress::Stage::Select, selection_work)
                .await?
        } else {
            selection_work.await?
        };
        if selected.values().any(|&own| !own) {
            self.require_delete_rights(&dialog).await?;
        }
        let ids: Vec<_> = selected.keys().rev().copied().collect();
        if !range
            && !ids.is_empty()
            && !self
                .begin_mutation(
                    &dialog,
                    self.lang
                        .text("prune_process", "Deleting the selected messages…"),
                )
                .await?
        {
            return Ok(vec![]);
        }
        let mut removed = 0;
        for batch in ids.chunks(PAGE_SIZE as usize) {
            if let Err(error) = self.delete_ids(&dialog, batch).await {
                let cause = rpc::user_error(&error, &self.lang).unwrap_or_else(|| {
                    self.lang
                        .text(
                            "prune_unconfirmed",
                            "Telegram did not confirm the next batch.",
                        )
                        .into()
                });
                let confirmed = self
                    .lang
                    .text("prune_partial", "Confirmed deletion of {count} messages.")
                    .replace("{count}", &removed.to_string());
                return Ok(self.response(format!("{confirmed} {cause}")));
            }
            removed += batch.len();
        }
        self.delete_ids(&dialog, &[command]).await?;
        let (reported, requested) = if range {
            let total = removed + 1; // The command itself was also deleted.
            (total, total)
        } else {
            (removed, limit)
        };
        let end = self.lang.text("prune_hint2", "messages.");
        let report = format!(
            "{} {reported} / {requested} {end}",
            self.lang.text("spn_deleted", "Deleted")
        );
        tracing::info!(command = kind, removed, "Pruned chat messages");
        let receipt = self.host.invoke(self.notice(report)).await?;
        // A receipt without an attributable sent message ID can occur with
        // short acknowledgements. Leave the notice in place in that case.
        if receipt["chat_id"].as_i64() == Some(dialog.id) {
            if let Some(id) = receipt["message_id"]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|id| *id > command)
            {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                self.delete_ids(&dialog, &[id]).await?;
            }
        }
        Ok(vec![])
    }
}
