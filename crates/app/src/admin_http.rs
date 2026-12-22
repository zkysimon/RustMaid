//! HTTP adapter for the running instance. The application owns its Telegram
//! challenges, plugin generations, storage and policy.

use std::{collections::BTreeMap, env, io, path::Path, sync::Arc};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use pagermaid_web::{
    validate_bind_host, Alias, Change, LoginState, LoginStep, Management, ManagementError, Query,
    WebConfig, WebResult,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::application::{Login, Runtime};

struct Console {
    runtime: Arc<Runtime>,
    account: Arc<dyn Login>,
}

impl Console {
    async fn read(&self, operation: &str) -> WebResult<Value> {
        self.runtime
            .admin(operation, json!({}))
            .await
            .map_err(|_| ManagementError::Unavailable)
    }

    async fn aliases(&self) -> WebResult<BTreeMap<String, String>> {
        serde_json::from_value(self.read("aliases").await?)
            .map_err(|_| ManagementError::Unavailable)
    }

    async fn commands(&self) -> WebResult<Value> {
        let (mut data, aliases) = tokio::try_join!(self.read("help"), self.aliases())?;
        for row in data.as_array_mut().ok_or(ManagementError::Unavailable)? {
            let command = row["command"]
                .as_str()
                .ok_or(ManagementError::Unavailable)?;
            let parent = row["parent"]
                .as_str()
                .or_else(|| row["__parent_command"].as_str());
            let allow_alias = row["disallow_alias"] != true;
            let spelling = match parent {
                Some(parent) => {
                    let parent = aliases
                        .get(parent)
                        .filter(|_| allow_alias)
                        .map_or(parent, String::as_str);
                    format!("{parent} {command}")
                }
                None if allow_alias => aliases
                    .get(command)
                    .cloned()
                    .unwrap_or_else(|| preview_alias(&aliases, command)),
                None => command.to_owned(),
            };
            row["command"] = spelling.into();
            if row["use"].is_null() && row["description"].is_string() {
                row["use"] = row["description"].clone();
            }
        }
        Ok(data)
    }
}

fn preview_alias(aliases: &BTreeMap<String, String>, message: &str) -> String {
    let (command, suffix) = message.split_at(message.find(' ').unwrap_or(message.len()));
    match aliases.get(command) {
        Some(alias) => format!("{alias}{suffix}"),
        None => message.to_owned(),
    }
}

#[async_trait]
impl Management for Console {
    async fn query(&self, query: Query) -> WebResult<Value> {
        match query {
            Query::Status => self.read("status").await,
            Query::Health => self.read("health").await,
            Query::Commands => self.commands().await,
            Query::LocalPlugins => {
                let mut plugins = self.read("plugins").await?;
                let rows = plugins.as_array_mut().ok_or(ManagementError::Unavailable)?;
                for row in rows {
                    let name = row["name"].as_str().ok_or(ManagementError::Unavailable)?;
                    let family = match row["family"].as_str() {
                        Some("native") => "pm",
                        Some("legacy") => "legacy",
                        _ => continue,
                    };
                    row["selector"] = format!("{family}:{name}").into();
                }
                Ok(plugins)
            }
            Query::RemotePlugins => self.read("catalog.list").await,
            Query::Aliases => {
                let rows: Vec<_> = self
                    .aliases()
                    .await?
                    .into_iter()
                    .map(|(command, alias)| Alias { command, alias })
                    .collect();
                Ok(json!(rows))
            }
            Query::TestAlias { message } => Ok(Value::String(preview_alias(
                &self.aliases().await?,
                &message,
            ))),
            Query::Groups => self.read("groups").await,
            Query::Log { lines } => pagermaid_web::instance_log_tail(self.runtime.root(), lines)
                .await
                .map(Value::String)
                .map_err(|_| ManagementError::Unavailable),
        }
    }

    async fn apply(&self, change: Change) -> WebResult<()> {
        let (operation, params) = match change {
            Change::SetLocalPlugin { plugin, enabled } => {
                ("plugin.set", json!({"name": plugin, "enabled": enabled}))
            }
            Change::RemoveLocalPlugin { plugin } => ("plugin.remove", json!({"name": plugin})),
            Change::SetRemotePlugin { plugin, installed } => (
                if installed {
                    "catalog.install"
                } else {
                    "catalog.remove"
                },
                json!({"name": plugin}),
            ),
            Change::ReplaceAliases(items) => {
                let aliases: BTreeMap<_, _> = items
                    .into_iter()
                    .map(|row| (row.command, row.alias))
                    .collect();
                ("aliases.set", json!({"aliases": aliases}))
            }
            Change::SetGroupIgnored { id, ignored } => {
                ("group.set", json!({"id": id, "ignored": ignored}))
            }
            Change::ClearIgnoredGroups => ("groups.clear", json!({})),
            Change::Reload => ("reload", json!({})),
            Change::Restart => ("restart", json!({})),
            Change::Update => return Err(ManagementError::Unsupported),
        };
        self.runtime
            .admin(operation, params)
            .await
            .map(|_| ())
            .map_err(|e| {
                if e.is::<crate::packages::NotInstalled>() {
                    ManagementError::LocalPluginNotFound
                } else {
                    ManagementError::Rejected("The application could not apply this change")
                }
            })
    }

    async fn login(&self, step: LoginStep) -> WebResult<LoginState> {
        let (operation, params) = match step {
            LoginStep::Phone(phone) => ("phone", json!({"phone": phone})),
            LoginStep::Code(code) => ("code", json!({"code": code})),
            LoginStep::Password(password) => ("password", json!({"password": password})),
            LoginStep::Qr => ("qr", json!({})),
            LoginStep::PasskeyOptions => ("passkey_options", Value::Null),
            LoginStep::Passkey(credential) => ("passkey", json!(credential)),
        };
        // The same account is used by interactive login and the update loop.
        // SDK errors can contain request data; never format them for HTTP or logs.
        let mut result = self
            .account
            .login(operation, params)
            .await
            .map_err(|error| {
                if matches!(operation, "passkey_options" | "passkey") {
                    if let Some(pagermaid_telegram::TransportError::Invalid(message)) =
                        error.downcast_ref()
                    {
                        return ManagementError::Rejected(message);
                    }
                }
                ManagementError::Rejected(
                    "Telegram sign-in failed. Check the current login step and try again.",
                )
            })?;
        match result["state"].as_str() {
            Some("authorized") if operation == "qr" || result["already_authorized"] == true => {
                Ok(LoginState::AlreadyAuthorized)
            }
            Some("passkey_options")
                if operation == "passkey_options" && result["options"].is_object() =>
            {
                Ok(LoginState::PasskeyOptions(result["options"].take()))
            }
            Some("authorized") => Ok(LoginState::Authorized),
            Some("qr") => result["url"]
                .as_str()
                .map(|url| LoginState::Qr(url.to_owned()))
                .ok_or(ManagementError::Unavailable),
            Some("code_sent") => Ok(LoginState::CodeSent),
            Some("password_required") => Ok(LoginState::PasswordRequired {
                hint: result["hint"].as_str().unwrap_or_default().to_owned(),
            }),
            Some("expired") => Ok(LoginState::Expired),
            _ => Err(ManagementError::Unavailable),
        }
    }
}

#[derive(Default, Deserialize)]
struct FileConfig {
    web_interface: Option<Value>,
}

fn setting(section: &Value, key: &str, variable: &str, fallback: &str) -> Result<String> {
    match env::var(variable) {
        Ok(value) => return Ok(value),
        Err(env::VarError::NotUnicode(_)) => bail!("{variable} must be UTF-8"),
        Err(env::VarError::NotPresent) => {}
    }
    match &section[key] {
        Value::Null => Ok(fallback.to_owned()),
        Value::String(value) => Ok(value.clone()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Number(value) => Ok(value.to_string()),
        _ => bail!("invalid web_interface.{key} in data/config.yml"),
    }
}

fn enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "yes" | "y" | "true" | "t" | "on" | "1"
    )
}

// Legacy web clients receive a numeric release code (1.5.14 -> 1514).
fn release_code() -> Result<u32> {
    let major: u32 = env!("CARGO_PKG_VERSION_MAJOR").parse()?;
    let minor: u32 = env!("CARGO_PKG_VERSION_MINOR").parse()?;
    let patch: u32 = env!("CARGO_PKG_VERSION_PATCH").parse()?;
    Ok(major * 1000 + minor * 100 + patch)
}

pub async fn serve(root: &Path, runtime: Arc<Runtime>, login: Arc<dyn Login>) -> Result<()> {
    let path = root.join("data/config.yml");
    let file: FileConfig = match tokio::fs::read(&path).await {
        Ok(bytes) => {
            serde_yaml_ng::from_slice(&bytes).map_err(|_| anyhow!("invalid data/config.yml"))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => FileConfig::default(),
        Err(e) => return Err(e).context("read data/config.yml"),
    };
    let section = file.web_interface.unwrap_or(Value::Null);
    if !enabled(&setting(&section, "enable", "WEB_ENABLE", "false")?) {
        return Ok(());
    }
    let host = setting(&section, "host", "WEB_HOST", "127.0.0.1")?;
    let host = host
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(&host);
    let port: u16 = setting(&section, "port", "WEB_PORT", "3333")?
        .parse()
        .context("invalid WEB_PORT")?;
    let key = setting(&section, "secret_key", "WEB_SECRET_KEY", "secret_key")?;
    validate_bind_host(host, &key)?;
    let origins = match &section["origins"] {
        Value::Null => vec!["*".to_owned()],
        origins => serde_json::from_value(origins.clone())
            .map_err(|_| anyhow!("web_interface.origins must be a list of origins"))?,
    };
    let secure_cookies = enabled(&setting(
        &section,
        "secure_cookies",
        "WEB_SECURE_COOKIES",
        "false",
    )?);
    let listener = TcpListener::bind((host, port))
        .await
        .context("bind the RustMaid web listener")?;
    serve_bound(listener, runtime, login, key, origins, secure_cookies).await
}

async fn serve_bound(
    listener: TcpListener,
    runtime: Arc<Runtime>,
    login: Arc<dyn Login>,
    key: String,
    origins: Vec<String>,
    secure_cookies: bool,
) -> Result<()> {
    let credential_required = !key.is_empty();
    let mut config = WebConfig::new(key, release_code()?);
    config.allowed_origins = origins;
    config.secure_cookies = secure_cookies;
    let shutdown = Arc::clone(&runtime);
    let backend = Arc::new(Console {
        runtime,
        account: login,
    });
    let routes = pagermaid_web::router(&listener, backend, config)?;
    // Keyless loopback mode relies on the actual HTTP connection. A worker
    // cannot attest a browser's address. Publish only a credential-checked console.
    let relay = Arc::new(pagermaid_web::LegacyConsole::new(routes.clone()));
    if credential_required {
        shutdown
            .web_console
            .set(Arc::downgrade(&relay))
            .map_err(|_| anyhow!("Web console already running"))?;
    }
    pagermaid_web::serve_routes(listener, routes, async move {
        shutdown.stopping().await;
    })
    .await?;
    drop(relay);
    Ok(())
}

#[cfg(test)]
mod tests;
