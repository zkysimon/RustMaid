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
