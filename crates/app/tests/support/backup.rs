use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums as e, functions as f, types as t, Deserializable, Serializable};
use pagermaid_model::Event;
use serde_json::{json, Value};

pub fn packet(id: i32, text: &str, reply: Option<i32>) -> (Event, t::Message) {
    let peer = e::Peer::from(t::PeerUser { user_id: 42 });
    let mut body = vec![0; 8]; // minimal layer-233 flag words
    body.extend(id.to_le_bytes());
    body.extend(peer.to_bytes());
    body.extend(0i32.to_le_bytes());
    body.extend(text.to_owned().to_bytes());
    let mut message = t::Message::from_bytes(&body).unwrap();
    message.out = true;
    if let Some(reply) = reply {
        let mut header = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
        header.reply_to_msg_id = Some(reply);
        message.reply_to = Some(header.into());
    }
    let update = e::Update::from(t::UpdateNewMessage {
        message: message.clone().into(),
        pts: 1,
        pts_count: 1,
    });
    let event = serde_json::from_value(json!({"id":id, "text":text, "outgoing":true,
        "sender_id":42, "chat_id":42, "raw":{"self_id":42,"tl":STANDARD.encode(update.to_bytes())}})).unwrap();
    (event, message)
}

pub fn read(message: t::Message) -> Value {
    let request = f::messages::GetMessages {
        id: vec![t::InputMessageId { id: message.id }.into()],
    };
    let page = e::messages::Messages::from(t::messages::Messages {
        messages: vec![message.into()],
        topics: vec![],
        chats: vec![],
        users: vec![],
    });
    json!({"expect":{"op":"raw","extra":{"tl":STANDARD.encode(request.to_bytes())}},
        "value":{"tl":STANDARD.encode(page.to_bytes())}})
}
