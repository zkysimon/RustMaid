use anyhow::{bail, ensure, Context, Result};
use grammers_tl_types::{enums as e, types as t};
use pagermaid_model::Event;

use super::marked;
use crate::{Command, Host};

fn matches_packet(cmd: &Command<'_>, m: &t::Message, owner: i64, topic: Option<i32>) -> bool {
    let event = cmd.event;
    let outgoing = cmd.outgoing_message(m);
    let sender = match (&m.from_id, &m.peer_id) {
        (Some(peer), _) => marked(peer),
        (None, e::Peer::User(_)) if outgoing => Some(owner),
        (None, e::Peer::User(_)) => Some(event.chat_id),
        (None, e::Peer::Channel(_)) if m.post => Some(event.chat_id),
        _ => Some(0),
    };
    i64::from(m.id) == event.id
        && cmd.in_conversation(m, topic)
        && m.message == event.text
        && sender == Some(event.sender_id)
        && outgoing == event.outgoing
        && m.fwd_from.is_none()
        && m.via_bot_id.is_none()
        && m.via_business_bot_id.is_none()
        && m.guestchat_via_from.is_none()
        && !m.from_scheduled
        && m.quick_reply_shortcut_id.is_none()
}

fn selected_reply(
    cmd: &Command<'_>,
    original: &t::Message,
    topic: Option<i32>,
) -> Result<Option<i32>> {
    let header = match &original.reply_to {
        None => None,
        Some(e::MessageReplyHeader::Header(header)) => Some(header),
        _ => bail!("expected an ordinary message reply"),
    };
    for (field, expected) in [
        (
            "reply_to_message_id",
            header.and_then(|h| h.reply_to_msg_id).map(i64::from),
        ),
        (
            "reply_to_top_id",
            header.and_then(|h| h.reply_to_top_id).map(i64::from),
        ),
        (
            "reply_to_peer_id",
            header
                .and_then(|h| h.reply_to_peer_id.as_ref())
                .and_then(marked),
        ),
    ] {
        let value = cmd.raw_field(field);
        ensure!(
            value.is_null() || value.as_i64().is_some_and(|id| Some(id) == expected),
            "inconsistent reply metadata"
        );
    }
    let Some(header) = header else {
        ensure!(
            ["reply_sender_id", "reply_to_message"]
                .iter()
                .all(|key| cmd.raw_field(key).is_null()),
            "reply is missing from the original message"
        );
        return Ok(None);
    };
    ensure!(
        !header.reply_to_scheduled
            && !header.reply_to_ephemeral
            && header.reply_from.is_none()
            && header
                .reply_to_peer_id
                .as_ref()
                .is_none_or(|peer| peer == &original.peer_id),
        "expected an ordinary reply in this chat"
    );
    let selected = header.reply_to_msg_id.context("missing reply message ID")?;
    ensure!(
        selected > 0 && selected < original.id,
        "invalid reply message ID"
    );
    if header.forum_topic && selected == topic.unwrap_or(1) {
        // A normal post in a forum references its root even without a user-selected reply.
        ensure!(
            header.reply_to_top_id.is_none()
                && !header.quote
                && header.quote_text.is_none()
                && header.quote_rich.is_none(),
            "explicit topic-root reply has no verified sender"
        );
        return Ok(None);
    }
    Ok(Some(selected))
}

/// Resolve an implicit sudo target against the original update and the same account's RPC.
pub async fn sudo_reply_target(event: &Event, host: &dyn Host) -> Result<i64> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let owner = cmd.self_id().context("missing Telegram account identity")?;
    let edited = matches!(event.kind.as_str(), "edit" | "edited" | "edited_message");
    let original = cmd
        .packet_message(edited)?
        .context("missing original sudo message")?;
    let command_id = cmd.command_id()?;
    let topic = cmd.topic()?;
    ensure!(
        matches_packet(&cmd, &original, owner, topic)
            && !cmd.has_subdialog()?
            && (topic.is_none() || matches!(original.peer_id, e::Peer::Channel(_))),
        "invalid sudo packet"
    );
    let Some(selected) = selected_reply(&cmd, &original, topic)? else {
        return Ok(event.chat_id);
    };

    // Non-channel GetMessages uses account-wide message IDs. Verify the scope of
    // both returned rows before trusting the selected message's immediate author.
    let channel = if matches!(original.peer_id, e::Peer::Channel(_)) {
        Some(
            cmd.known_dialog(event.chat_id)
                .await?
                .and_then(|dialog| dialog.channel())
                .context("Telegram did not identify the command channel")?,
        )
    } else {
        None
    };
    let page = cmd.message_ids(channel, &[command_id, selected]).await?;
    ensure!(
        page.messages.len() == 2,
        "expected the command and its reply target"
    );
    let message = |id| {
        page.messages.iter().find_map(|row| match row {
            e::Message::Message(m) if m.id == id && cmd.in_conversation(m, topic) => Some(m),
            _ => None,
        })
    };
    let current = message(command_id).context("command is no longer in this chat or topic")?;
    ensure!(
        matches_packet(&cmd, current, owner, topic) && current.reply_to == original.reply_to,
        "sudo command changed since delivery"
    );
    let target = message(selected).context("reply is no longer in this chat or topic")?;
    // Saved forwards may carry source attribution without a local sender.
    ensure!(
        target.fwd_from.is_none()
            || target.from_id.is_some()
            || target.out
            || event.chat_id != owner,
        "missing local sender of saved forward"
    );
    cmd.author(target)
        .context("Telegram omitted the reply sender")
}

/// Lookup a single admitted numeric sudo member using the active account.
/// Never enumerate unrelated dialogs or change membership on a missing entity.
pub async fn sudo_peer_label(event: &Event, host: &dyn Host, id: i64) -> Option<String> {
    use grammers_session::types::{PeerId, PeerKind};
    use grammers_tl_types::functions as f;
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let peer = PeerId::from_bot_api_dialog_id(id)?;
    let bare = peer.bare_id()?;
    let label = |users: &[e::User], chats: &[e::Chat]| -> Option<String> {
        match peer.kind() {
            PeerKind::User => users.iter().find_map(|user| match user {
                e::User::User(u) if u.id == bare && !u.deleted => Some(
                    [u.first_name.as_deref(), u.last_name.as_deref()]
                        .into_iter()
                        .flatten()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            }),
            PeerKind::Chat | PeerKind::Channel => chats.iter().find_map(|chat| {
                if !super::chat_matches(chat, id) {
                    return None;
                }
                match chat {
                    e::Chat::Chat(c) => Some(c.title.clone()),
                    e::Chat::Channel(c) => Some(c.title.clone()),
                    _ => None,
                }
            }),
        }
    };
    // Use the original packet's decoded Telegram entities when available.
    let users = cmd.entities("users").ok()?;
    let chats = cmd.entities("chats").ok()?;
    let existing = label(&users, &chats);
    let name = if let Some(name) = existing.filter(|name| !name.trim().is_empty()) {
        name
    } else if peer.kind() == PeerKind::Chat {
        let page = cmd
            .rpc(&f::messages::GetChats { id: vec![bare] })
            .await
            .ok()?;
        let rows = match page {
            e::messages::Chats::Chats(c) => c.chats,
            e::messages::Chats::Slice(c) => c.chats,
        };
        label(&[], &rows)?
    } else {
        let e::messages::PeerDialogs::Dialogs(rows) = cmd
            .rpc(&f::messages::GetPeerDialogs {
                peers: vec![t::InputDialogPeer {
                    peer: peer.to_ambient_ref().into(),
                }
                .into()],
            })
            .await
            .ok()?;
        label(&rows.users, &rows.chats)?
    };
    // Membership rows remain single-line literal text even for unusual names.
    // Drop display-control and bidi-override characters, and cap output size.
    let safe: String = name.chars().filter(|c| {
        !c.is_control() && !matches!(*c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }).take(96).collect();
    let safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    (!safe.is_empty()).then_some(safe)
}
