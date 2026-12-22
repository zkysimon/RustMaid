use anyhow::Result;
use async_trait::async_trait;
use pagermaid_model::Action;
use serde_json::Value;

/// Both old SDK calls and native components use the same account endpoint.
#[async_trait]
pub trait Transport: Send + Sync {
    async fn invoke(&self, action: Action) -> Result<Value>;

    /// Keep the checked account and the Telegram operation under the same lease.
    async fn invoke_as_owner(&self, _owner: i64, _action: Action) -> Result<Value> {
        anyhow::bail!("account owner cannot be verified on this transport")
    }
}
