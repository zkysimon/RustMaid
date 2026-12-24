mod sudo;
pub use sudo::{sudo_peer_label, sudo_reply_target};

use anyhow::{Context, Result};
use grammers_session::types::{PeerId, PeerKind};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::direct_saved_message;

use crate::{profile_error, rpc, translated_error, Command};

pub(super) fn marked(peer: &e::Peer) -> Option<i64> {
    match peer {
        e::Peer::User(p) => PeerId::user(p.user_id),
        e::Peer::Chat(p) => PeerId::chat(p.chat_id),
        e::Peer::Channel(p) => PeerId::channel(p.channel_id),
    }?
    .bot_api_dialog_id()
}

#[derive(Clone)]
pub(super) struct Dialog {
    pub id: i64,
    pub input: e::InputPeer,
}

impl Dialog {
    pub fn channel(&self) -> Option<e::InputChannel> {
        match &self.input {
            e::InputPeer::Channel(p) => Some(
                t::InputChannel {
                    channel_id: p.channel_id,
                    access_hash: p.access_hash,
                }
                .into(),
            ),
            e::InputPeer::ChannelFromMessage(p) => Some(
                t::InputChannelFromMessage {
                    channel_id: p.channel_id,
                    msg_id: p.msg_id,
                    peer: p.peer.clone(),
                }
                .into(),
            ),
            _ => None,
        }
    }

    pub fn user(&self) -> Option<e::InputUser> {
        match &self.input {
            e::InputPeer::PeerSelf => Some(e::InputUser::UserSelf),
            e::InputPeer::User(p) => Some(
                t::InputUser {
                    user_id: p.user_id,
                    access_hash: p.access_hash,
                }
                .into(),
            ),
            e::InputPeer::UserFromMessage(p) => Some(
                t::InputUserFromMessage {
                    user_id: p.user_id,
                    msg_id: p.msg_id,
                    peer: p.peer.clone(),
                }
                .into(),
            ),
            _ => None,
        }
    }
}

pub(super) struct Page {
    pub more: bool,
    pub messages: Vec<e::Message>,
    pub users: Vec<e::User>,
    pub chats: Vec<e::Chat>,
}

impl TryFrom<e::messages::Messages> for Page {
    type Error = anyhow::Error;
    fn try_from(value: e::messages::Messages) -> Result<Self> {
        use e::messages::Messages;
        let (messages, users, chats, count) = match value {
            Messages::Messages(m) => (m.messages, m.users, m.chats, None),
            Messages::Slice(m) => (m.messages, m.users, m.chats, Some(m.count)),
            Messages::ChannelMessages(m) => (m.messages, m.users, m.chats, Some(m.count)),
            Messages::NotModified(_) => anyhow::bail!("Telegram omitted requested messages"),
        };
        Ok(Self {
            more: count.is_some_and(|n| i64::from(n) > messages.len() as i64),
            messages,
            users,
            chats,
        })
    }
}

pub(super) struct Reply {
    pub message: t::Message,
    pub users: Vec<e::User>,
    pub chats: Vec<e::Chat>,
}

fn in_topic(message: &t::Message, topic: Option<i32>) -> bool {
    let Some(e::MessageReplyHeader::Header(h)) = &message.reply_to else {
        return topic.is_none();
    };
    if !h.forum_topic {
        return topic.is_none();
    }
    let root = h.reply_to_top_id.or_else(|| {
        if h.reply_to_scheduled
            || h.reply_to_ephemeral
            || h.reply_to_peer_id
                .as_ref()
                .is_some_and(|p| p != &message.peer_id)
        {
            None
        } else {
            h.reply_to_msg_id
        }
    });
    match root {
        Some(1) => topic.is_none(),
        Some(id) if id > 1 => topic == Some(id),
        _ => false,
    }
}

fn peer_from_entities(id: i64, users: &[e::User], chats: &[e::Chat]) -> Option<e::InputPeer> {
    let peer = PeerId::from_bot_api_dialog_id(id)?;
    let bare = peer.bare_id()?;
    match peer.kind() {
        PeerKind::Chat => Some(t::InputPeerChat { chat_id: bare }.into()),
        PeerKind::User => users.iter().find_map(|u| match u {
            e::User::User(u) if u.id == bare && u.is_self => Some(e::InputPeer::PeerSelf),
            e::User::User(u) if u.id == bare && !u.min => Some(
                t::InputPeerUser {
                    user_id: bare,
                    access_hash: u.access_hash?,
                }
                .into(),
            ),
            _ => None,
        }),
        PeerKind::Channel => chats.iter().find_map(|c| match c {
            e::Chat::Channel(c) if c.id == bare && !c.min => Some(
                t::InputPeerChannel {
                    channel_id: bare,
                    access_hash: c.access_hash?,
                }
                .into(),
            ),
            _ => None,
        }),
    }
}

pub(super) fn dialog_cursor<'a>(
    dialogs: impl DoubleEndedIterator<Item = &'a e::Dialog>,
    messages: &[e::Message],
    users: &[e::User],
    chats: &[e::Chat],
) -> Option<(i32, i32, e::InputPeer)> {
    dialogs.rev().find_map(|d| {
        let e::Dialog::Dialog(d) = d else { return None };
        let peer = peer_from_entities(marked(&d.peer)?, users, chats)?;
        messages.iter().find_map(|m| match m {
            e::Message::Message(m) if m.id == d.top_message && m.peer_id == d.peer => {
                Some((m.date, m.id, peer.clone()))
            }
            e::Message::Service(m) if m.id == d.top_message && m.peer_id == d.peer => {
                Some((m.date, m.id, peer.clone()))
            }
            _ => None,
        })
    })
}

pub(super) fn chat_matches(chat: &e::Chat, id: i64) -> bool {
    match chat {
        e::Chat::Chat(c) => PeerId::chat(c.id),
        e::Chat::Channel(c) => PeerId::channel(c.id),
        _ => None,
    }
    .and_then(PeerId::bot_api_dialog_id)
        == Some(id)
}

pub(super) fn chat_protected(chat: &e::Chat) -> bool {
    match chat {
        e::Chat::Chat(c) => c.noforwards,
        e::Chat::Channel(c) => c.noforwards,
        _ => true,
    }
}

impl Command<'_> {
    pub(super) async fn self_dialog(&self) -> Result<Dialog> {
        let known = self
            .self_id()
            .or_else(|| (self.owner() && self.event.sender_id > 0).then_some(self.event.sender_id));
        let id = match known {
            Some(id) => id,
            None => {
                let users = self
                    .rpc(&f::users::GetUsers {
                        id: vec![e::InputUser::UserSelf],
                    })
                    .await?;
                users
                    .into_iter()
                    .find_map(|u| match u {
                        e::User::User(u) if u.is_self => Some(u.id),
                        _ => None,
                    })
                    .context("Telegram omitted the account ID")?
            }
        };
        Ok(Dialog {
            id,
            input: e::InputPeer::PeerSelf,
        })
    }

    pub(super) async fn dialog(&self, id: i64) -> Result<Dialog> {
        if let Some(dialog) = self.known_dialog(id).await? {
            return Ok(dialog);
        }
        self.find_dialog(id).await
    }

    // Use packet entities or ask about this peer alone. Permission changes
    // must not enumerate other conversations to resolve a reply target.
    pub(super) async fn known_dialog(&self, id: i64) -> Result<Option<Dialog>> {
        let peer = PeerId::from_bot_api_dialog_id(id)
            .ok_or_else(|| profile_error("profile_e_nof", "Invalid Telegram peer ID."))?;
        if Some(id) == self.self_id() {
            return Ok(Some(Dialog {
                id,
                input: e::InputPeer::PeerSelf,
            }));
        }
        if peer.kind() == PeerKind::Chat {
            return Ok(Some(Dialog {
                id,
                input: t::InputPeerChat {
                    chat_id: peer.bare_id().unwrap(),
                }
                .into(),
            }));
        }
        let from_update = match peer.kind() {
            PeerKind::User => peer_from_entities(id, &self.entities("users")?, &[]),
            PeerKind::Channel => peer_from_entities(id, &[], &self.entities("chats")?),
            PeerKind::Chat => unreachable!(),
        };
        if let Some(input) = from_update {
            return Ok(Some(Dialog { id, input }));
        }
        // Telegram permits ambient authority for some peers (for example,
        // contacts). Accept only a returned entity matching the full marked ID.
        let result = self
            .rpc(&f::messages::GetPeerDialogs {
                peers: vec![t::InputDialogPeer {
                    peer: peer.to_ambient_ref().into(),
                }
                .into()],
            })
            .await;
        match result {
            Ok(e::messages::PeerDialogs::Dialogs(data)) => {
                if let Some(input) = peer_from_entities(id, &data.users, &data.chats) {
                    return Ok(Some(Dialog { id, input }));
                }
            }
            Err(error) => {
                let detail = format!("{error:#}");
                if ![
                    "PEER_ID_INVALID",
                    "CHANNEL_INVALID",
                    "CHANNEL_PRIVATE",
                    "USER_ID_INVALID",
                ]
                .iter()
                .any(|code| detail.contains(code))
                {
                    return Err(error);
                }
            }
        }
        Ok(None)
    }

    pub(super) fn entities<T: grammers_tl_types::Deserializable>(
        &self,
        key: &str,
    ) -> Result<Vec<T>> {
        self.raw_field(key)
            .as_array()
            .into_iter()
            .flatten()
            .map(|value| rpc::decode(value.as_str().context("expected boxed Telegram entity")?))
            .collect()
    }

    async fn find_dialog(&self, id: i64) -> Result<Dialog> {
        let mut request = f::messages::GetDialogs {
            exclude_pinned: false,
            folder_id: None,
            offset_date: 0,
            offset_id: 0,
            offset_peer: e::InputPeer::Empty,
            limit: 100,
            hash: 0,
        };
        for _ in 0..10 {
            let (dialogs, messages, users, chats, more) = match self.rpc(&request).await? {
                e::messages::Dialogs::Dialogs(r) => {
                    (r.dialogs, r.messages, r.users, r.chats, false)
                }
                e::messages::Dialogs::Slice(r) => (r.dialogs, r.messages, r.users, r.chats, true),
                e::messages::Dialogs::NotModified(_) => break,
            };
            if let Some(input) = peer_from_entities(id, &users, &chats) {
                return Ok(Dialog { id, input });
            }
            if !more {
                break;
            }
            // Use the last dialog with an identifiable top message, as grammers'
            // dialog iterator does. Never substitute another dialog's message ID.
            let cursor = dialog_cursor(dialogs.iter(), &messages, &users, &chats);
            let Some((date, last_id, peer)) = cursor else {
                break;
            };
            if request.offset_id == last_id
                && request.offset_peer == peer
                && request.offset_date == date
            {
                break;
            }
            request.exclude_pinned = true;
            request.offset_date = date;
            request.offset_id = last_id;
            request.offset_peer = peer;
        }
        Err(translated_error(
            "profile_unresolved_id",
            "Telegram could not resolve that numeric ID. Use a username or reply to a message.",
        ))
    }
    pub(super) async fn target(&self, word: &str) -> Result<Dialog> {
        if word == "me" || word == "self" {
            return self.self_dialog().await;
        }
        if let Ok(id) = word.parse::<i64>() {
            return self.dialog(id).await;
        }
        let name = word.strip_prefix('@').unwrap_or(word);
        if name.is_empty()
            || name.len() > 32
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(profile_error(
                "arg_error",
                "Expected a Telegram username or numeric peer ID.",
            ));
        }
        let e::contacts::ResolvedPeer::Peer(info) = self
            .rpc(&f::contacts::ResolveUsername {
                username: name.to_owned(),
                referer: None,
            })
            .await?;
        let id = marked(&info.peer).context("invalid Telegram peer ID in username response")?;
        if Some(id) == self.self_id() {
            return self.self_dialog().await;
        }
        match peer_from_entities(id, &info.users, &info.chats) {
            Some(input) => Ok(Dialog { id, input }),
            None => self.dialog(id).await,
        }
    }

    pub(super) fn original_message(&self) -> Result<Option<t::Message>> {
        self.packet_message(false)
    }

    fn packet_message(&self, edited: bool) -> Result<Option<t::Message>> {
        let Some(encoded) = self.raw_field("tl").as_str() else {
            return Ok(None);
        };
        let update: e::Update = rpc::decode(encoded)?;
        let (message, channel) = match (edited, update) {
            (false, e::Update::NewMessage(u)) => (u.message, false),
            (false, e::Update::NewChannelMessage(u)) => (u.message, true),
            (true, e::Update::EditMessage(u)) => (u.message, false),
            (true, e::Update::EditChannelMessage(u)) => (u.message, true),
            _ => return Ok(None),
        };
        if let e::Message::Message(m) = &message {
            anyhow::ensure!(
                !channel || matches!(m.peer_id, e::Peer::Channel(_)),
                "invalid peer in the original channel update"
            );
        }
        match message {
            e::Message::Message(m)
                if i64::from(m.id) == self.event.id
                    && marked(&m.peer_id) == Some(self.event.chat_id) =>
            {
                Ok(Some(m))
            }
            _ => Ok(None),
        }
    }

    fn in_saved_subdialog(&self, message: &t::Message) -> bool {
        // Telegram can mark a direct Saved Messages post with the owner's
        // own peer. Require the same identity checks as the event decoder.
        message.saved_peer_id.is_some()
            && !self
                .self_id()
                .is_some_and(|owner| direct_saved_message(message, owner))
    }

    pub(super) fn has_subdialog(&self) -> Result<bool> {
        if self
            .original_message()?
            .is_some_and(|m| self.in_saved_subdialog(&m))
        {
            return Ok(true);
        }
        let is_channel = PeerId::from_bot_api_dialog_id(self.event.chat_id)
            .is_some_and(|p| p.kind() == PeerKind::Channel);
        if !is_channel {
            return Ok(false);
        }
        Ok(self.entities::<e::Chat>("chats")?.iter().any(|chat| {
            matches!(chat, e::Chat::Channel(c) if c.monoforum && chat_matches(chat, self.event.chat_id))
        }))
    }

    pub(super) fn mentioned_user(&self) -> Result<Option<i64>> {
        Ok(self
            .original_message()?
            .and_then(|m| m.entities)
            .into_iter()
            .flatten()
            .find_map(|e| match e {
                e::MessageEntity::MentionName(m) => Some(m.user_id),
                _ => None,
            }))
    }

    pub(super) fn reply_id(&self) -> Result<Option<i32>> {
        if let Some(m) = self.original_message()? {
            if let Some(e::MessageReplyHeader::Header(h)) = m.reply_to {
                if h.reply_to_scheduled
                    || h.reply_to_ephemeral
                    || h.reply_to_peer_id
                        .as_ref()
                        .is_some_and(|p| marked(p) != Some(self.event.chat_id))
                {
                    return Err(translated_error(
                        "message_ordinary_reply",
                        "Reply to an ordinary message in this conversation.",
                    ));
                }
                // A plain post in a forum topic automatically references the
                // topic root. It is not a user-selected reply target.
                if h.forum_topic && h.reply_to_msg_id == Some(self.topic()?.unwrap_or(1)) {
                    return Ok(None);
                }
                return h
                    .reply_to_msg_id
                    .map(|id| rpc::message_id(id.into()))
                    .transpose();
            }
            return Ok(None);
        }
        if self
            .raw_field("reply_to_peer_id")
            .as_i64()
            .is_some_and(|id| id != self.event.chat_id)
        {
            return Err(translated_error(
                "not_reply",
                "Reply to a message in this conversation.",
            ));
        }
        let id = self
            .raw_field("reply_to_message_id")
            .as_i64()
            .map(rpc::message_id)
            .transpose()?;
        Ok(id.filter(|id| Some(i64::from(*id)) != self.event.topic_id))
    }

    pub(super) async fn message_page(&self, dialog: &Dialog, id: i32) -> Result<Page> {
        self.message_ids(dialog.channel(), &[id]).await
    }

    async fn message_ids(&self, channel: Option<e::InputChannel>, ids: &[i32]) -> Result<Page> {
        let ids = ids
            .iter()
            .map(|&id| t::InputMessageId { id }.into())
            .collect();
        let result = match channel {
            Some(channel) => {
                self.rpc(&f::channels::GetMessages { channel, id: ids })
                    .await?
            }
            None => self.rpc(&f::messages::GetMessages { id: ids }).await?,
        };
        Page::try_from(result)
    }

    async fn find_message(&self, dialog: &Dialog, id: i32) -> Result<Option<Reply>> {
        let page = self.message_page(dialog, id).await?;
        let topic = self.topic()?;
        let message = page.messages.into_iter().find_map(|m| match m {
            e::Message::Message(m) if m.id == id && self.in_conversation(&m, topic) => Some(m),
            _ => None,
        });
        Ok(message.map(|message| Reply {
            message,
            users: page.users,
            chats: page.chats,
        }))
    }

    pub(super) async fn reply(&self, dialog: &Dialog, id: i32) -> Result<Reply> {
        self.find_message(dialog, id).await?.ok_or_else(|| {
            translated_error(
                "msg_ValueError",
                "That message is unavailable in this chat or topic.",
            )
        })
    }

    // Events can be redelivered before an update batch is checkpointed.
    // For mutations with a moving selection ("latest N"), mark the original
    // command before the first change. A replay must not select another N.
    pub(super) async fn begin_mutation(&self, dialog: &Dialog, status: &str) -> Result<bool> {
        let Some(current) = self.find_message(dialog, self.command_id()?).await? else {
            return Ok(false);
        };
        let m = current.message;
        if !self.outgoing_message(&m)
            || m.post
            || m.message != self.event.text
            || m.fwd_from.is_some()
            || m.via_bot_id.is_some()
            || m.from_id.as_ref().is_some_and(|from| {
                let owner = self
                    .self_id()
                    .or_else(|| (self.event.sender_id > 0).then_some(self.event.sender_id));
                marked(from) != owner
            })
        {
            return Ok(false);
        }
        match self.host.invoke(self.event.response(status)).await {
            Ok(_) => Ok(true),
            Err(error) => {
                let detail = format!("{error:#}");
                if detail.contains("MESSAGE_NOT_MODIFIED") || detail.contains("MESSAGE_ID_INVALID")
                {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(super) fn in_conversation(&self, message: &t::Message, topic: Option<i32>) -> bool {
        marked(&message.peer_id) == Some(self.event.chat_id)
            && !self.in_saved_subdialog(message)
            && in_topic(message, topic)
    }

    pub(super) fn outgoing_message(&self, message: &t::Message) -> bool {
        message.out
            || self
                .self_id()
                .is_some_and(|id| direct_saved_message(message, id))
    }

    pub(super) fn author(&self, message: &t::Message) -> Option<i64> {
        if let Some(peer) = &message.from_id {
            return marked(peer);
        }
        if self.outgoing_message(message) && !message.post {
            return self.self_id().or_else(|| {
                (self.owner() && self.event.sender_id > 0).then_some(self.event.sender_id)
            });
        }
        if message.post || matches!(message.peer_id, e::Peer::User(_)) {
            return marked(&message.peer_id);
        }
        None
    }

    pub(super) fn reply_peer(&self, dialog: &Dialog, reply: &Reply, id: i64) -> Result<Dialog> {
        if id == dialog.id {
            return Ok(dialog.clone());
        }
        let peer = PeerId::from_bot_api_dialog_id(id)
            .ok_or_else(|| profile_error("profile_e_no", "Unknown message sender."))?;
        let bare = peer.bare_id().unwrap();
        let input = if Some(id) == self.self_id() {
            e::InputPeer::PeerSelf
        } else if let Some(input) = peer_from_entities(id, &reply.users, &reply.chats) {
            input
        } else {
            match peer.kind() {
                PeerKind::User => t::InputPeerUserFromMessage {
                    peer: dialog.input.clone(),
                    msg_id: reply.message.id,
                    user_id: bare,
                }
                .into(),
                PeerKind::Channel => t::InputPeerChannelFromMessage {
                    peer: dialog.input.clone(),
                    msg_id: reply.message.id,
                    channel_id: bare,
                }
                .into(),
                PeerKind::Chat => t::InputPeerChat { chat_id: bare }.into(),
            }
        };
        Ok(Dialog { id, input })
    }

    pub(super) async fn chat(&self, dialog: &Dialog) -> Result<e::Chat> {
        let result = match &dialog.input {
            e::InputPeer::Chat(p) => {
                self.rpc(&f::messages::GetChats {
                    id: vec![p.chat_id],
                })
                .await?
            }
            _ => {
                self.rpc(&f::channels::GetChannels {
                    id: vec![dialog.channel().context("expected a channel")?],
                })
                .await?
            }
        };
        let chats = match result {
            e::messages::Chats::Chats(c) => c.chats,
            e::messages::Chats::Slice(c) => c.chats,
        };
        chats
            .into_iter()
            .find(|c| chat_matches(c, dialog.id))
            .ok_or_else(|| profile_error("profile_e_no", "Telegram did not return this chat."))
    }

    pub(super) async fn can_delete_others(&self, dialog: &Dialog) -> Result<bool> {
        if dialog.user().is_some() {
            return Ok(true);
        }
        let (creator, rights) = match self.chat(dialog).await? {
            e::Chat::Chat(c) if !c.left && !c.deactivated => (c.creator, c.admin_rights),
            e::Chat::Channel(c) if !c.min && !c.left && !c.monoforum => (c.creator, c.admin_rights),
            _ => return Ok(false),
        };
        Ok(creator || matches!(rights, Some(e::ChatAdminRights::Rights(r)) if r.delete_messages))
    }
}
