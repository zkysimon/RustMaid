use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, types as t};
use pagermaid_model::{direct_saved_message, Event};

use crate::{peer::marked, Command, Host};

pub(super) fn ordinary_owner_text(m: &t::Message, owner: i64, text: &str) -> bool {
    (m.out || direct_saved_message(m, owner))
        && m.message == text
        && !m.post
        && !m.from_scheduled
        && !m.offline
        && m.saved_peer_id.is_none()
        && m.fwd_from.is_none()
        && m.via_bot_id.is_none()
        && m.via_business_bot_id.is_none()
        && m.guestchat_via_from.is_none()
        && m.quick_reply_shortcut_id.is_none()
        && m.media.is_none()
        && match &m.from_id {
            Some(peer) => marked(peer) == Some(owner),
            None => matches!(m.peer_id, e::Peer::User(_)),
        }
}

/// Verify the origin of a diagnostic without fetching anything. The parent supplies
/// the owner already checked against the pinned event and the account-bound transport.
pub fn original_saved_text(event: &Event, owner: i64) -> bool {
    if event.kind != "message" || event.chat_id != owner || event.topic_id.is_some() {
        return false;
    }
    let Some(encoded) = event.raw.as_ref().and_then(|raw| raw["tl"].as_str()) else {
        return false;
    };
    let Ok(e::Update::NewMessage(update)) = crate::rpc::decode(encoded) else {
        return false;
    };
    matches!(update.message, e::Message::Message(m)
        if i64::from(m.id) == event.id
            && matches!(&m.peer_id, e::Peer::User(user) if user.user_id == owner)
            && m.edit_date.is_none()
            && ordinary_owner_text(&m, owner, &event.text))
}

/// Confirm a new command against its parent-held Telegram update and its current
/// message. An old update after a restart cannot re-run a command already edited
/// to a receipt. A recovery reply must still be the owner's exact receipt.
pub async fn confirm_backup_command(
    event: &Event,
    host: &dyn Host,
    receipt: Option<(i64, &str)>,
) -> Result<bool> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let owner = cmd.self_id().context("missing Telegram account identity")?;
    ensure!(
        event.kind == "message"
            && event.outgoing
            && event.sender_id == owner
            && pagermaid_services::accepts_builtin_event(event),
        "expected a new owner command"
    );
    let original = cmd
        .original_message()?
        .context("missing original Telegram message")?;
    ensure!(
        ordinary_owner_text(&original, owner, &event.text) && !cmd.has_subdialog()?,
        "expected an ordinary owner command"
    );
    let dialog = cmd.dialog(event.chat_id).await?;
    let current = cmd.reply(&dialog, cmd.command_id()?).await?.message;
    ensure!(
        ordinary_owner_text(&current, owner, &event.text) && current.reply_to == original.reply_to,
        "the original owner command changed or expired"
    );
    if let Some((id, text)) = receipt {
        let Ok(Some(selected)) = cmd.reply_id() else {
            return Ok(false);
        };
        if i64::from(selected) != id || id >= event.id {
            return Ok(false);
        }
        return Ok(cmd
            .reply(&dialog, selected)
            .await
            .is_ok_and(|target| ordinary_owner_text(&target.message, owner, text)));
    }
    Ok(true)
}
