use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, types as t};
use pagermaid_model::{direct_saved_message, Event};

use crate::{
    peer::{marked, Dialog},
    Command, Host,
};

pub(super) fn check_owner_text(m: &t::Message, owner: i64, text: &str) -> Result<()> {
    ensure!(m.message == text, "command text differs from the original");
    ensure!(!m.post, "channel post");
    ensure!(
        !m.from_scheduled && !m.offline,
        "scheduled or automatic message"
    );
    ensure!(m.fwd_from.is_none(), "forwarded message");
    ensure!(
        m.via_bot_id.is_none()
            && m.via_business_bot_id.is_none()
            && m.guestchat_via_from.is_none()
            && m.quick_reply_shortcut_id.is_none(),
        "delegated message or quick reply"
    );
    ensure!(
        matches!(m.media, None | Some(e::MessageMedia::Empty)),
        "expected plain text without an attachment"
    );
    let saved = direct_saved_message(m, owner);
    ensure!(m.saved_peer_id.is_none() || saved, "foreign saved dialog");
    ensure!(m.out || saved, "message is not outgoing");
    ensure!(
        match &m.from_id {
            Some(peer) => marked(peer) == Some(owner),
            None => matches!(m.peer_id, e::Peer::User(_)),
        },
        "sender does not match the account owner"
    );
    Ok(())
}

fn saved_message(event: &Event, owner: i64) -> Option<t::Message> {
    if event.kind != "message" || event.chat_id != owner || event.topic_id.is_some() {
        return None;
    }
    let encoded = event.raw.as_ref()?.get("tl")?.as_str()?;
    let e::Update::NewMessage(update) = crate::rpc::decode(encoded).ok()? else {
        return None;
    };
    let e::Message::Message(m) = update.message else {
        return None;
    };
    (i64::from(m.id) == event.id
        && matches!(&m.peer_id, e::Peer::User(user) if user.user_id == owner)
        && m.edit_date.is_none())
    .then_some(m)
}

/// Verify the original owner text before selecting the account-bound transport.
pub fn original_saved_text(event: &Event, owner: i64) -> bool {
    saved_message(event, owner).is_some_and(|m| check_owner_text(&m, owner, &event.text).is_ok())
}

/// Telegram can attach a pending or empty WebPage even without a visible preview.
/// Only the original message text supplies code, never the preview URL or an attachment caption.
pub fn original_saved_execution(event: &Event, owner: i64) -> bool {
    saved_message(event, owner).is_some_and(|m| {
        direct_saved_message(&m, owner)
            && m.message == event.text
            && matches!(
                m.media,
                None | Some(e::MessageMedia::Empty | e::MessageMedia::WebPage(_))
            )
    })
}

/// Check both the parent-held update and its current message. An old update
/// cannot re-run a command already edited to a receipt.
async fn confirm_owner_command(cmd: &Command<'_>) -> Result<(i64, Dialog)> {
    let event = cmd.event;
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
    check_owner_text(&original, owner, &event.text).context("invalid original owner command")?;
    let dialog = cmd.dialog(event.chat_id).await?;
    let current = cmd.reply(&dialog, cmd.command_id()?).await?.message;
    check_owner_text(&current, owner, &event.text).context("invalid re-read owner command")?;
    ensure!(
        current.reply_to == original.reply_to,
        "command reply target changed"
    );
    Ok((owner, dialog))
}

/// The account owner can update from any conversation where the same message
/// can be verified. There is no backup destination or receipt to select.
pub async fn confirm_update_command(event: &Event, host: &dyn Host) -> Result<()> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    confirm_owner_command(&cmd).await?;
    Ok(())
}

/// Select a private backup document when the reply is not the local receipt.
pub fn backup_file_reply(event: &Event, host: &dyn Host, local_id: Option<i64>) -> Result<bool> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    Ok(original_saved_text(event, event.sender_id)
        && cmd
            .reply_id()?
            .is_some_and(|id| Some(i64::from(id)) != local_id))
}

/// A recovery reply must still select the owner's exact receipt.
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
    ensure!(
        !cmd.has_subdialog()?,
        "backup command belongs to a subdialog"
    );
    let (owner, dialog) = confirm_owner_command(&cmd).await?;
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
            .is_ok_and(|target| check_owner_text(&target.message, owner, text).is_ok()));
    }
    Ok(true)
}
