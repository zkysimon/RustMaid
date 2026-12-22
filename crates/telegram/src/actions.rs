use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_client::{
    sender::SenderPoolFatHandle,
    session::types::{PeerId, PeerRef},
    tl::{self, enums},
    Client, InvocationError,
};
use pagermaid_model::Action;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::{
    account::{join_driver, Driver},
    Result, TransportError,
};

mod text;
use text::TextPayload;

/// All clones share the same session, sender pool and authorization.
#[derive(Clone)]
pub struct AccountHandle {
    client: Client,
    pool: SenderPoolFatHandle,
    self_id: i64,
    premium: Arc<AtomicBool>,
    // Serialize authorization transfers racing on the same managed account.
    imported_dcs: Arc<Mutex<Vec<i32>>>,
    driver: Driver,
}

#[derive(Deserialize)]
struct RawRequest<'a> {
    tl: &'a str,
    dc_id: Option<i32>,
}

async fn raw_action<F, Fut>(extra: &Value, invoke: F) -> Result<Value>
where
    F: FnOnce(Vec<u8>, Option<i32>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>>>,
{
    let request = RawRequest::deserialize(extra)?;
    let response = invoke(STANDARD.decode(request.tl)?, request.dc_id).await?;
    Ok(json!({ "tl": STANDARD.encode(response) }))
}

impl AccountHandle {
    pub(crate) fn new(
        client: Client,
        pool: SenderPoolFatHandle,
        self_id: i64,
        driver: Driver,
        premium: Arc<AtomicBool>,
    ) -> Self {
        Self {
            client,
            pool,
            self_id,
            premium,
            imported_dcs: Default::default(),
            driver,
        }
    }

    pub fn self_id(&self) -> i64 {
        self.self_id
    }

    fn premium(&self) -> bool {
        self.premium.load(Ordering::Relaxed)
    }

    fn set_premium(&self, value: bool) {
        self.premium.store(value, Ordering::Relaxed);
    }

    /// Stop network I/O for all handles. Checkpoint the event receiver first.
    pub fn disconnect(&self) {
        self.pool.quit();
    }

    pub async fn close(&self) -> Result<()> {
        self.disconnect();
        join_driver(&self.driver).await
    }

    /// `edit` and `reply` target `message_id`. A `send` or `reply` may include a
    /// forum root in `extra.topic_id`. Successful text actions return `chat_id` and
    /// `message_id` (null if Telegram acknowledged a send without identifying it).
    /// Text actions accept Bot API style `extra.entities` and boolean `extra.no_webpage`.
    /// For `raw`, pass a standard base64 request in `extra.tl` and optionally an
    /// integer `extra.dc_id`. The response bytes are returned in `tl`.
    pub async fn execute(&self, action: &Action) -> Result<Value> {
        match action.op.as_str() {
            "raw" => raw_action(&action.extra, |bytes, dc| self.raw(bytes, dc)).await,
            "edit" | "reply" | "send" => {
                let peer = self.peer(action.chat_id).await?;
                text::dispatch(
                    action,
                    peer,
                    self.premium(),
                    || self.set_premium(false),
                    |request| request.invoke(&self.client),
                )
                .await
            }
            other => Err(TransportError::UnsupportedAction(other.to_owned())),
        }
    }

    async fn peer(&self, marked: i64) -> Result<PeerRef> {
        let id = PeerId::from_bot_api_dialog_id(marked)
            .ok_or(TransportError::Invalid("Invalid Telegram chat ID"))?;
        if marked == self.self_id {
            return Ok(PeerId::self_user().to_ambient_ref());
        }
        Ok(self
            .pool
            .session
            .peer_ref(id)
            .await?
            .unwrap_or_else(|| id.to_ambient_ref()))
    }

    /// Invoke an already serialized SDK request. Both the request and response
    /// include their TL constructor. Bare primitive/vector responses pass through unchanged.
    pub async fn raw(&self, bytes: Vec<u8>, dc_id: Option<i32>) -> Result<Vec<u8>> {
        if bytes.len() < 4 || bytes.len() % 4 != 0 {
            return Err(TransportError::Invalid(
                "A boxed TL request must contain a constructor and aligned fields",
            ));
        }
        if dc_id.is_some_and(|dc| dc <= 0) {
            return Err(TransportError::Invalid(
                "A Telegram datacenter ID must be positive",
            ));
        }
        let home = self.pool.session.home_dc_id()?;
        let dc = dc_id.unwrap_or(home);
        if dc == home {
            return Ok(self.pool.raw_invoke_in_dc(home, bytes).await?);
        }
        match self.pool.raw_invoke_in_dc(dc, bytes.clone()).await {
            Err(error) if error.is("AUTH_KEY_UNREGISTERED") => {
                // The server explicitly rejected the request before executing it.
                // Media datacenters may need authorization exported from the home DC.
                self.authorize_dc(dc).await?;
                let result = self.pool.raw_invoke_in_dc(dc, bytes).await;
                if matches!(&result, Err(error) if error.is("AUTH_KEY_UNREGISTERED")) {
                    self.imported_dcs.lock().await.retain(|known| *known != dc);
                }
                Ok(result?)
            }
            result => Ok(result?),
        }
    }

    async fn authorize_dc(&self, dc: i32) -> std::result::Result<(), InvocationError> {
        let mut imported = self.imported_dcs.lock().await;
        if !imported.contains(&dc) {
            let enums::auth::ExportedAuthorization::Authorization(exported) = self
                .client
                .invoke(&tl::functions::auth::ExportAuthorization { dc_id: dc })
                .await?;
            self.client
                .invoke_in_dc(
                    dc,
                    &tl::functions::auth::ImportAuthorization {
                        id: exported.id,
                        bytes: exported.bytes,
                    },
                )
                .await?;
            imported.push(dc);
        }
        Ok(())
    }
}

fn required_message_id(value: Option<i64>) -> Result<i32> {
    value
        .and_then(|value| i32::try_from(value).ok())
        .filter(|id| *id > 0)
        .ok_or(TransportError::Invalid(
            "Expected a positive 32-bit Telegram message ID",
        ))
}

fn edit_request(peer: PeerRef, id: i32, body: TextPayload) -> tl::functions::messages::EditMessage {
    tl::functions::messages::EditMessage {
        no_webpage: body.no_webpage,
        invert_media: false,
        peer: peer.into(),
        id,
        message: Some(body.text).filter(|text| !text.is_empty()),
        media: None,
        reply_markup: None,
        entities: body.entities,
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: body.rich_message,
    }
}

fn send_request(
    peer: PeerRef,
    body: TextPayload,
    reply: Option<i32>,
    topic: Option<i32>,
    random_id: i64,
) -> tl::functions::messages::SendMessage {
    let topic = topic.filter(|id| *id > 1); // Telegram's General forum topic uses ordinary sends.
    let reply_to = reply.or(topic).map(|id| {
        tl::types::InputReplyToMessage {
            reply_to_msg_id: id,
            top_msg_id: topic.filter(|top| *top != id),
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }
        .into()
    });
    tl::functions::messages::SendMessage {
        peer: peer.into(),
        reply_to,
        message: body.text,
        random_id,
        no_webpage: body.no_webpage,
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        reply_markup: None,
        entities: body.entities,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
        rich_message: body.rich_message,
    }
}

fn sent_id(updates: &enums::Updates, random_id: i64, chat_id: i64) -> Option<i32> {
    let events: &[enums::Update] = match updates {
        enums::Updates::UpdateShortSentMessage(u) => return Some(u.id),
        enums::Updates::Updates(u) => &u.updates,
        enums::Updates::Combined(u) => &u.updates,
        enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => return None,
    };
    if let Some(id) = events.iter().find_map(|u| match u {
        enums::Update::MessageId(m) if m.random_id == random_id => Some(m.id),
        _ => None,
    }) {
        return Some(id);
    }
    let mut matches = events.iter().filter_map(|u| {
        let message = match u {
            enums::Update::NewMessage(m) => &m.message,
            enums::Update::NewChannelMessage(m) => &m.message,
            _ => return None,
        };
        match message {
            enums::Message::Message(m)
                if m.out && PeerId::from(&m.peer_id).bot_api_dialog_id() == Some(chat_id) =>
            {
                Some(m.id)
            }
            _ => None,
        }
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::{session::types::PeerAuth, tl::Serializable};

    // Pyrogram's serialized layer-233 messages.SendMessage, checked through Telethon's reader.
    const REQUEST: &str =
        "Yo/0/gEAAAD8u7wnCQMAAAAAAAB4AwAAAAAAAHCtwXUBAAAAJQAAAAgAAAACb2sAh9YSAAAAAAA=";

    #[test]
    fn forum_direct_reply_matches_both_sdks() {
        let peer = PeerRef {
            id: PeerId::channel(777).unwrap(),
            auth: PeerAuth::from_hash(888),
        };
        let plain = |text: &str| TextPayload {
            text: text.into(),
            entities: None,
            no_webpage: false,
            rich_message: None,
        };
        let request = send_request(peer, plain("ok"), Some(37), Some(8), 1234567);
        assert_eq!(STANDARD.encode(request.to_bytes()), REQUEST);
        let as_topic = send_request(peer, plain("text"), None, Some(8), 1);
        let Some(enums::InputReplyTo::Message(header)) = as_topic.reply_to else {
            panic!("expected reply header")
        };
        assert_eq!(header.reply_to_msg_id, 8);
        assert_eq!(header.top_msg_id, None);
        assert!(required_message_id(Some(i64::MAX)).is_err());
        assert!(required_message_id(Some(0)).is_err());
    }

    #[tokio::test]
    async fn sdk_request_and_primitive_response_are_passed_through_without_reboxing() {
        let params = json!({"tl":REQUEST,"dc_id":4,"entities":"ignored on raw","native_rich":true});
        let result = raw_action(&params, |body, dc| async move {
            assert_eq!(dc, Some(4));
            assert_eq!(body, STANDARD.decode(REQUEST).unwrap());
            Ok(199i32.to_bytes())
        })
        .await
        .unwrap();
        assert_eq!(result, json!({"tl":STANDARD.encode(199i32.to_bytes())}));
        for invalid in [
            json!({"tl":"?"}),
            json!({"tl":false}),
            json!({"tl":REQUEST,"dc_id":1.5}),
        ] {
            assert!(raw_action(&invalid, |_, _| async {
                panic!("invalid raw request reached Telegram")
            })
            .await
            .is_err());
        }
    }
}
