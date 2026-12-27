//! HTTP adapter for the running instance. The application owns its Telegram
//! challenges, plugin generations, storage and policy.

use std::{collections::BTreeMap, env, io, path::Path, sync::Arc};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use pagermaid_services::i18n::Catalog;
use pagermaid_web::{
    validate_bind_host, Alias, Change, LoginState, LoginStep, Management, ManagementError, Query,
    Relogin, WebConfig, WebResult,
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

    async fn commands(&self, language: Option<String>) -> WebResult<Value> {
        let (mut data, aliases) = tokio::try_join!(self.read("help"), self.aliases())?;
        if let Some(language) = language {
            if !supported_language(&language) {
                return Err(ManagementError::Rejected("Unsupported language"));
            }
            data = self.localize_commands(data, language).await?;
        }
        let mut commands = BTreeMap::new();
        for mut row in data
            .as_array_mut()
            .ok_or(ManagementError::Unavailable)?
            .drain(..)
        {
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
            let mut registration: pagermaid_router::Registration =
                serde_json::from_value(row.clone()).map_err(|_| ManagementError::Unavailable)?;
            registration.builtin = crate::contract::is_builtin(&registration.plugin);
            let rank = registration.command_precedence();
            let key = spelling.to_ascii_lowercase();
            row["command"] = spelling.into();
            if row["use"].is_null() && row["description"].is_string() {
                row["use"] = row["description"].clone();
            }
            if commands.get(&key).is_none_or(|(best, _)| rank < *best) {
                commands.insert(key, (rank, row));
            }
        }
        Ok(Value::Array(
            commands.into_values().map(|(_, row)| row).collect(),
        ))
    }

    async fn localize_commands(&self, mut data: Value, language: String) -> WebResult<Value> {
        let root = self.runtime.root().to_owned();
        tokio::task::spawn_blocking(move || -> WebResult<Value> {
            let catalog = Catalog::load(&root, Some(&language));
            let localized = crate::application::builtin_rows(&catalog);
            localize_builtin_rows(&mut data, &localized)?;
            Ok(data)
        })
        .await
        .map_err(|_| ManagementError::Unavailable)?
    }
}

type CommandKey = (String, String, String, Option<String>);

fn supported_language(language: &str) -> bool {
    crate::setup::LANGUAGES.contains(&language)
}

fn command_key(row: &Value) -> Option<CommandKey> {
    Some((
        row["plugin"].as_str()?.to_owned(),
        row["handler"].as_str()?.to_owned(),
        row["command"].as_str()?.to_owned(),
        row["parent"]
            .as_str()
            .or_else(|| row["__parent_command"].as_str())
            .map(str::to_owned),
    ))
}

fn localize_builtin_rows(data: &mut Value, localized: &[Value]) -> WebResult<()> {
    let translations: BTreeMap<_, _> = localized
        .iter()
        .filter_map(|row| command_key(row).map(|key| (key, row)))
        .collect();
    let rows = data.as_array_mut().ok_or(ManagementError::Unavailable)?;
    for row in rows {
        let Some(plugin) = row["plugin"].as_str() else {
            continue;
        };
        if !crate::contract::is_builtin(plugin) {
            continue;
        }
        let Some(source) = command_key(row).and_then(|key| translations.get(&key)) else {
            continue;
        };
        for field in ["description", "parameters"] {
            if source[field].is_string() {
                row[field] = source[field].clone();
            }
        }
    }
    Ok(())
}

fn change_error(error: anyhow::Error) -> ManagementError {
    if error.is::<crate::packages::NotInstalled>() {
        ManagementError::LocalPluginNotFound
    } else {
        ManagementError::Rejected("The application could not apply this change")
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
    async fn language(&self) -> Option<String> {
        self.runtime
            .configured_language()
            .await
            .filter(|name| supported_language(name))
    }

    async fn localized_commands(&self, language: &str) -> WebResult<Value> {
        self.commands(Some(language.to_owned())).await
    }

    async fn query(&self, query: Query) -> WebResult<Value> {
        match query {
            Query::Status => self.read("status").await,
            Query::Health => self.read("health").await,
            Query::Commands => self.commands(None).await,
            Query::LocalPlugins => self.read("plugins").await,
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
            Change::Update => {
                // Only the listener with a nonempty authentication key publishes this handle.
                if self
                    .runtime
                    .web_console
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .is_none()
                {
                    return Err(ManagementError::Rejected(
                        "Set a Web secret key to authorize RustMaid updates",
                    ));
                }
                return self
                    .runtime
                    .admin("update", json!({}))
                    .await
                    .map(|_| ())
                    .map_err(|error| {
                        self.runtime.record(format!("RustMaid update: {error:#}"));
                        ManagementError::Rejected(crate::self_update::public_error(&error))
                    });
            }
        };
        self.runtime
            .admin(operation, params)
            .await
            .map(|_| ())
            .map_err(change_error)
    }

    async fn search_plugins(&self, query: &str) -> WebResult<Value> {
        self.runtime
            .admin("catalog.search", json!({"query":query}))
            .await
            .map_err(|_| ManagementError::Rejected("Unable to search the plugin catalog"))
    }

    async fn show_plugin(&self, plugin: &str) -> WebResult<Value> {
        self.runtime
            .admin("catalog.show", json!({"name":plugin}))
            .await
            .map_err(|_| ManagementError::Unavailable)
    }

    async fn update_plugin(&self, plugin: &str) -> WebResult<()> {
        self.runtime
            .admin("catalog.update", json!({"name":plugin}))
            .await
            .map(|_| ())
            .map_err(change_error)
    }

    async fn plugin_setting(
        &self,
        plugin: &str,
        key: &str,
        value: Option<&str>,
        unset: bool,
    ) -> WebResult<Value> {
        self.runtime.manage_plugin_setting(plugin.to_owned(), key.to_owned(), value.map(str::to_owned), unset)
            .await.map_err(|error| {
                if error.is::<crate::packages::NotInstalled>() {
                    ManagementError::LocalPluginNotFound
                } else {
                    ManagementError::Rejected("Cannot access this setting. Check the key, plugin permissions and storage limits.")
                }
            })
    }

    async fn legacy_remote_plugins(&self) -> WebResult<Value> {
        // The v1 worker model accepts numeric versions and historical feed records.
        crate::catalog_admin::request(self.runtime.root(), "catalog.list", json!({}))
            .await
            .map_err(|_| ManagementError::Unavailable)
    }

    async fn relogin(&self, request: Relogin) -> WebResult<LoginState> {
        let runtime = self.runtime.clone();
        let account = self.account.clone();
        // A disconnected browser must not interrupt an accepted switch between
        // stopping the old pump and restarting the instance.
        tokio::spawn(async move {
            let passkey = matches!(
                &request,
                Relogin::Start {
                    step: LoginStep::PasskeyOptions,
                    ..
                } | Relogin::Step {
                    step: LoginStep::Passkey(_),
                    ..
                }
            );
            let state = account
                .relogin(request)
                .await
                .map_err(|e| login_error(e, passkey))?;
            if matches!(state, LoginState::Restarting { .. }) {
                runtime
                    .admin("restart", json!({}))
                    .await
                    .map_err(|_| ManagementError::Unavailable)?;
            }
            Ok(state)
        })
        .await
        .map_err(|_| ManagementError::Unavailable)?
    }

    async fn login(&self, step: LoginStep) -> WebResult<LoginState> {
        let (operation, params) = login_params(step);
        // The same account is used by interactive login and the update loop.
        // SDK errors can contain request data; never format them for HTTP or logs.
        let mut result = self
            .account
            .login(operation, params)
            .await
            .map_err(|error| {
                login_error(error, matches!(operation, "passkey_options" | "passkey"))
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

pub(crate) fn login_params(step: LoginStep) -> (&'static str, Value) {
    match step {
        LoginStep::Phone(phone) => ("phone", json!({"phone": phone})),
        LoginStep::Code(code) => ("code", json!({"code": code})),
        LoginStep::Password(password) => ("password", json!({"password": password})),
        LoginStep::Qr => ("qr", json!({})),
        LoginStep::PasskeyOptions => ("passkey_options", Value::Null),
        LoginStep::Passkey(credential) => ("passkey", json!(credential)),
    }
}

fn login_error(error: anyhow::Error, passkey: bool) -> ManagementError {
    if passkey {
        if let Some(pagermaid_telegram::TransportError::Invalid(message)) = error.downcast_ref() {
            return ManagementError::Rejected(message);
        }
    }
    ManagementError::Rejected(
        "Telegram sign-in failed. Check the current login step and try again.",
    )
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
    let v = semver::Version::parse(pagermaid_model::VERSION)?;
    let code = u128::from(v.major) * 1000 + u128::from(v.minor) * 100 + u128::from(v.patch);
    Ok(u32::try_from(code)?)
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
    let configured_loopback = validate_bind_host(host, "").is_ok();
    serve_bound(
        listener,
        runtime,
        login,
        key,
        origins,
        secure_cookies,
        configured_loopback,
    )
    .await
}

pub(crate) async fn serve_bound(
    listener: TcpListener,
    runtime: Arc<Runtime>,
    login: Arc<dyn Login>,
    key: String,
    origins: Vec<String>,
    secure_cookies: bool,
    configured_loopback: bool,
) -> Result<()> {
    let credential_required = !key.is_empty();
    // A worker can only reactivate a weak-key bind if both the configured
    // hostname and the supervisor's actual socket are loopback.
    let worker_may_start = key.trim().len() >= 32
        || (configured_loopback && listener.local_addr()?.ip().to_canonical().is_loopback());
    let mut config = WebConfig::new(key, release_code()?);
    config.allowed_origins = origins;
    config.secure_cookies = secure_cookies;
    let backend = Arc::new(Console {
        runtime: runtime.clone(),
        account: login.clone(),
    });
    let routes = pagermaid_web::router(&listener, backend, config)?;
    // Keyless loopback mode relies on the actual HTTP connection. A worker
    // cannot attest a browser's address. Publish only a credential-checked console.
    let relay =
        credential_required.then(|| Arc::new(pagermaid_web::LegacyConsole::new(routes.clone())));
    runtime
        .serve_web(
            || pagermaid_web::web_lifecycle::ConsoleListener::new(listener, routes),
            relay,
            worker_may_start,
            login.as_ref(),
        )
        .await
}

#[cfg(test)]
mod tests;
