use anyhow::Result;
use async_trait::async_trait;
use pagermaid_model::Action;
use serde_json::Value;

/// The Pyro and Modify SDK bridges use the same account endpoint.
#[async_trait]
pub trait Transport: Send + Sync {
    async fn invoke(&self, action: Action) -> Result<Value>;

    /// Only a live account may authorize execution. Offline replay uses untrusted files.
    fn verify_command_owner(&self, _owner: i64) -> Result<()> {
        anyhow::bail!("execution requires a live account")
    }

    /// Keep the checked account and the Telegram operation under the same lease.
    async fn invoke_as_owner(&self, _owner: i64, _action: Action) -> Result<Value> {
        anyhow::bail!("account owner cannot be verified on this transport")
    }
}
