//! Application-owned data and operations consumed by the management console.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type WebResult<T> = Result<T, ManagementError>;

/// Errors safe to return over HTTP. Do not pass raw SDK or storage errors to clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagementError {
    /// The operation failed validation or the requested item does not exist.
    Rejected(&'static str),
    LocalPluginNotFound,
    /// The corresponding runtime service is temporarily unavailable.
    Unavailable,
    /// This build or account adapter does not implement the operation.
    Unsupported,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Alias {
    pub command: String,
    pub alias: String,
}

/// Return the value indicated for each query. The HTTP layer supplies the legacy
/// envelopes, row ordering and totals. Only return data intended for administrators.
pub enum Query {
    /// Legacy status object, including version and run_time.
    Status,
    /// Runtime health object, including account and plugin health.
    Health,
    /// Arrays of plugin objects, each carrying at least name and status.
    LocalPlugins,
    RemotePlugins,
    /// Array of help objects with a command field.
    Commands,
    /// Array of {command, alias} objects.
    Aliases,
    /// The resulting message as a JSON string.
    TestAlias {
        message: String,
    },
    /// Array of {id, title, status, ...} objects.
    Groups,
    /// A text snapshot from the application's sanitized log source.
    Log {
        lines: i64,
    },
}

pub enum Change {
    SetLocalPlugin { plugin: String, enabled: bool },
    RemoveLocalPlugin { plugin: String },
    SetRemotePlugin { plugin: String, installed: bool },
    ReplaceAliases(Vec<Alias>),
    SetGroupIgnored { id: i64, ignored: bool },
    ClearIgnoredGroups,
    Reload,
    Update,
    Restart,
}

/// No Debug implementation on account request/response types: they may contain
/// a one-time code, a Telegram login token, an assertion or a 2FA password.
#[derive(Deserialize)]
#[serde(tag = "method", content = "value", rename_all = "snake_case")]
pub enum LoginStep {
    Qr,
    PasskeyOptions,
    Passkey(PasskeyCredential),
    Phone(String),
    Code(String),
    Password(String),
}

/// Only used by the authenticated console. An attempt belongs to one tab and
/// must never fall back to the runner's normal login if it has expired.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Relogin {
    Status,
    Start {
        id: String,
        owner: i64,
        step: LoginStep,
    },
    Step {
        id: String,
        step: LoginStep,
    },
    Confirm {
        id: String,
        owner: i64,
    },
    Cancel {
        id: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyCredential {
    pub id: String,
    pub raw_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub response: PasskeyResponse,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyResponse {
    pub authenticator_data: String,
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: String,
    pub signature: String,
    pub user_handle: Option<String>,
}

pub enum LoginState {
    Current {
        owner: Option<i64>,
        string_session: bool,
    },
    Review {
        owner: i64,
    },
    Restarting {
        installed: bool,
    },
    Cancelled,
    Authorized,
    AlreadyAuthorized,
    /// URL returned by the Telegram account adapter.
    Qr(String),
    /// WebAuthn publicKey request options returned by Telegram.
    PasskeyOptions(Value),
    PasswordRequired {
        hint: String,
    },
    CodeSent,
    Expired,
}

/// Implement on the app or an adapter around its channels. Login steps must use
/// and serialize access to the same account and pending challenges as the runner.
#[async_trait]
pub trait Management: Send + Sync + 'static {
    async fn query(&self, query: Query) -> WebResult<Value>;
    async fn apply(&self, change: Change) -> WebResult<()>;

    /// The effective built-in language for this instance, when it is one of the
    /// languages exposed by the management page.
    async fn language(&self) -> Option<String> {
        None
    }

    /// Help rows localized for a requested supported language.
    async fn localized_commands(&self, _language: &str) -> WebResult<Value> {
        self.query(Query::Commands).await
    }

    /// Rows for the historical worker model with numeric catalog versions.
    async fn legacy_remote_plugins(&self) -> WebResult<Value> {
        self.query(Query::RemotePlugins).await
    }

    async fn search_plugins(&self, _query: &str) -> WebResult<Value> {
        Err(ManagementError::Unsupported)
    }

    async fn show_plugin(&self, _plugin: &str) -> WebResult<Value> {
        Err(ManagementError::Unsupported)
    }

    async fn update_plugin(&self, _plugin: &str) -> WebResult<()> {
        Err(ManagementError::Unsupported)
    }

    async fn plugin_setting(
        &self,
        _plugin: &str,
        _key: &str,
        _value: Option<&str>,
        _unset: bool,
    ) -> WebResult<Value> {
        Err(ManagementError::Unsupported)
    }

    async fn login(&self, step: LoginStep) -> WebResult<LoginState>;

    async fn relogin(&self, _request: Relogin) -> WebResult<LoginState> {
        Err(ManagementError::Unsupported)
    }
}
