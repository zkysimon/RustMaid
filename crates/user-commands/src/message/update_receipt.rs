//! Verify and complete one local, account-bound application-update receipt.
use anyhow::{ensure, Result};
use grammers_tl_types::{functions as f, types as t};
use pagermaid_model::Event;
use pagermaid_services::update_receipt::UpdateReceipt;

use crate::{backup::check_owner_text, peer::Dialog, Command, Host};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateDisposition {
    /// The exact final text is already present or the edit was acknowledged.
    Delivered,
    /// The verified owner's message changed. Leave it untouched.
    Superseded,
}

async fn current(cmd: &Command<'_>, owner: i64) -> Result<(Dialog, t::Message)> {
    ensure!(
        owner > 0
            && cmd.self_id() == Some(owner)
            && cmd.event.chat_id != 0
            && cmd.event.sender_id == owner
            && cmd.event.outgoing,
        "invalid update receipt owner or conversation"
    );
    let dialog = cmd.dialog(cmd.event.chat_id).await?;
    // reply() matches exact Telegram ID, marked peer and forum topic, and
    // refuses Saved Messages subdialogs. Verify the returned owner's plain
    // text without assuming that it is still our notice.
    let message = cmd.reply(&dialog, cmd.command_id()?).await?.message;
    check_owner_text(&message, owner, &message.message)?;
    ensure!(
        cmd.author(&message) == Some(owner),
        "update message sender changed"
    );
    Ok((dialog, message))
}

/// Re-read the accepted placeholder immediately before scheduling the restart.
/// Never issue a second "updating" edit or accept changed user text.
pub async fn verify_update_notice(
    owner: i64,
    event: &Event,
    notice: &str,
    host: &dyn Host,
) -> Result<()> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let (_, message) = current(&cmd, owner).await?;
    ensure!(
        !notice.trim().is_empty() && message.message == notice,
        "update notice is no longer present"
    );
    Ok(())
}

/// Complete only a freshly verified owner/message/conversation. Unknown read
/// or edit failures leave the durable receipt pending for a retry.
pub async fn complete_update_receipt(
    owner: i64,
    row: &UpdateReceipt,
    running_commit: &str,
    host: &dyn Host,
    is_not_modified: fn(&anyhow::Error) -> bool,
) -> Result<UpdateDisposition> {
    row.validate()?;
    ensure!(
        row.owner == owner,
        "update receipt belongs to another account"
    );
    ensure!(
        running_commit.len() == 40 && running_commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "missing confirmed running commit"
    );
    let event = Event {
        id: row.message_id.into(),
        chat_id: row.chat_id,
        sender_id: owner,
        text: String::new(),
        outgoing: true,
        kind: "message".into(),
        topic_id: row.topic_id.map(i64::from),
        raw: Some(serde_json::json!({"self_id":owner})),
    };
    let cmd = Command {
        event: &event,
        host,
        lang: Default::default(),
    };
    let (dialog, message) = current(&cmd, owner).await?;
    let final_text = row.final_text(running_commit);
    if message.message == final_text {
        return Ok(UpdateDisposition::Delivered);
    }
    if message.message != row.notice {
        return Ok(UpdateDisposition::Superseded);
    }
    let edit = f::messages::EditMessage {
        no_webpage: true,
        invert_media: false,
        peer: dialog.input,
        id: row.message_id,
        message: Some(final_text.to_owned()),
        media: None,
        reply_markup: None,
        entities: Some(vec![]),
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    };
    match cmd.rpc(&edit).await {
        Ok(_) => Ok(UpdateDisposition::Delivered),
        Err(error) if is_not_modified(&error) => Ok(UpdateDisposition::Delivered),
        Err(error) => Err(error),
    }
}
