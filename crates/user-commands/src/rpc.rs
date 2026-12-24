use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{Cursor, Deserializable, RemoteCall};
use pagermaid_model::Action;
use serde_json::{json, Value};

use crate::{invalid, Command, CommandError};

pub(super) fn message_id(id: i64) -> Result<i32> {
    i32::try_from(id)
        .ok()
        .filter(|i| *i > 0)
        .ok_or_else(|| invalid("Invalid message ID."))
}

pub(super) fn decode<T: Deserializable>(encoded: &str) -> Result<T> {
    let bytes = STANDARD
        .decode(encoded)
        .context("invalid Telegram base64")?;
    let mut cursor = Cursor::from_slice(&bytes);
    let result = T::deserialize(&mut cursor).context("invalid Telegram TL object")?;
    ensure!(
        cursor.pos() == bytes.len(),
        "unexpected trailing Telegram TL data"
    );
    Ok(result)
}

pub(super) fn user_error(
    error: &anyhow::Error,
    lang: &pagermaid_services::i18n::Catalog,
) -> Option<String> {
    let translated = |key: Option<&str>, fallback: &str, prefix: bool| {
        let value = key.map_or(fallback, |key| lang.text(key, fallback));
        let prefix = if prefix {
            lang.text("error_prefix", "")
        } else {
            ""
        };
        format!("{prefix}{value}")
    };
    if let Some(error) = error.downcast_ref::<CommandError>() {
        return Some(translated(error.key, &error.fallback, error.prefix));
    }
    let detail = format!("{error:#}");
    if lang.is_configured() && detail.contains("CHAT_ADMIN_REQUIRED") {
        return Some(format!(
            "{}: delete_messages",
            lang.text("need_permission", "Required permission")
        ));
    }
    let errors = [
        (
            "USERNAME_OCCUPIED",
            Some("username_exist"),
            "That username is already in use.",
            true,
        ),
        (
            "USERNAME_NOT_MODIFIED",
            Some("username_unchanged"),
            "That is already your username.",
            true,
        ),
        (
            "USERNAME_INVALID",
            Some("username_vaild"),
            "Invalid Telegram username.",
            true,
        ),
        (
            "USERNAME_NOT_OCCUPIED",
            Some("profile_e_nou"),
            "Telegram could not find that username.",
            true,
        ),
        (
            "ABOUT_TOO_LONG",
            Some("bio_too_lang"),
            "That biography is too long.",
            true,
        ),
        (
            "FIRSTNAME_INVALID",
            Some("name_vaild"),
            "Invalid first name.",
            true,
        ),
        (
            "CHAT_ADMIN_REQUIRED",
            None,
            "Delete-messages permission is required in this chat.",
            false,
        ),
        (
            "MESSAGE_DELETE_FORBIDDEN",
            Some("message_delete_forbidden"),
            "Telegram does not allow deleting that message.",
            false,
        ),
        (
            "CHAT_FORWARDS_RESTRICTED",
            Some("re_forbidden"),
            "Forwarding is restricted in this chat.",
            false,
        ),
        (
            "MESSAGE_ID_INVALID",
            Some("message_unavailable"),
            "That message is no longer available.",
            false,
        ),
        (
            "PEER_ID_INVALID",
            Some("profile_e_nof"),
            "Telegram could not resolve that peer.",
            true,
        ),
        (
            "PHOTO_CROP_SIZE_SMALL",
            Some("pfp_e_size"),
            "That image is too small for a profile photo.",
            true,
        ),
        (
            "PHOTO_EXT_INVALID",
            Some("pfp_e_notp"),
            "Unsupported image type.",
            true,
        ),
        (
            "IMAGE_PROCESS_FAILED",
            Some("pfp_e_img"),
            "Telegram could not process that image.",
            true,
        ),
        (
            "FLOOD_WAIT",
            Some("telegram_rate_limited"),
            "Telegram rate-limited this action. Try again later.",
            false,
        ),
    ];
    errors
        .iter()
        .find(|(code, ..)| detail.contains(code))
        .map(|(_, key, message, prefix)| translated(*key, message, *prefix))
}

impl Command<'_> {
    pub(super) async fn op(&self, op: &str, chat_id: i64, extra: Value) -> Result<Value> {
        self.host
            .invoke(Action {
                op: op.to_owned(),
                chat_id,
                message_id: None,
                text: String::new(),
                extra,
            })
            .await
    }

    pub(super) async fn rpc<T: RemoteCall + Sync>(&self, request: &T) -> Result<T::Return> {
        self.rpc_dc(request, None).await
    }

    pub(super) async fn rpc_dc<T: RemoteCall + Sync>(
        &self,
        request: &T,
        dc: Option<i32>,
    ) -> Result<T::Return> {
        let mut extra = json!({"tl": STANDARD.encode(request.to_bytes())});
        if let Some(id) = dc {
            extra["dc_id"] = id.into();
        }
        let result = self.op("raw", self.event.chat_id, extra).await?;
        decode(
            result["tl"]
                .as_str()
                .context("missing Telegram RPC response")?,
        )
    }
}
