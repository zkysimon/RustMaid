//! Send a bounded snapshot supplied by the package manager. No filesystem paths
//! or destination IDs are accepted from a legacy caller.
use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::{Event, FormattedText, TextStyle};

use crate::{Command, Host};

const PART: usize = 512 * 1024;
const LIMIT: usize = 16 * 1024 * 1024;

/// A Telegram filename is a package selector on every supported host.
pub fn package_document_stem(filename: &str) -> Option<&str> {
    let stem = filename
        .strip_suffix(".py")
        .or_else(|| filename.strip_suffix(".tar.gz"))?;
    (filename.len() <= 255 && !stem.starts_with('.') && is_package_component(stem)).then_some(stem)
}

/// Validate one portable component before using a distribution member on disk.
pub fn is_package_component(part: &str) -> bool {
    let device = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(n.as_bytes(), [b'0'..=b'9']) || matches!(n, "\u{b9}" | "\u{b2}" | "\u{b3}")
        });
    !part.is_empty()
        && part.len() <= 255
        && !part.ends_with('.')
        && part.trim() == part
        && !part.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        && !part.chars().any(char::is_control)
        && !part
            .as_bytes()
            .windows(2)
            .any(|s| s[0] == b'~' && s[1].is_ascii_digit())
        && !reserved
}

fn document(message: &t::Message, python_only: bool) -> Option<(&t::Document, &str)> {
    let e::MessageMedia::Document(media) = message.media.as_ref()? else {
        return None;
    };
    let e::Document::Document(doc) = media.document.as_ref()? else {
        return None;
    };
    let mut names = doc.attributes.iter().filter_map(|a| match a {
        e::DocumentAttribute::Filename(f) => Some(f.file_name.as_str()),
        _ => None,
    });
    let filename = names.next()?;
    package_document_stem(filename)?;
    (names.next().is_none() && (!python_only || filename.ends_with(".py")))
        .then_some((doc, filename))
}

/// Only a new, explicit text reply can authorize installing a standalone file.
/// A caption, edited command or synthetic reply ID may still select a verified
/// package, but must never authorize running arbitrary document bytes.
pub fn original_package_reply(event: &Event, host: &dyn Host) -> Result<bool> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let Some(owner) = cmd.self_id() else {
        return Ok(false);
    };
    Ok(event.kind == "message"
        && event.outgoing
        && event.sender_id == owner
        && cmd.original_message()?.is_some_and(|message| {
            message.edit_date.is_none()
                && crate::backup::check_owner_text(&message, owner, &event.text).is_ok()
        })
        && cmd.reply_id()?.is_some())
}

/// Read only the owner's message or its same-conversation reply.
pub async fn read_package_document(
    event: &Event,
    host: &dyn Host,
) -> Result<Option<(String, Vec<u8>)>> {
    read_document(event, host, false).await
}

pub async fn read_plugin_document(
    event: &Event,
    host: &dyn Host,
) -> Result<Option<(String, Vec<u8>)>> {
    Ok(read_document(event, host, true)
        .await?
        .and_then(|(name, bytes)| Some((name.strip_suffix(".py")?.to_owned(), bytes))))
}

async fn read_document(
    event: &Event,
    host: &dyn Host,
    python_only: bool,
) -> Result<Option<(String, Vec<u8>)>> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    ensure!(
        cmd.owner() && event.id > 0 && !cmd.has_subdialog()?,
        "plugin selection requires an owner message in an ordinary chat or forum"
    );
    let original = cmd.original_message()?;
    let reply_id = cmd.reply_id()?;
    if reply_id.is_none()
        && !original
            .as_ref()
            .is_some_and(|m| document(m, python_only).is_some())
    {
        return Ok(None);
    }
    let dialog = cmd.dialog(event.chat_id).await?;
    let reply = match reply_id {
        Some(id) => Some(cmd.reply(&dialog, id).await?),
        None => None,
    };
    let selected = reply
        .filter(|r| document(&r.message, python_only).is_some())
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
    let Some((doc, name)) = document(&selected.message, python_only) else {
        return Ok(None);
    };
    ensure!(
        (1..=LIMIT as i64).contains(&doc.size) && doc.dc_id > 0,
        "expected a plugin document up to 16 MiB"
    );
    cmd.check_forward(&selected)?;
    cmd.check_media_source(&dialog, &selected).await?;
    let bytes = download_document(&cmd, doc).await?;
    Ok(Some((name.to_owned(), bytes)))
}

async fn download_document(cmd: &Command<'_>, doc: &t::Document) -> Result<Vec<u8>> {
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
    Ok(bytes)
}

/// A backup is an owner-selected document, never a path supplied to the worker.
pub async fn read_backup_document(
    event: &Event,
    host: &dyn Host,
    filename: &str,
) -> Result<Vec<u8>> {
    let cmd = Command {
        event,
        host,
        lang: Default::default(),
    };
    let owner = cmd.self_id().context("missing account")?;
    ensure!(
        cmd.owner() && crate::original_saved_text(event, owner),
        "reply in Saved Messages"
    );
    let id = cmd.reply_id()?.context("reply to the backup document")?;
    ensure!(i64::from(id) < event.id, "invalid backup selection");
    let reply = cmd.reply(&cmd.self_dialog().await?, id).await?;
    ensure!(
        pagermaid_model::direct_saved_message(&reply.message, owner),
        "select a backup uploaded directly by this account"
    );
    cmd.check_forward(&reply)?;
    let (doc, name) = document(&reply.message, false).context("missing backup file")?;
    ensure!(
        name == filename && (1..=LIMIT as i64).contains(&doc.size) && doc.dc_id > 0,
        "invalid backup document"
    );
    download_document(&cmd, doc).await
}

pub async fn send_backup_document(
    event: &Event,
    host: &dyn Host,
    filename: &str,
    bytes: &[u8],
) -> Result<()> {
    ensure!(
        crate::original_saved_text(event, event.sender_id),
        "backup export requires Saved Messages"
    );
    let document = prepare_document(
        event,
        host,
        filename,
        "application/gzip",
        bytes,
        "",
        "backup",
    )
    .await?;
    // Keep the command as the local receipt, even if the subsequent upload fails.
    document.cmd.rpc(&document.request).await?;
    Ok(())
}

pub async fn send_plugin_document(
    event: &Event,
    host: &dyn Host,
    name: &str,
    bytes: &[u8],
    caption: &str,
) -> Result<()> {
    send_package_document(event, host, &format!("{name}.py"), bytes, caption).await
}

pub async fn send_package_document(
    event: &Event,
    host: &dyn Host,
    filename: &str,
    bytes: &[u8],
    caption: &str,
) -> Result<()> {
    send_package(event, host, filename, bytes, caption.into()).await
}

/// Share a package with the apt heading and the literal attachment filename.
pub async fn send_titled_package_document(
    event: &Event,
    host: &dyn Host,
    filename: &str,
    bytes: &[u8],
    title: &str,
) -> Result<()> {
    let mut caption = FormattedText::new();
    caption.styled(TextStyle::Bold, title);
    caption.push("\n\n");
    caption.styled(TextStyle::Code, filename);
    send_package(event, host, filename, bytes, caption).await
}

async fn send_package(
    event: &Event,
    host: &dyn Host,
    filename: &str,
    bytes: &[u8],
    caption: FormattedText,
) -> Result<()> {
    let stem =
        package_document_stem(filename).context("expected a .py or .tar.gz package filename")?;
    // Preserve the historical Telegram deduplication key for .py uploads.
    let (mime, purpose) = if filename.ends_with(".py") {
        ("text/x-python", format!("apt.upload:{stem}"))
    } else {
        ("application/gzip", format!("apt.upload.archive:{stem}"))
    };
    send_document(event, host, filename, mime, bytes, caption, &purpose).await
}

pub(super) async fn send_document(
    event: &Event,
    host: &dyn Host,
    name: &str,
    mime: &str,
    bytes: &[u8],
    caption: impl Into<FormattedText>,
    purpose: &str,
) -> Result<()> {
    prepare_document(event, host, name, mime, bytes, caption, purpose)
        .await?
        .finish()
        .await
}

// The upload is safe to perform before the transient progress edit finishes.
// Only finish() can publish the document or delete its triggering command.
pub(super) struct PreparedDocument<'a> {
    cmd: Command<'a>,
    dialog: crate::peer::Dialog,
    request: f::messages::SendMedia,
}

pub(super) async fn prepare_document<'a>(
    event: &'a Event,
    host: &'a dyn Host,
    name: &str,
    mime: &str,
    bytes: &[u8],
    caption: impl Into<FormattedText>,
    purpose: &str,
) -> Result<PreparedDocument<'a>> {
    let cmd = Command {
        event,
        host,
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
    let caption: FormattedText = caption.into();
    let entities = caption.tl_entities()?;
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
    let request = f::messages::SendMedia {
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
        message: caption.as_str().to_owned(),
        random_id: cmd.send_id(purpose, dialog.id, 0),
        reply_markup: None,
        entities: (!entities.is_empty()).then_some(entities),
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
    };
    Ok(PreparedDocument {
        cmd,
        dialog,
        request,
    })
}

impl PreparedDocument<'_> {
    pub(super) async fn finish(self) -> Result<()> {
        self.cmd.rpc(&self.request).await?;
        // Historical safe_delete suppresses an error after the document was delivered.
        let _ = self
            .cmd
            .delete_ids(&self.dialog, &[self.cmd.command_id()?])
            .await;
        Ok(())
    }
}
