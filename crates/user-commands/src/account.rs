use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use grammers_tl_types::{enums as e, functions as f, types as t};
use pagermaid_model::Action;

use crate::{
    invalid,
    peer::{chat_matches, marked, Dialog},
    profile_error, Command,
};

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
        let (success, changed, cleared) = match field {
            "username" => ("username_set", "username_whatset", "username_cancel"),
            "name" => ("name_set", "name_whatset", "name_set"),
            "bio" => ("bio_set", "bio_whatset", "bio_cancel"),
            _ => unreachable!(),
        };
        let log = if args.is_empty() {
            self.lang.text(cleared, message).to_owned()
        } else {
            format!("{} {args}", self.lang.text(changed, message))
        };
        self.audit(&log).await;
        Ok(self.response(self.lang.text(success, message)))
    }

    fn removed_photos(&self, count: usize) -> Vec<Action> {
        let noun = if count == 1 {
            "profile photo."
        } else {
            "profile photos."
        };
        self.response(format!(
            "{} {count} {}",
            self.lang.text("rmpfp_p", "Removed"),
            self.lang.text("rmpfp_l", noun)
        ))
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
                    "Removing the selected profile photos…",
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

    async fn account_target(
        &self,
        args: &str,
        profile: bool,
        private_default: bool,
    ) -> Result<Dialog> {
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
            let sender = if profile && self.modify && reply.message.fwd_from.is_some() {
                let Some(e::MessageFwdHeader::Header(header)) = &reply.message.fwd_from else {
                    unreachable!()
                };
                header.from_id.as_ref().and_then(marked).ok_or_else(|| {
                    profile_error(
                        "profile_e_hidden",
                        "The original sender hid their identity.",
                    )
                })?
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
        } else if private_default && self.event.chat_id > 0 {
            self.dialog(self.event.chat_id).await
        } else {
            Err(profile_error(
                "arg_error",
                "Specify a user or reply to their message.",
            ))
        }
    }

    pub(super) async fn block(&self, blocked: bool, args: &str) -> Result<Vec<Action>> {
        let target = self
            .account_target(args, false, blocked || !self.modify)
            .await?;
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
        if !result {
            if self.lang.is_configured() {
                let key = if blocked {
                    "block_exist"
                } else {
                    "unblock_exist"
                };
                return Ok(self.response(format!(
                    "{} {}",
                    target.id,
                    self.lang.text(key, "block setting unchanged.")
                )));
            }
            return Err(invalid("Telegram did not change the block setting."));
        }
        if self.modify && blocked && target.id == self.event.chat_id {
            self.delete_ids(
                &self.dialog(self.event.chat_id).await?,
                &[self.command_id()?],
            )
            .await?;
            return Ok(vec![]);
        }
        if self.lang.is_configured() {
            let key = if blocked {
                "block_success"
            } else {
                "unblock_success"
            };
            return Ok(self.response(format!(
                "{} {}",
                self.lang.text(
                    key,
                    if blocked {
                        "Blocked user"
                    } else {
                        "Unblocked user"
                    }
                ),
                target.id
            )));
        }
        let action = if blocked { "Blocked" } else { "Unblocked" };
        Ok(self.response(format!("{action} user {}.", target.id)))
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
    ) -> Result<(String, Option<e::Photo>)> {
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
            "Bot"
        } else {
            self.lang.text("profile_user", "User")
        };
        let title = self.lang.text("profile_name", kind);
        let mut lines = vec![title.to_owned(), format!("ID: {}", user.id)];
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
            lines.push(format!("{}: {value}", self.lang.text(key, label)));
        }
        if self.lang.is_configured() {
            lines.push(format!(
                "{}: {kind}",
                self.lang.text("profile_type", "Type")
            ));
        }
        let caption = lines.join("\n");
        let photo = if full.noforwards_my_enabled || full.noforwards_peer_enabled {
            None
        } else {
            full.profile_photo
        };
        Ok((caption, photo))
    }

    async fn chat_profile(&self, target: &Dialog) -> Result<(String, Option<e::Photo>)> {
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
                let caption = format!(
                    "{}: {}\nID: {}\n{}: {}\n{}: {}",
                    self.lang.text("profile_group", "Group"),
                    chat.title,
                    chat.id,
                    self.lang.text("profile_bio", "Biography"),
                    full.about,
                    self.lang.text("profile_members", "Members"),
                    chat.participants_count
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
                let caption = format!(
                    "{kind}: {}\nID: {}\n{}: {handle}\n{}: {}\n{}: {count}\n{}: {}\n{}: {}",
                    chat.title,
                    chat.id,
                    self.lang.text("profile_username", "Username"),
                    self.lang.text("profile_bio", "Biography"),
                    full.about,
                    self.lang.text("profile_members", "Members"),
                    self.lang.text("profile_verified", "Verified"),
                    self.yes_no(chat.verified),
                    self.lang.text("profile_restricted", "Restricted"),
                    self.yes_no(chat.restricted)
                );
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
        let target = self.account_target(args, true, false).await?;
        let (caption, photo) = match target.user() {
            Some(user) => self.user_profile(&target, user).await?,
            None => self.chat_profile(&target).await?,
        };
        if let Some(e::Photo::Photo(photo)) = photo {
            let dest = self.dialog(self.event.chat_id).await?;
            if caption.encode_utf16().count() <= 1024
                && self
                    .profile_with_photo(&dest, photo, &caption)
                    .await
                    .is_ok()
            {
                if !self.modify {
                    self.delete_ids(&dest, &[self.command_id()?]).await?;
                }
                return Ok(vec![]);
            }
        }
        Ok(self.response(caption))
    }

    async fn profile_with_photo(
        &self,
        dest: &Dialog,
        photo: t::Photo,
        caption: &str,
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
            message: caption.to_owned(),
            random_id: self.send_id("profile", dest.id, 0),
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
        Ok(())
    }
}
