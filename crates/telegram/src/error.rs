use grammers_client::{sender::RpcError, InvocationError};
use serde_json::{json, Value};
use thiserror::Error;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error(transparent)]
    Telegram(InvocationError),
    #[error(transparent)]
    Rpc(RpcError),
    #[error("Telegram session: {0}")]
    Session(#[from] BoxError),
    #[error("Session file: {0}")]
    File(#[from] std::io::Error),
    #[error("Session database: {0}")]
    Database(#[from] libsql::Error),
    #[error("Invalid Telegram action parameters: {0}")]
    Parameters(#[from] serde_json::Error),
    #[error("Invalid base64-encoded TL: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("Invalid Telegram two-factor password")]
    InvalidPassword,
    #[error("Telegram sender task failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Unsupported Telegram action: {0}")]
    UnsupportedAction(String),
}

impl From<InvocationError> for TransportError {
    fn from(error: InvocationError) -> Self {
        match error {
            InvocationError::Rpc(rpc) => Self::Rpc(rpc),
            InvocationError::Session(error) => Self::Session(error),
            other => Self::Telegram(other),
        }
    }
}

impl TransportError {
    /// Minimum delay for retrying a failed update read. Never applies to outgoing writes.
    pub fn update_retry_after(&self) -> Option<std::time::Duration> {
        let seconds = match self {
            Self::Telegram(InvocationError::Io(_)) => 1,
            Self::Rpc(error) if error.code >= 500 => 1,
            Self::Rpc(error) if error.code == 420 => u64::from(error.value.unwrap_or(1)).max(1),
            _ => return None,
        };
        Some(std::time::Duration::from_secs(seconds))
    }

    pub fn rpc_error(&self) -> Option<&RpcError> {
        match self {
            Self::Rpc(error) => Some(error),
            _ => None,
        }
    }

    /// Machine-readable error for an SDK bridge. For example, FLOOD_WAIT_31 is
    /// represented by code 420, name "FLOOD_WAIT", and numeric value 31.
    pub fn as_json(&self) -> Value {
        match self.rpc_error() {
            Some(error) => {
                // Grammers normalizes numeric error parameters out of the server name.
                // The legacy SDKs use Telegram's spelling to construct their exceptions.
                let message = match (error.name.as_str(), error.value) {
                    ("INTERDC_CALL_ERROR", Some(dc)) => format!("INTERDC_{dc}_CALL_ERROR"),
                    ("INTERDC_CALL_RICH_ERROR", Some(dc)) => {
                        format!("INTERDC_{dc}_CALL_RICH_ERROR")
                    }
                    ("FILE_REFERENCE_EXPIRED", Some(index)) => {
                        format!("FILE_REFERENCE_{index}_EXPIRED")
                    }
                    (name, Some(value)) => format!("{name}_{value}"),
                    (name, None) => name.to_owned(),
                };
                json!({
                    "kind": "rpc",
                    "code": error.code,
                    "name": error.name,
                    "value": error.value,
                    "caused_by": error.caused_by,
                    "message": message,
                })
            }
            None => json!({ "kind": "transport", "message": self.to_string() }),
        }
    }
}
