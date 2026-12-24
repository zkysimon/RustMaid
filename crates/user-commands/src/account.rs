use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::{Action, FormattedText, TextStyle};

use crate::{
    invalid,
    peer::{chat_matches, marked, Dialog},
    profile_error, Command,
};

fn profile_field(out: &mut FormattedText, label: &str, value: &str, style: Option<TextStyle>) {
    out.push("\n");
    out.styled(TextStyle::Bold, &format!("{label}:"));
    out.push(" ");
    if let Some(style) = style {
        out.styled(style, value);
    } else {
        out.push(value);
    }
}

impl Command<'_> {
    pub(super) async fn update_profile(&self, field: &str, args: &str) -> Result<Vec<Action>> {
        let (result, message) = match field {
            "username" => {
                let mut words = args.split_whitespace();
                let requested = words.next().unwrap_or("");
                let username = requested.strip_prefix('@').unwrap_or(requested);
                if words.next().is_some() || (!requested.is_empty() && username.is_empty()) {
                    return Err(profile_error("arg_error", "Usage: username [username]"));
                }
                let result = self
                    .rpc(&f::account::UpdateUsername {
                        username: username.to_owned(),
                    })
                    .await?;
                (
                    result,
                    if username.is_empty() {
                        "Username cleared."
                    } else {
                        "Username updated."
                    },
                )
            }
            "name" => {
                let mut words = args.split_whitespace();
                let first = words.next().ok_or_else(|| {
                    profile_error("arg_error", "Usage: name <first name> [last name]")
                })?;
                let last = words.next().unwrap_or(" ");
                if words.next().is_some() {
                    return Err(profile_error(
                        "arg_error",
                        "Usage: name <first name> [last name]",
                    ));
                }
                let result = self
                    .rpc(&f::account::UpdateProfile {
                        first_name: Some(first.to_owned()),
                        last_name: Some(last.to_owned()),
                        about: None,
                    })
                    .await?;
                (result, "Name updated.")
            }
            "bio" => {
                let result = self
                    .rpc(&f::account::UpdateProfile {
                        first_name: None,
                        last_name: None,
                        about: Some(args.to_owned()),
                    })
                    .await?;
                (
                    result,
                    if args.is_empty() {
                        "Biography cleared."
                    } else {
                        "Biography updated."
                    },
                )
            }
            _ => unreachable!(),
        };
        ensure!(
            matches!(result, e::User::User(u) if self.self_id().is_none_or(|owner| owner == u.id)),
            "Telegram omitted the updated profile"
        );
        let success = match field {
            "username" if args.trim().is_empty() => "username_cancel",
            "username" => "username_set",
            "name" => "name_set",
            "bio" if args.is_empty() => "bio_cancel",
            "bio" => "bio_set",
            _ => unreachable!(),
        };
        tracing::info!(field, "Updated account profile");
        Ok(self.response(self.lang.text(success, message)))
    }

    fn removed_photos(&self, count: usize) -> Vec<Action> {
        let noun = if count == 1 {
            "profile photo."
        } else {
            "profile photos."
        };
        let mut text = FormattedText::new();
        text.styled(
            TextStyle::Code,
            &format!(
                "{} {count} {}",
                self.lang.text("rmpfp_p", "Removed"),
                self.lang.text("rmpfp_l", noun)
            ),
        );
        vec![self.event.formatted_response(text)]
    }

    pub(super) async fn remove_photos(&self, args: &str) -> Result<Vec<Action>> {
        let limit = match args.trim() {
            "" => Some(1),
            "all" => None,
            word => Some(
                word.parse::<i32>()
                    .ok()
                    .filter(|n| (0..=1000).contains(n))
                    .ok_or_else(|| profile_error("arg_error", "Usage: rmpfp [0..1000 | all]"))?,
            ),
        };
        if limit == Some(0) {
            return Ok(self.removed_photos(0));
        }
        // Telegram chooses one page for the legacy "all" selection (limit 0).
        let page = self
            .rpc(&f::photos::GetUserPhotos {
                user_id: e::InputUser::UserSelf,
                offset: 0,
                max_id: 0,
                limit: limit.unwrap_or(0),
            })
            .await?;
        let photos = match page {
            e::photos::Photos::Photos(p) => p.photos,
            e::photos::Photos::Slice(p) => p.photos,
        };
        let mut seen = HashSet::new();
        let photos: Vec<_> = photos
            .into_iter()
            .take(limit.map_or(usize::MAX, |n| n as usize))
            .filter_map(|p| match p {
                e::Photo::Photo(p) if seen.insert(p.id) => {
                    Some(e::InputPhoto::from(t::InputPhoto {
                        id: p.id,
                        access_hash: p.access_hash,
                        file_reference: p.file_reference,
                    }))
                }
                _ => None,
            })
            .collect();
        if !photos.is_empty()
            && !self
                .begin_mutation(
                    &self.dialog(self.event.chat_id).await?,
                    self.lang
                        .text("rmpfp_process", "Removing the selected profile photos…"),
                )
                .await?
        {
            return Ok(vec![]);
        }
        let mut removed = 0;
        for batch in photos.chunks(100) {
            let deleted = self
                .rpc(&f::photos::DeletePhotos { id: batch.to_vec() })
                .await?;
            let confirmed: HashSet<_> = deleted.into_iter().collect();
            removed += batch
                .iter()
                .filter(|p| matches!(p, e::InputPhoto::Photo(p) if confirmed.contains(&p.id)))
                .count();
        }
        Ok(self.removed_photos(removed))
    }

    async fn account_target(&self, args: &str, profile: bool) -> Result<Dialog> {
        let mut words = args.split_whitespace();
        let word = words.next();
        if words.next().is_some() {
            return Err(profile_error(
                "arg_error",
                "Specify one username, ID or replied-to sender.",
            ));
        }
        if let Some(id) = self.reply_id()? {
            let dialog = self.dialog(self.event.chat_id).await?;
            let reply = self.reply(&dialog, id).await?;
            // A forwarded message names its original source explicitly. Respect
            // Telegram's hidden-source choice; never guess from a display name.
            let sender = if profile {
                if let Some(e::MessageFwdHeader::Header(forward)) = &reply.message.fwd_from {
                    self.check_forward(&reply)?;
                    self.check_media_source(&dialog, &reply).await?;
                    forward.from_id.as_ref().and_then(marked).ok_or_else(|| {
                        profile_error("profile_e_hidden", "The original sender is hidden.")
                    })?
                } else {
                    self.author(&reply.message)
                        .ok_or_else(|| profile_error("profile_e_no", "Unknown message sender."))?
                }
            } else {
                self.author(&reply.message)
                    .ok_or_else(|| profile_error("profile_e_no", "Unknown message sender."))?
            };
            self.reply_peer(&dialog, &reply, sender)
        } else if let Some(id) = self.mentioned_user()? {
            self.dialog(id).await
        } else if let Some(word) = word {
            self.target(word).await
        } else if profile {
            self.self_dialog().await
        } else if self.event.chat_id > 0 {
            self.dialog(self.event.chat_id).await
        } else {
            Err(profile_error(
                "arg_error",
                "Specify a user or reply to their message.",
            ))
        }
    }

    pub(super) async fn block(&self, blocked: bool, args: &str) -> Result<Vec<Action>> {
        let target = self.account_target(args, false).await?;
        if target.user().is_none()
            || target.input == e::InputPeer::PeerSelf
            || Some(target.id) == self.self_id()
        {
            return Err(profile_error("arg_error", "Select another Telegram user."));
        }
        let result = if blocked {
            self.rpc(&f::contacts::Block {
                my_stories_from: false,
                id: target.input,
            })
            .await?
        } else {
            self.rpc(&f::contacts::Unblock {
                my_stories_from: false,
                id: target.input,
            })
            .await?
        };
        let id = target.id.to_string();
        let mut text = FormattedText::new();
        if !result {
            if !self.lang.is_configured() {
                return Err(invalid("Telegram did not change the block setting."));
            }
            let key = if blocked {
                "block_exist"
            } else {
                "unblock_exist"
            };
            text.styled(TextStyle::Code, &id);
            text.push(" ");
            text.push(self.lang.text(key, "block setting unchanged."));
        } else {
            let (key, fallback) = if blocked {
                ("block_success", "Blocked user")
            } else {
                ("unblock_success", "Unblocked user")
            };
            text.push(self.lang.text(key, fallback));
            text.push(" ");
            text.styled(TextStyle::Code, &id);
            if !self.lang.is_configured() {
                text.push(".");
            }
        }
        Ok(vec![self.event.formatted_response(text)])
    }

    fn yes_no(&self, value: bool) -> &str {
        if value {
            self.lang.text("profile_yes", "true")
        } else {
            self.lang.text("profile_no", "false")
        }
    }

    async fn user_profile(
        &self,
        target: &Dialog,
        user: e::InputUser,
    ) -> Result<(FormattedText, Option<e::Photo>)> {
        let e::users::UserFull::Full(r) = self.rpc(&f::users::GetFullUser { id: user }).await?;
        let e::UserFull::Full(full) = r.full_user;
        ensure!(
            full.id == target.id,
            "Telegram returned a different profile"
        );
        let user = r
            .users
            .iter()
            .find_map(|u| match u {
                e::User::User(u) if u.id == target.id => Some(u),
                _ => None,
            })
            .ok_or_else(|| profile_error("profile_e_no", "This user profile is unavailable."))?;
        let unset = self.lang.text("profile_noset", "unset");
        let handle = user
            .username
            .as_ref()
            .map(|s| format!("@{s}"))
            .unwrap_or_else(|| unset.to_owned());
        let kind = if user.bot {
            self.lang.text("id_bot_label", "Bot")
        } else {
            self.lang.text("profile_user", "User")
        };
        let title = self.lang.text("profile_name", kind);
        let mut caption = FormattedText::new();
        caption.styled(TextStyle::Bold, title);
        profile_field(
            &mut caption,
            "ID",
            &user.id.to_string(),
            Some(TextStyle::Code),
        );
        for (key, label, value) in [
            ("profile_username", "Username", handle.as_str()),
            (
                "profile_fname",
                "First name",
                user.first_name.as_deref().unwrap_or(unset),
            ),
            (
                "profile_lname",
                "Last name",
                user.last_name.as_deref().unwrap_or(unset),
            ),
            (
                "profile_bio",
                "Biography",
                full.about
                    .as_deref()
                    .unwrap_or_else(|| self.lang.text("profile_nobio", "unset")),
            ),
            (
                "profile_gic",
                "Common chats",
                &full.common_chats_count.to_string(),
            ),
            ("profile_verified", "Verified", self.yes_no(user.verified)),
            (
                "profile_restricted",
                "Restricted",
                self.yes_no(user.restricted),
            ),
        ] {
            let style = (key == "profile_fname" && user.first_name.is_some())
                .then(|| TextStyle::TextLink(format!("tg://user?id={}", user.id)));
            profile_field(&mut caption, self.lang.text(key, label), value, style);
        }
        if self.lang.is_configured() {
            profile_field(
                &mut caption,
                self.lang.text("profile_type", "Type"),
                kind,
                None,
            );
        }
        let photo = if full.noforwards_my_enabled || full.noforwards_peer_enabled {
            None
        } else {
            full.profile_photo
        };
        Ok((caption, photo))
    }

    async fn chat_profile(&self, target: &Dialog) -> Result<(FormattedText, Option<e::Photo>)> {
        let full = match &target.input {
            e::InputPeer::Chat(p) => {
                self.rpc(&f::messages::GetFullChat { chat_id: p.chat_id })
                    .await?
            }
            _ => {
                self.rpc(&f::channels::GetFullChannel {
                    channel: target.channel().context("expected a channel")?,
                })
                .await?
            }
        };
        let e::messages::ChatFull::Full(data) = full;
        let chat = data
            .chats
            .iter()
            .find(|c| chat_matches(c, target.id))
            .context("Telegram omitted the chat")?;
        match (chat, data.full_chat) {
            (e::Chat::Chat(chat), e::ChatFull::Full(full)) if chat.id == full.id => {
                let mut caption = FormattedText::new();
                caption.styled(
                    TextStyle::Bold,
                    &format!(
                        "{}: {}",
                        self.lang.text("profile_group", "Group"),
                        chat.title
                    ),
                );
                profile_field(
                    &mut caption,
                    "ID",
                    &chat.id.to_string(),
                    Some(TextStyle::Code),
                );
                profile_field(
                    &mut caption,
                    self.lang.text("profile_bio", "Biography"),
                    &full.about,
                    None,
                );
                profile_field(
                    &mut caption,
                    self.lang.text("profile_members", "Members"),
                    &chat.participants_count.to_string(),
                    None,
                );
                Ok((
                    caption,
                    if chat.noforwards {
                        None
                    } else {
                        full.chat_photo
                    },
                ))
            }
            (e::Chat::Channel(chat), e::ChatFull::ChannelFull(full)) if chat.id == full.id => {
                let kind = if chat.broadcast {
                    self.lang.text("profile_channel", "Channel")
                } else {
                    self.lang.text("profile_group", "Group")
                };
                let handle = chat
                    .username
                    .as_ref()
                    .map(|s| format!("@{s}"))
                    .unwrap_or_else(|| self.lang.text("profile_noset", "unset").to_owned());
                let count = full
                    .participants_count
                    .or(chat.participants_count)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| self.lang.text("profile_noset", "unknown").to_owned());
                let mut caption = FormattedText::new();
                caption.styled(TextStyle::Bold, &format!("{kind}: {}", chat.title));
                profile_field(
                    &mut caption,
                    "ID",
                    &chat.id.to_string(),
                    Some(TextStyle::Code),
                );
                for (key, label, value) in [
                    ("profile_username", "Username", handle.as_str()),
                    ("profile_bio", "Biography", full.about.as_str()),
                    ("profile_members", "Members", count.as_str()),
                    ("profile_verified", "Verified", self.yes_no(chat.verified)),
                    (
                        "profile_restricted",
                        "Restricted",
                        self.yes_no(chat.restricted),
                    ),
                ] {
                    profile_field(&mut caption, self.lang.text(key, label), value, None);
                }
                Ok((
                    caption,
                    if chat.noforwards || chat.min {
                        None
                    } else {
                        Some(full.chat_photo)
                    },
                ))
            }
            _ => Err(profile_error(
                "profile_e_no",
                "This chat profile is unavailable.",
            )),
        }
    }

    pub(super) async fn profile(&self, args: &str) -> Result<Vec<Action>> {
        let target = self.account_target(args, true).await?;
        let (caption, photo) = match target.user() {
            Some(user) => self.user_profile(&target, user).await?,
            None => self.chat_profile(&target).await?,
        };
        if let Some(e::Photo::Photo(photo)) = photo {
            let dest = self.dialog(self.event.chat_id).await?;
            if caption.as_str().encode_utf16().count() <= 1024
                && self
                    .profile_with_photo(&dest, photo, &caption)
                    .await
                    .is_ok()
            {
                self.delete_ids(&dest, &[self.command_id()?]).await?;
                return Ok(vec![]);
            }
        }
        Ok(vec![self.event.formatted_response(caption)])
    }

    async fn profile_with_photo(
        &self,
        dest: &Dialog,
        photo: t::Photo,
        caption: &FormattedText,
    ) -> Result<()> {
        let media = t::InputMediaPhoto {
            id: t::InputPhoto {
                id: photo.id,
                access_hash: photo.access_hash,
                file_reference: photo.file_reference,
            }
            .into(),
            spoiler: false,
            live_photo: false,
            ttl_seconds: None,
            video: None,
        };
        self.rpc(&f::messages::SendMedia {
            silent: false,
            background: false,
            clear_draft: false,
            noforwards: false,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            peer: dest.input.clone(),
            reply_to: self.destination_reply(dest.id, self.reply_id()?)?,
            media: media.into(),
            message: caption.as_str().to_owned(),
            random_id: self.send_id("profile", dest.id, 0),
            reply_markup: None,
            entities: Some(caption.tl_entities()?),
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
            suggested_post: None,
        })
        .await?;
        Ok(())
    }
}
