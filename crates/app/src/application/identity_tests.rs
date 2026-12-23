use super::*;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use grammers_tl_types::{enums as e, functions as f, types as t, Deserializable, Serializable};
use pagermaid_model::Action;
use std::sync::Mutex;

struct IdentityTransport(Mutex<Vec<Action>>);

#[async_trait]
impl Transport for IdentityTransport {
    async fn invoke(&self, action: Action) -> Result<Value> {
        anyhow::bail!("ID action was not owner-bound: {}", action.op)
    }
    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        assert_eq!(owner, 42);
        let mut actions = self.0.lock().unwrap();
        let answer = match action.op.as_str() {
            "raw" => {
                let req = f::messages::GetMessages::from_boxed_bytes(
                    &STANDARD.decode(action.extra["tl"].as_str().unwrap())?,
                )?;
                assert_eq!(
                    req.id,
                    vec![e::InputMessage::from(t::InputMessageId { id: 190 })]
                );
                let mut bytes = vec![0; 8];
                bytes.extend(190i32.to_le_bytes());
                bytes.extend(e::Peer::from(t::PeerChat { chat_id: 7 }).to_bytes());
                bytes.extend(0i32.to_le_bytes());
                bytes.extend("fixture".to_owned().to_bytes());
                let mut msg = t::Message::from_bytes(&bytes)?;
                msg.from_id = Some(t::PeerUser { user_id: 77 }.into());
                let chat = t::Chat {
                    creator: false,
                    left: false,
                    deactivated: false,
                    call_active: false,
                    call_not_empty: false,
                    noforwards: false,
                    id: 7,
                    title: "Fixture".into(),
                    photo: e::ChatPhoto::Empty,
                    participants_count: 4,
                    date: 0,
                    version: 1,
                    migrated_to: None,
                    admin_rights: None,
                    default_banned_rights: None,
                };
                let page: e::messages::Messages = t::messages::Messages {
                    messages: vec![msg.into()],
                    topics: vec![],
                    chats: vec![chat.into()],
                    users: vec![],
                }
                .into();
                json!({"tl": STANDARD.encode(page.to_bytes())})
            }
            "edit" => {
                assert_eq!(action.chat_id, -7);
                assert_eq!(action.message_id, Some(213));
                assert!(action.text.contains("Reply message: 190"));
                assert!(action.text.contains("Reply sender: 77"));
                Value::Null
            }
            _ => anyhow::bail!("unexpected action {}", action.op),
        };
        actions.push(action);
        Ok(answer)
    }
}

#[tokio::test]
async fn id_dispatch_reads_reply_from_selected_conversation_with_owner_lease() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("config.yml"), "application_language: en\n")?;
    let transport = Arc::new(IdentityTransport(Mutex::new(vec![])));
    let runtime = Runtime::open(Instance::open(root.path())?, None, transport.clone())?;
    runtime.reload().await?;
    let event: Event = serde_json::from_value(json!({
        "id":213,"chat_id":-7,"sender_id":42,"text":",id","outgoing":true,
        "raw":{"self_id":42,"reply_to_message_id":190}
    }))?;
    runtime.dispatch(event).await?;
    runtime.close_plugins().await?;
    assert_eq!(
        transport
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|a| a.op.as_str())
            .collect::<Vec<_>>(),
        ["raw", "edit"]
    );
    Ok(())
}
