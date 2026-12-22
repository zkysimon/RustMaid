//! Send a bounded snapshot supplied by the package manager. No filesystem paths
//! or destination IDs are accepted from a legacy caller.
use anyhow::{ensure, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::Event;

use crate::{Command, Host};

const PART: usize = 512 * 1024;
const LIMIT: usize = 16 * 1024 * 1024;

fn document(message: &t::Message) -> Option<(&t::Document, &str)> {
    let e::MessageMedia::Document(media) = message.media.as_ref()? else {
        return None;
    };
    let e::Document::Document(doc) = media.document.as_ref()? else {
        return None;
    };
    let name = doc.attributes.iter().find_map(|a| match a {
        e::DocumentAttribute::Filename(f) => f.file_name.strip_suffix(".py"),
        _ => None,
    })?;
    (!name.is_empty() && !name.contains(['/', '\\', ':'])).then_some((doc, name))
}

/// Read only the owner's message or its same-conversation reply. The parent uses
/// these bounded bytes solely to compare against a configured catalog artifact.
pub async fn read_plugin_document(
    event: &Event,
    host: &dyn Host,
) -> Result<Option<(String, Vec<u8>)>> {
    let cmd = Command {
        event,
        host,
        modify: false,
        lang: Default::default(),
    };
    ensure!(
        cmd.owner() && !cmd.has_subdialog()?,
        "plugin selection requires an owner message in an ordinary chat or forum"
    );
    let original = cmd.original_message()?;
    let reply_id = cmd.reply_id()?;
    if reply_id.is_none() && !original.as_ref().is_some_and(|m| document(m).is_some()) {
        return Ok(None);
    }
    let dialog = cmd.dialog(event.chat_id).await?;
    let reply = match reply_id {
        Some(id) => Some(cmd.reply(&dialog, id).await?),
        None => None,
    };
    let selected = reply
        .filter(|r| document(&r.message).is_some())
        .or_else(|| {
            original.map(|message| crate::peer::Reply {
                message,
                users: vec![],
                chats: vec![],
            })
        });
    let Some(selected) = selected else {
        return Ok(None);
    };
    let Some((doc, name)) = document(&selected.message) else {
        return Ok(None);
    };
    ensure!(
        (1..=LIMIT as i64).contains(&doc.size) && doc.dc_id > 0,
        "expected a plugin document up to 16 MiB"
    );
    cmd.check_forward(&selected)?;
    cmd.check_media_source(&dialog, &selected).await?;
    let location: e::InputFileLocation = t::InputDocumentFileLocation {
        id: doc.id,
        access_hash: doc.access_hash,
        file_reference: doc.file_reference.clone(),
        thumb_size: String::new(),
    }
    .into();
    let size = doc.size as usize;
    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        let chunk = cmd
            .rpc_dc(
                &f::upload::GetFile {
                    precise: false,
                    cdn_supported: false,
                    location: location.clone(),
                    offset: bytes.len() as i64,
                    limit: PART as i32,
                },
                Some(doc.dc_id),
            )
            .await?;
        let e::upload::File::File(data) = chunk else {
            anyhow::bail!(
                "the plugin document is unavailable through the managed media connection"
            );
        };
        ensure!(
            data.bytes.len() == PART.min(size - bytes.len()),
            "incomplete plugin document"
        );
        bytes.extend(data.bytes);
    }
    Ok(Some((name.to_owned(), bytes)))
}

pub async fn send_plugin_document(
    event: &Event,
    host: &dyn Host,
    name: &str,
    bytes: &[u8],
    caption: &str,
) -> Result<()> {
    let filename = format!("{name}.py");
    let purpose = format!("apt.upload:{name}");
    send_document(
        event,
        host,
        &filename,
        "text/x-python",
        bytes,
        caption,
        &purpose,
    )
    .await
}

pub(super) async fn send_document(
    event: &Event,
    host: &dyn Host,
    name: &str,
    mime: &str,
    bytes: &[u8],
    caption: &str,
    purpose: &str,
) -> Result<()> {
    let cmd = Command {
        event,
        host,
        modify: false,
        lang: Default::default(),
    };
    ensure!(
        cmd.owner() && event.id > 0 && !cmd.has_subdialog()?,
        "document upload requires an owner message in an ordinary chat or forum"
    );
    ensure!(
        (1..=LIMIT).contains(&bytes.len()),
        "expected a nonempty document of up to 16 MiB"
    );
    let dialog = cmd.dialog(event.chat_id).await?;
    let reply_to = cmd.destination_reply(dialog.id, cmd.reply_id()?)?;
    let id = rand::random();
    let big = bytes.len() > 10 * 1024 * 1024;
    let parts = bytes.len().div_ceil(PART) as i32;
    for (i, part) in bytes.chunks(PART).enumerate() {
        let accepted = if big {
            cmd.rpc(&f::upload::SaveBigFilePart {
                file_id: id,
                file_part: i as i32,
                file_total_parts: parts,
                bytes: part.to_vec(),
            })
            .await?
        } else {
            cmd.rpc(&f::upload::SaveFilePart {
                file_id: id,
                file_part: i as i32,
                bytes: part.to_vec(),
            })
            .await?
        };
        ensure!(accepted, "Telegram rejected document part {i}");
    }
    let filename = name.to_owned();
    let file: e::InputFile = if big {
        t::InputFileBig {
            id,
            parts,
            name: filename.clone(),
        }
        .into()
    } else {
        t::InputFile {
            id,
            parts,
            name: filename.clone(),
            md5_checksum: format!("{:x}", md5::compute(bytes)),
        }
        .into()
    };
    let document = t::InputMediaUploadedDocument {
        nosound_video: false,
        force_file: true,
        spoiler: false,
        file,
        thumb: None,
        mime_type: mime.to_owned(),
        attributes: vec![t::DocumentAttributeFilename {
            file_name: filename,
        }
        .into()],
        stickers: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    };
    cmd.rpc(&f::messages::SendMedia {
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer: dialog.input.clone(),
        reply_to,
        media: document.into(),
        message: caption.to_owned(),
        random_id: cmd.send_id(purpose, dialog.id, 0),
        reply_markup: None,
        entities: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
    })
    .await?;
    // Historical safe_delete suppresses an error after the document was delivered.
    let _ = cmd.delete_ids(&dialog, &[cmd.command_id()?]).await;
    Ok(())
}
