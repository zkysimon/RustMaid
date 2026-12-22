use grammers_tl_types::{enums::Peer, types::Message};

/// Whether the authenticated account `self_id` sent this ordinary message directly
/// in Saved Messages. Telegram can omit both the out flag and the sender there.
pub fn direct_saved_message(m: &Message, self_id: i64) -> bool {
    self_id > 0
        && matches!(&m.peer_id, Peer::User(user) if user.user_id == self_id)
        && m.from_id.as_ref().is_none_or(|from| from == &m.peer_id)
        && m.saved_peer_id
            .as_ref()
            .is_none_or(|source| source == &m.peer_id)
        && m.fwd_from.is_none()
        && m.via_bot_id.is_none()
        && m.via_business_bot_id.is_none()
        && m.guestchat_via_from.is_none()
        && !m.post
        && m.post_author.is_none()
        && !m.from_scheduled
        && !m.offline
        && m.quick_reply_shortcut_id.is_none()
}
