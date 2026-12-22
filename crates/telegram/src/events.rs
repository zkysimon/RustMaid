use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
    vec::IntoIter,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_client::{
    sender::UpdatesReceiver,
    session::{
        storages::ErasedSession,
        types::{PeerId, PeerInfo},
        updates::{State, UpdateAndPeers},
    },
    tl::{self, enums, Serializable},
};
use pagermaid_model::{direct_saved_message, Event};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::{Result, TL_LAYER};

#[cfg(test)]
pub(crate) mod tests;

/// Ordered updates. Move this receiver into one task and clone the account handle
/// for handlers. Dropping a pending `next()` does not discard a staged batch.
pub struct EventReceiver {
    source: UpdatesReceiver,
    session: Arc<ErasedSession>,
    self_id: i64,
    premium: Arc<AtomicBool>,
    batch: Option<Batch>,
}

struct Batch {
    updates: IntoIter<(enums::Update, State)>,
    entities: Entities,
    peers_to_cache: Vec<PeerInfo>,
}

struct Entities {
    users: Vec<String>,
    chats: Vec<String>,
    monoforums: HashSet<i64>,
}

impl Entities {
    fn new(users: &[enums::User], chats: &[enums::Chat]) -> Self {
        let monoforums = chats
            .iter()
            .filter_map(|chat| match chat {
                enums::Chat::Channel(c) if c.monoforum => Some(c.id),
                enums::Chat::ChannelForbidden(c) if c.monoforum => Some(c.id),
                _ => None,
            })
            .collect();
        Self {
            users: users
                .iter()
                .map(|u| STANDARD.encode(u.to_bytes()))
                .collect(),
            chats: chats
                .iter()
                .map(|c| STANDARD.encode(c.to_bytes()))
                .collect(),
            monoforums,
        }
    }
}

impl From<UpdateAndPeers> for Batch {
    fn from((updates, users, chats): UpdateAndPeers) -> Self {
        let peers_to_cache = users
            .iter()
            .map(PeerInfo::from)
            .chain(chats.iter().map(PeerInfo::from))
            .collect();
        Self {
            updates: updates.into_iter(),
            entities: Entities::new(&users, &chats),
            peers_to_cache,
        }
    }
}

impl EventReceiver {
    pub(crate) fn new(
        source: UpdatesReceiver,
        session: Arc<ErasedSession>,
        self_id: i64,
        premium: Arc<AtomicBool>,
    ) -> Self {
        Self {
            source,
            session,
            self_id,
            premium,
            batch: None,
        }
    }

    /// Return one event, or a session/Telegram error. Raw contains a boxed layer-233
    /// Update and every boxed User/Chat from its containing batch, in wire order.
    pub async fn next(&mut self) -> Result<Event> {
        loop {
            if let Some(batch) = &mut self.batch {
                if !batch.peers_to_cache.is_empty() {
                    self.session
                        .cache_peers(batch.peers_to_cache.clone())
                        .await?;
                    batch.peers_to_cache.clear();
                }
                if let Some((update, state)) = batch.updates.next() {
                    return Ok(event_from_update(
                        &update,
                        &state,
                        &batch.entities,
                        self.self_id,
                    ));
                }
                self.sync_update_state().await?;
            }
            let batch = self.source.next().await?;
            if let Some(premium) = batch
                .1
                .iter()
                .find_map(|user| crate::account::owner_premium(user, self.self_id))
            {
                self.premium.store(premium, Ordering::Relaxed);
            }
            self.batch = Some(batch.into());
        }
    }

    /// Forward ordered updates until paused and return the sender to the account owner.
    pub async fn forward(
        mut self,
        output: mpsc::Sender<Event>,
        mut stopped: oneshot::Receiver<()>,
    ) -> Result<mpsc::Sender<Event>> {
        let mut backoff = Duration::from_secs(1);
        loop {
            // Reserve a slot before consuming an update so stopping under backpressure
            // cannot skip an update in the persisted batch.
            let slot = tokio::select! {
                biased;
                _ = &mut stopped => break,
                result = output.reserve() => match result { Ok(slot) => slot, Err(_) => break },
            };
            let result = tokio::select! {
                biased;
                _ = &mut stopped => break,
                result = self.next() => result,
            };
            match result {
                Ok(event) => {
                    slot.send(event);
                    backoff = Duration::from_secs(1);
                }
                Err(error) => {
                    drop(slot);
                    let Some(delay) = error.update_retry_after() else {
                        return Err(error);
                    };
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = tokio::time::sleep(delay.max(backoff)) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
        self.sync_update_state().await?;
        Ok(output)
    }

    /// Checkpoint a completely delivered batch. A partial batch is eligible for
    /// redelivery on restart. Call this on orderly shutdown after handling an event.
    pub async fn sync_update_state(&mut self) -> Result<()> {
        if self
            .batch
            .as_ref()
            .is_some_and(|batch| batch.updates.len() == 0 && batch.peers_to_cache.is_empty())
        {
            self.source.sync_update_state().await?;
            self.batch = None;
        }
        Ok(())
    }
}

fn marked(peer: &enums::Peer) -> i64 {
    PeerId::from(peer).bot_api_dialog_id_unchecked()
}

fn topic_id(
    peer: &enums::Peer,
    saved: bool,
    created: bool,
    id: i32,
    reply: Option<&tl::types::MessageReplyHeader>,
    entities: &Entities,
) -> Option<i64> {
    let enums::Peer::Channel(channel) = peer else {
        return None;
    };
    if saved || entities.monoforums.contains(&channel.channel_id) {
        return None;
    }
    let root = if created {
        id
    } else {
        let reply = reply.filter(|header| header.forum_topic)?;
        if let Some(top) = reply.reply_to_top_id {
            top
        } else {
            if reply.reply_to_scheduled
                || reply.reply_to_ephemeral
                || reply
                    .reply_to_peer_id
                    .as_ref()
                    .is_some_and(|other| other != peer)
            {
                return None;
            }
            reply.reply_to_msg_id?
        }
    };
    (root > 1).then_some(i64::from(root))
}

fn event_from_update(
    update: &enums::Update,
    state: &State,
    entities: &Entities,
    self_id: i64,
) -> Event {
    let bytes = update.to_bytes();
    let mut raw = json!({
        "tl": STANDARD.encode(&bytes),
        "layer": TL_LAYER,
        "type": tl::name_for_id(u32::from_le_bytes(bytes[..4].try_into().unwrap())),
        "users": entities.users,
        "chats": entities.chats,
        "self_id": self_id,
        "seq": state.seq,
        "update_date": state.date,
    });
    let mut event = Event {
        id: 0,
        chat_id: 0,
        sender_id: 0,
        text: String::new(),
        outgoing: false,
        kind: "raw".to_owned(),
        topic_id: None,
        raw: None,
    };
    fill_message(&mut event, &mut raw, update, entities, self_id);
    event.raw = Some(raw);
    event
}

fn fill_message(
    event: &mut Event,
    raw: &mut Value,
    update: &enums::Update,
    entities: &Entities,
    self_id: i64,
) {
    let (kind, message, can_be_saved) = match update {
        enums::Update::NewMessage(u) => ("message", &u.message, true),
        enums::Update::NewChannelMessage(u) => ("message", &u.message, false),
        enums::Update::EditMessage(u) => ("edited", &u.message, true),
        enums::Update::EditChannelMessage(u) => ("edited", &u.message, false),
        enums::Update::NewScheduledMessage(u) => {
            raw["scheduled"] = Value::Bool(true);
            ("scheduled", &u.message, false)
        }
        // Business messages belong to the business connection, with distinct
        // send/reply semantics. Preserve the connection in the raw update.
        _ => return,
    };
    let (id, peer, sender, out, post, saved, created, reply, date) = match message {
        enums::Message::Message(m) => {
            event.text.clone_from(&m.message);
            // TDLib can edit text (including web previews), rich messages and games
            // as rich text. A rich body lives in m.rich_message, separate from media.
            if !matches!(
                m.media.as_ref(),
                None | Some(
                    enums::MessageMedia::Empty
                        | enums::MessageMedia::WebPage(_)
                        | enums::MessageMedia::Game(_)
                )
            ) {
                raw["rich_editable"] = Value::Bool(false);
            }
            raw["edit_date"] = json!(m.edit_date);
            raw["grouped_id"] = json!(m.grouped_id);
            raw["via_bot_id"] = json!(m.via_bot_id);
            raw["forwarded"] = json!(m.fwd_from.is_some());
            raw["reacted"] = json!(m.reactions.is_some());
            (
                m.id,
                &m.peer_id,
                m.from_id.as_ref(),
                m.out || (can_be_saved && direct_saved_message(m, self_id)),
                m.post,
                m.saved_peer_id.is_some(),
                false,
                m.reply_to.as_ref(),
                m.date,
            )
        }
        enums::Message::Service(m) => {
            raw["service"] = Value::Bool(true);
            raw["reacted"] = json!(m.reactions.is_some());
            (
                m.id,
                &m.peer_id,
                m.from_id.as_ref(),
                m.out,
                m.post,
                m.saved_peer_id.is_some(),
                matches!(m.action, enums::MessageAction::TopicCreate(_)),
                m.reply_to.as_ref(),
                m.date,
            )
        }
        // Empty placeholders can also be generated by Telegram's short-sent acknowledgements.
        enums::Message::Empty(_) => return,
    };
    let reply = match reply {
        Some(enums::MessageReplyHeader::Header(header)) => Some(header),
        _ => None,
    };
    if let Some(header) = reply {
        raw["reply_to_message_id"] = json!(header.reply_to_msg_id);
        raw["reply_to_top_id"] = json!(header.reply_to_top_id);
        raw["reply_to_peer_id"] = json!(header.reply_to_peer_id.as_ref().map(marked));
    }

    event.kind = kind.to_owned();
    event.id = i64::from(id);
    event.chat_id = marked(peer);
    event.outgoing = out;
    event.sender_id = sender.map(marked).unwrap_or_else(|| match peer {
        enums::Peer::User(_) if out => self_id,
        enums::Peer::User(_) => event.chat_id,
        enums::Peer::Channel(_) if post => event.chat_id,
        _ => 0,
    });
    event.topic_id = topic_id(peer, saved, created, id, reply, entities);
    raw["date"] = json!(date);
    raw["post"] = json!(post);
}
