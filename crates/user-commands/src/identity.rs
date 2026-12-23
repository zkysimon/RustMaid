use anyhow::Result;
use grammers_tl_types::{enums as e, functions as f};
use pagermaid_model::{Action, FormattedText, TextStyle};
use pagermaid_services::i18n::Catalog;
use std::time::Duration;

use crate::{
    peer::{chat_matches, chat_protected, marked, Dialog},
    translated_error, Command,
};

fn field(out: &mut FormattedText, name: &str, value: impl ToString) {
    if !out.as_str().is_empty() {
        out.push("\n");
    }
    out.styled(TextStyle::Bold, name);
    out.push(": ");
    out.styled(TextStyle::Code, &value.to_string());
}

// Only explicitly displayed profile fields. Do not serialize SDK entities:
// access hashes, file references, phone numbers and private metadata are not IDs.
fn peer_fields(
    out: &mut FormattedText,
    id: i64,
    users: &[e::User],
    chats: &[e::Chat],
    lang: &Catalog,
) {
    if let Some(user) = users.iter().find_map(|u| match u {
        e::User::User(u) if u.id == id => Some(u),
        _ => None,
    }) {
        if let Some(v) = &user.first_name {
            field(out, lang.text("profile_fname", "First name"), v);
        }
        if let Some(v) = &user.last_name {
            field(out, lang.text("profile_lname", "Last name"), v);
        }
        if let Some(v) = &user.username {
            field(
                out,
                lang.text("profile_username", "Username"),
                format!("@{v}"),
            );
        }
        field(
            out,
            lang.text("id_bot_label", "Bot"),
            if user.bot {
                lang.text("profile_yes", "true")
            } else {
                lang.text("profile_no", "false")
            },
        );
        return;
    }
    if let Some(chat) = chats.iter().find(|c| chat_matches(c, id)) {
        match chat {
            e::Chat::Chat(c) => {
                field(out, lang.text("profile_title", "Title"), &c.title);
                field(
                    out,
                    lang.text("id_protected_label", "Protected"),
                    if c.noforwards {
                        lang.text("profile_yes", "true")
                    } else {
                        lang.text("profile_no", "false")
                    },
                );
            }
            e::Chat::Channel(c) => {
                field(out, lang.text("profile_title", "Title"), &c.title);
                if let Some(v) = &c.username {
                    field(
                        out,
                        lang.text("profile_username", "Username"),
                        format!("@{v}"),
                    );
                }
                field(
                    out,
                    lang.text("id_protected_label", "Protected"),
                    if c.noforwards {
                        lang.text("profile_yes", "true")
                    } else {
                        lang.text("profile_no", "false")
                    },
                );
            }
            _ => {}
        }
    }
}

impl Command<'_> {
    async fn topic_title(&self, out: &mut FormattedText, dialog: Option<&Dialog>) {
        let Ok(Some(topic)) = self.topic() else {
            return;
        };
        // A failed or slow optional lookup must not suppress the basic IDs.
        // Query only this topic through the authenticated current conversation.
        let title = tokio::time::timeout(Duration::from_secs(2), async {
            let dialog = match dialog {
                Some(dialog) => dialog.clone(),
                None => self
                    .known_dialog(self.event.chat_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("unknown current conversation"))?,
            };
            if dialog.id != self.event.chat_id || dialog.channel().is_none() {
                return Ok::<_, anyhow::Error>(None);
            }
            let e::messages::ForumTopics::Topics(result) = self
                .rpc(&f::messages::GetForumTopicsById {
                    peer: dialog.input,
                    topics: vec![topic],
                })
                .await?;
            Ok(result.topics.into_iter().find_map(|item| match item {
                e::ForumTopic::Topic(item)
                    if item.id == topic
                        && marked(&item.peer) == Some(self.event.chat_id)
                        && !item.hidden
                        && !item.title_missing
                        && !item.title.is_empty() =>
                {
                    Some(item.title)
                }
                _ => None,
            }))
        })
        .await;
        if let Ok(Ok(Some(title))) = title {
            field(out, self.lang.text("id_topic_title", "Topic title"), title);
        }
    }

    pub(super) async fn identity(&self, args: &str) -> Result<Vec<Action>> {
        if !args.trim().is_empty() {
            return Err(translated_error(
                "arg_error",
                "Reply to a message or use id without arguments.",
            ));
        }
        let mut out = FormattedText::new();
        field(&mut out, "Chat", self.event.chat_id);
        field(&mut out, "Sender", self.event.sender_id);
        field(&mut out, "Message", self.event.id);
        if let Some(id) = self.event.topic_id {
            field(&mut out, "Topic", id);
        }
        let users = self.entities::<e::User>("users")?;
        let chats = self.entities::<e::Chat>("chats")?;
        peer_fields(&mut out, self.event.chat_id, &users, &chats, &self.lang);
        if let Some(id) = self.reply_id()? {
            let dialog = self.dialog(self.event.chat_id).await?;
            let reply = self.reply(&dialog, id).await?;
            field(
                &mut out,
                self.lang.text("id_reply_message", "Reply message"),
                reply.message.id,
            );
            self.topic_title(&mut out, Some(&dialog)).await;
            // Do not reveal additional metadata for protected or ephemeral messages.
            if self.check_forward(&reply).is_err()
                || self.check_media_source(&dialog, &reply).await.is_err()
                || chats
                    .iter()
                    .any(|c| chat_matches(c, dialog.id) && chat_protected(c))
            {
                return Ok(vec![self.event.formatted_response(out)]);
            }
            if let Some(sender) = self.author(&reply.message) {
                field(
                    &mut out,
                    self.lang.text("id_reply_sender", "Reply sender"),
                    sender,
                );
                peer_fields(&mut out, sender, &reply.users, &reply.chats, &self.lang);
            }
            if let Some(e::MessageFwdHeader::Header(fwd)) = &reply.message.fwd_from {
                if let Some(source) = fwd.from_id.as_ref().and_then(marked) {
                    field(
                        &mut out,
                        self.lang.text("id_forward_source", "Forward source"),
                        source,
                    );
                    peer_fields(&mut out, source, &reply.users, &reply.chats, &self.lang);
                    if let Some(post) = fwd.channel_post {
                        field(
                            &mut out,
                            self.lang.text("id_forward_message", "Forward message"),
                            post,
                        );
                    }
                    field(
                        &mut out,
                        self.lang.text("id_forward_timestamp", "Forward timestamp"),
                        fwd.date,
                    );
                } else {
                    field(
                        &mut out,
                        self.lang.text("id_forward_source", "Forward source"),
                        self.lang.text("id_hidden_origin", "Hidden"),
                    );
                }
            }
            // Public Telegram object IDs only, not Pyrogram's opaque file IDs
            // which embed server-issued authorization material.
            match &reply.message.media {
                Some(e::MessageMedia::Photo(m)) => {
                    if let Some(e::Photo::Photo(p)) = &m.photo {
                        field(&mut out, self.lang.text("id_photo_id", "Photo ID"), p.id);
                    }
                }
                Some(e::MessageMedia::Document(m)) => {
                    if let Some(e::Document::Document(d)) = &m.document {
                        field(
                            &mut out,
                            self.lang.text("id_document_id", "Document ID"),
                            d.id,
                        );
                    }
                }
                _ => {}
            }
        } else {
            self.topic_title(&mut out, None).await;
        }
        Ok(vec![self.event.formatted_response(out)])
    }
}
