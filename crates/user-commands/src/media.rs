use anyhow::{ensure, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::Action;

use crate::{
    peer::{chat_matches, chat_protected, Dialog, Reply},
    profile_error, translated_error, Command,
};

const PART_SIZE: usize = 512 * 1024;
const SMALL_FILE: usize = 10 * 1024 * 1024;

struct Image {
    location: e::InputFileLocation,
    dc: i32,
    size: usize,
    name: String,
}

fn image(reply: &Reply) -> Result<Image> {
    let unsupported = || profile_error("pfp_e_notp", "Reply to a static photo or image document.");
    let (location, dc, size, name) = match &reply.message.media {
        Some(e::MessageMedia::Photo(media)) => {
            let Some(e::Photo::Photo(photo)) = &media.photo else {
                return Err(unsupported());
            };
            let (kind, size) = photo
                .sizes
                .iter()
                .filter_map(|s| match s {
                    e::PhotoSize::Size(s) => Some((&s.r#type, s.size)),
                    e::PhotoSize::Progressive(s) => Some((&s.r#type, *s.sizes.last()?)),
                    _ => None,
                })
                .filter(|(_, size)| *size > 0)
                .max_by_key(|(_, size)| *size)
                .ok_or_else(unsupported)?;
            (
                t::InputPhotoFileLocation {
                    id: photo.id,
                    access_hash: photo.access_hash,
                    file_reference: photo.file_reference.clone(),
                    thumb_size: kind.clone(),
                }
                .into(),
                photo.dc_id,
                i64::from(size),
                "profile.jpg".to_owned(),
            )
        }
        Some(e::MessageMedia::Document(media)) => {
            let Some(e::Document::Document(doc)) = &media.document else {
                return Err(unsupported());
            };
            let mime = doc.mime_type.to_ascii_lowercase();
            let ext = mime
                .strip_prefix("image/")
                .filter(|s| !s.is_empty())
                .ok_or_else(unsupported)?;
            let ext = match ext {
                "jpeg" => "jpg",
                s if s.bytes().all(|b| b.is_ascii_alphanumeric()) => s,
                _ => "img",
            };
            let name = format!("profile.{ext}");
            (
                t::InputDocumentFileLocation {
                    id: doc.id,
                    access_hash: doc.access_hash,
                    file_reference: doc.file_reference.clone(),
                    thumb_size: String::new(),
                }
                .into(),
                doc.dc_id,
                doc.size,
                name,
            )
        }
        _ => return Err(unsupported()),
    };
    let size = usize::try_from(size)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(unsupported)?;
    ensure!(dc > 0, "missing Telegram media datacenter");
    Ok(Image {
        location,
        dc,
        size,
        name,
    })
}

impl Command<'_> {
    // ForwardMessages enforces Telegram's chat-level protections itself. A
    // download/re-upload has to check those protections before fetching bytes.
    pub(super) async fn check_media_source(&self, dialog: &Dialog, reply: &Reply) -> Result<()> {
        let protected = if let Some(user) = dialog.user() {
            let e::users::UserFull::Full(r) = self.rpc(&f::users::GetFullUser { id: user }).await?;
            let e::UserFull::Full(full) = r.full_user;
            ensure!(
                full.id == dialog.id,
                "Telegram returned the wrong image source"
            );
            full.noforwards_my_enabled || full.noforwards_peer_enabled
        } else if let Some(c) = reply
            .chats
            .iter()
            .find(|c| chat_matches(c, dialog.id) && !matches!(c, e::Chat::Channel(ch) if ch.min))
        {
            chat_protected(c)
        } else {
            let chat = self.chat(dialog).await?;
            matches!(&chat, e::Chat::Channel(c) if c.min) || chat_protected(&chat)
        };
        if protected {
            return Err(translated_error(
                "re_forbidden",
                "This chat protects its content.",
            ));
        }
        Ok(())
    }

    pub(super) async fn set_photo(&self, args: &str) -> Result<Vec<Action>> {
        if !args.trim().is_empty() {
            return Err(profile_error(
                "arg_error",
                "Use pfp as a reply to an image.",
            ));
        }
        let id = self
            .reply_id()?
            .ok_or_else(|| profile_error("pfp_e_notp", "Reply to a photo or image document."))?;
        let dialog = self.dialog(self.event.chat_id).await?;
        let reply = self.reply(&dialog, id).await?;
        self.check_forward(&reply)?;
        let image = image(&reply)?;
        self.check_media_source(&dialog, &reply).await?;
        if !self
            .begin_mutation(
                &dialog,
                self.lang.text("pfp_process", "Updating the profile photo…"),
            )
            .await?
        {
            return Ok(vec![]);
        }
        let file_id = rand::random();
        let mut checksum = md5::Context::new();
        let parts = i32::try_from(image.size.div_ceil(PART_SIZE))?;
        let big = image.size > SMALL_FILE;
        for part in 0..parts {
            let offset = part as usize * PART_SIZE;
            let result = self
                .rpc_dc(
                    &f::upload::GetFile {
                        precise: false,
                        cdn_supported: false,
                        location: image.location.clone(),
                        offset: offset as i64,
                        limit: PART_SIZE as i32,
                    },
                    Some(image.dc),
                )
                .await?;
            let e::upload::File::File(data) = result else {
                return Err(translated_error(
                    "pfp_unavailable",
                    "The image is unavailable through the managed media connection.",
                ));
            };
            ensure!(
                data.bytes.len() == PART_SIZE.min(image.size - offset),
                "incomplete image download"
            );
            let stored = if big {
                self.rpc(&f::upload::SaveBigFilePart {
                    file_id,
                    file_part: part,
                    file_total_parts: parts,
                    bytes: data.bytes,
                })
                .await?
            } else {
                checksum.consume(&data.bytes);
                self.rpc(&f::upload::SaveFilePart {
                    file_id,
                    file_part: part,
                    bytes: data.bytes,
                })
                .await?
            };
            ensure!(stored, "Telegram rejected a profile photo part");
        }
        let file: e::InputFile = if big {
            t::InputFileBig {
                id: file_id,
                parts,
                name: image.name,
            }
            .into()
        } else {
            t::InputFile {
                id: file_id,
                parts,
                name: image.name,
                md5_checksum: format!("{:x}", checksum.finalize()),
            }
            .into()
        };
        self.rpc(&f::photos::UploadProfilePhoto {
            fallback: false,
            bot: None,
            file: Some(file),
            video: None,
            video_start_ts: None,
            video_emoji_markup: None,
        })
        .await?;
        Ok(self.response(self.lang.text("pfp_set", "Profile photo updated.")))
    }
}
