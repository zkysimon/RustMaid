#[cfg(test)]
mod lifecycle_tests;
mod relogin;
mod session;
mod terminal_qr;

use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use fs2::FileExt;
use pagermaid_model::{Action, Event};
use pagermaid_telegram::{
    import_legacy_sessions, prompt_login_input, Account as Telegram, AccountConfig, AccountSession,
    LoginState, TransportError,
};
use serde_json::{json, Value};
use tokio::{
    sync::{mpsc, oneshot, watch, RwLock},
    task::JoinHandle,
};

use crate::{application::Login, health::Health, transport::Transport};
use session::{LiveSession, Session};

struct Settings {
    telegram: AccountConfig,
    language: Option<String>,
    bot_token: Option<String>,
    phone: Option<String>,
    web_login: bool,
    qr_login: bool,
}

impl Settings {
    fn load(data: &Path) -> Result<Self> {
        let bytes = std::fs::read(data.join("config.yml")).context("read data/config.yml")?;
        let config: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&bytes)
            .map_err(|_| anyhow!("Invalid YAML in data/config.yml"))?;
        Self::from_sources(data, &config, |key| std::env::var(key).ok())
    }

    fn from_sources(
        data: &Path,
        config: &serde_yaml_ng::Value,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let option = |name: &str, key: &str| {
            env(name)
                .or_else(|| match config.get(key)? {
                    serde_yaml_ng::Value::String(s) => Some(s.clone()),
                    serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
                    serde_yaml_ng::Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                })
                .filter(|s| !s.trim().is_empty())
        };
        let flag = |env: &str, key: &str| {
            option(env, key).is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes" | "on" | "t" | "y"
                )
            })
        };
        // PagerMaid's public application credentials are the existing installation default.
        let id = option("API_ID", "api_id")
            .and_then(|s| s.trim().parse::<i32>().ok())
            .filter(|id| *id > 0);
        let hash = option("API_HASH", "api_hash").filter(|s| s != "HASH_HERE");
        let (id, hash) = id
            .zip(hash)
            .unwrap_or_else(|| (21724, "3e0cb5efcd52300aec5994fdfc5bdc16".into()));
        let mut telegram = AccountConfig::new(data.join("pagermaid-rust.session"), id, hash);
        telegram.use_ipv6 = flag("PGM_IPV6", "ipv6");
        if let Some(addr) = option("PGM_PROXY_ADDRESS", "proxy_addr") {
            let port =
                option("PGM_PROXY_PORT", "proxy_port").context("SOCKS5 proxy port is missing")?;
            let port: u16 = port.parse().context("invalid SOCKS5 proxy port")?;
            let host = if addr.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{addr}]")
            } else {
                addr
            };
            telegram.socks5_proxy = Some(format!("socks5://{host}:{port}"));
        } else if option("PGM_PROXY_HTTP_ADDRESS", "http_addr").is_some() {
            bail!(
                "Telegram transport supports SOCKS5 proxies; configure proxy_addr and proxy_port"
            );
        }
        telegram.session_string = env("STRING_SESSION").filter(|s| !s.is_empty());
        Ok(Self {
            telegram,
            language: option("PGM_LANGUAGE", "application_language"),
            bot_token: option("BOT_TOKEN", "bot_token"),
            phone: option("PHONE_NUMBER", "phone_number"),
            web_login: flag("WEB_LOGIN", "web_login"),
            qr_login: flag("QRCODE_LOGIN", "qrcode_login"),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Phase {
    Initial,
    Connected(i64),
    Paused(Option<i64>),
    LoggedOut,
    Unauthorized,
    CodeSent,
    Passkey,
    Qr { url: String, expires: i32 },
    Password { hint: Option<String> },
    Active(i64),
    Closed,
}

impl Phase {
    fn json(&self) -> Value {
        match self {
            Self::Initial | Self::Unauthorized | Self::Passkey => {
                json!({"state":"unauthorized","authorized":false})
            }
            Self::CodeSent => json!({"state":"code_sent","authorized":false}),
            Self::Qr { url, expires } => {
                json!({"state":"qr","url":url,"expires":expires,"authorized":false})
            }
            Self::Password { hint } => {
                json!({"state":"password_required","hint":hint,"authorized":false})
            }
            Self::Active(id) => json!({"state":"authorized","authorized":true,"self_id":id}),
            Self::Connected(id) => json!({"state":"connected","authorized":true,"self_id":id}),
            Self::Paused(_) | Self::LoggedOut => json!({"state":"disconnected","authorized":false}),
            Self::Closed => json!({"state":"closed","authorized":false}),
        }
    }

    fn owner(&self) -> Option<i64> {
        match *self {
            Self::Connected(id) | Self::Active(id) => Some(id),
            Self::Paused(owner) => owner,
            _ => None,
        }
    }

    fn connected(&self) -> bool {
        !matches!(
            self,
            Self::Initial | Self::Paused(_) | Self::LoggedOut | Self::Closed
        )
    }

    // Login URLs and password hints belong only to the interactive login endpoint.
    fn status(&self) -> Value {
        let state = match self {
            Self::Initial => "disconnected",
            Self::Paused(_) => "paused",
            Self::Unauthorized
            | Self::Passkey
            | Self::CodeSent
            | Self::Qr { .. }
            | Self::Password { .. } => "unauthorized",
            Self::Connected(_) => "connected",
            Self::Active(_) => "running",
            Self::LoggedOut => "logged_out",
            Self::Closed => "closed",
        };
        json!({"state":state, "connected":self.connected(), "authorized":self.owner().is_some(),
            "initialized":matches!(self, Self::Active(_)), "self_id":self.owner()})
    }
}

struct Pump {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<mpsc::Sender<Event>>>,
}

struct Flow {
    session: Box<dyn Session>,
    // A running pump owns this sender and returns it on an orderly pause.
    // A fatal read error still closes the runtime stream and wakes the dispatcher.
    output: Option<mpsc::Sender<Event>>,
    stream: mpsc::WeakSender<Event>,
    pump: Option<Pump>,
    require_string_auth: bool,
    clear_pending: bool,
    lease: Option<File>,
}

/// The CLI, Web login and all plugin RPCs refer to this same account.
#[derive(Clone)]
pub struct Account {
    flow: Arc<RwLock<Flow>>,
    replacement: Arc<relogin::Replacement>,
    phase: watch::Sender<Phase>,
    catalog: pagermaid_services::i18n::Catalog,
    web_login: bool,
    qr_login: bool,
    phone: Option<String>,
    bot_token: Option<String>,
}

impl Account {
    /// Authorize the persistent session before a background service takes over.
    /// Web login needs the running listener, which an init process does not own.
    pub(crate) async fn authorize_setup(root: &Path) -> Result<bool> {
        let data = root.join("data");
        let settings = Settings::load(&data)?;
        if settings.web_login {
            return Ok(false);
        }
        let (account, _events) = Self::from_settings(&data, settings).await?;
        let login = account
            .authorize()
            .await
            .and_then(|()| account.active_owner());
        let closed = tokio::time::timeout(Duration::from_secs(15), account.close()).await;
        login?;
        closed.context("Telegram shutdown timed out after login")??;
        Ok(true)
    }

    pub async fn connect(root: &Path) -> Result<(Arc<Self>, mpsc::Receiver<Event>)> {
        let data = root.join("data");
        let settings = Settings::load(&data)?;
        Self::from_settings(&data, settings).await
    }

    async fn from_settings(
        data: &Path,
        settings: Settings,
    ) -> Result<(Arc<Self>, mpsc::Receiver<Event>)> {
        // Share the file lock with the previous Python runtime as well as other Rust callers.
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data.join(".pagermaid-session.lock"))
            .context("open the Telegram session directory lock")?;
        FileExt::try_lock_exclusive(&lease)
            .context("another client is using this Telegram session directory")?;
        let string_session = settings.telegram.session_string.is_some();
        if !string_session {
            import_legacy_sessions(data, &settings.telegram.session_path)
                .await
                .context("import the existing PagerMaid Telegram session")?;
        }
        let replacement = relogin::Replacement::new(&settings.telegram);
        let source = AccountSession::new(settings.telegram)?;
        let session = LiveSession::open(source).await?;
        let catalog = pagermaid_services::i18n::Catalog::load(
            data.parent().unwrap_or(data),
            settings.language.as_deref(),
        );
        let (output, events) = mpsc::channel(128);
        let account = Self {
            replacement: Arc::new(replacement),
            flow: Arc::new(RwLock::new(Flow {
                session: Box::new(session),
                stream: output.downgrade(),
                output: Some(output),
                pump: None,
                require_string_auth: string_session,
                clear_pending: false,
                lease: Some(lease),
            })),
            phase: watch::channel(Phase::Initial).0,
            catalog,
            web_login: settings.web_login,
            qr_login: settings.qr_login,
            bot_token: settings.bot_token,
            phone: settings.phone,
        };
        Ok((Arc::new(account), events))
    }

    pub(crate) fn active_owner(&self) -> Result<i64> {
        match self.phase() {
            Phase::Active(owner) => Ok(owner),
            _ => bail!("account is not active"),
        }
    }

    pub(crate) async fn identity_label(&self) -> Result<String> {
        let mut flow = self.flow.write().await;
        flow.session.identity_label().await
    }

    fn phase(&self) -> Phase {
        self.phase.borrow().clone()
    }

    pub(crate) fn login_text<'a>(&'a self, key: &str, fallback: &'a str) -> &'a str {
        self.catalog.text(key, fallback)
    }

    async fn choose_terminal_login_method(
        &self,
        ask: &mut impl AsyncFnMut(&str, bool) -> std::io::Result<String>,
    ) -> Result<bool> {
        loop {
            let choice = ask(
                self.login_text(
                    "account_login_method",
                    "Choose Telegram sign-in method (1: QR code, 2: phone): ",
                ),
                false,
            )
            .await?;
            match choice.trim() {
                "1" => return Ok(true),
                "2" => return Ok(false),
                _ => eprintln!(
                    "{}",
                    self.login_text(
                        "account_login_method_invalid",
                        "Please choose 1 for QR code or 2 for phone.",
                    )
                ),
            }
        }
    }

    fn publish(&self, phase: Phase) {
        self.phase.send_if_modified(|current| {
            if *current == phase {
                return false;
            }
            *current = phase;
            true
        });
    }

    async fn start(&self, flow: &mut Flow) -> Result<()> {
        if matches!(self.phase(), Phase::Active(_)) {
            return Ok(());
        }
        let output = flow
            .output
            .as_ref()
            .context("Telegram update stream is closed")?;
        match flow.session.start(output.clone()).await {
            Ok((id, pump)) => {
                flow.output = None;
                flow.pump = Some(pump);
                self.publish(Phase::Active(id));
                Ok(())
            }
            Err(error) => {
                // The sender may have consumed its one update receiver during setup.
                self.publish(Phase::Paused(None));
                flow.session.disconnect().await?;
                Err(error)
            }
        }
    }

    async fn pause(&self, flow: &mut Flow, phase: Phase) -> Result<()> {
        let checkpoint = match &mut flow.pump {
            Some(pump) => {
                if let Some(stop) = pump.stop.take() {
                    let _ = stop.send(());
                }
                (&mut pump.task)
                    .await
                    .context("Telegram update task")
                    .and_then(|result| match result {
                        Ok(output) => {
                            flow.output = Some(output);
                            Ok(())
                        }
                        // An outstanding updates RPC can observe revocation before the
                        // auth.logOut response reaches the caller.
                        Err(error)
                            if phase == Phase::LoggedOut
                                && error
                                    .downcast_ref::<TransportError>()
                                    .and_then(TransportError::rpc_error)
                                    .is_some_and(|rpc| rpc.code == 401) =>
                        {
                            Ok(())
                        }
                        Err(error) => Err(error),
                    })
            }
            None => Ok(()),
        };
        flow.pump = None;
        let closed = flow.session.disconnect().await;
        self.publish(phase);
        checkpoint.and(closed)
    }

    async fn clear_logout(&self, flow: &mut Flow) -> Result<()> {
        if flow.clear_pending {
            flow.session.clear().await?;
            flow.clear_pending = false;
        }
        Ok(())
    }

    /// Open the selected session if necessary and verify its current owner with Telegram.
    async fn probe(&self, flow: &mut Flow) -> Result<()> {
        self.clear_logout(flow).await?;
        let previous = self.phase();
        if flow
            .pump
            .as_ref()
            .is_some_and(|pump| pump.task.is_finished())
        {
            self.pause(flow, Phase::Paused(previous.owner())).await?;
        }
        match flow.session.probe().await {
            Ok(Some(id)) if previous.owner().is_some_and(|owner| owner != id) => {
                self.pause(flow, Phase::Paused(previous.owner())).await?;
                bail!("Telegram returned a different account than the previous session owner");
            }
            Ok(Some(id)) if self.phase() == Phase::Active(id) => {}
            Ok(Some(id)) => {
                self.publish(Phase::Connected(id));
            }
            Ok(None) => {
                if flow.pump.is_some() || flow.require_string_auth {
                    self.pause(flow, Phase::Paused(None)).await?;
                } else if !matches!(
                    previous,
                    Phase::CodeSent | Phase::Password { .. } | Phase::Qr { .. } | Phase::Passkey
                ) {
                    self.publish(Phase::Unauthorized);
                }
                ensure!(
                    !flow.require_string_auth,
                    "The supplied STRING_SESSION is no longer authorized"
                );
            }
            Err(error) => {
                self.pause(flow, Phase::Paused(None)).await?;
                return Err(error);
            }
        }
        Ok(())
    }

    /// The application and SDK share this lock, session directory lease and update stream.
    async fn lifecycle(&self, operation: &str) -> Result<Value> {
        let mut flow = self.flow.write().await;
        let phase = self.phase();
        if operation == "account.status" && !phase.connected() && phase != Phase::Initial {
            return Ok(phase.status());
        }
        ensure!(phase != Phase::Closed, "Telegram account is closed");
        match operation {
            "account.status" | "account.connect" => self.probe(&mut flow).await?,
            "account.start" => {
                self.probe(&mut flow).await?;
                if matches!(self.phase(), Phase::Connected(_)) {
                    self.start(&mut flow).await?;
                }
            }
            "account.disconnect" => {
                if !matches!(phase, Phase::Paused(_) | Phase::LoggedOut) {
                    self.pause(&mut flow, Phase::Paused(phase.owner())).await?;
                }
            }
            "account.logout" => {
                if phase != Phase::LoggedOut {
                    ensure!(
                        phase.connected(),
                        "Connect the Telegram account before logging out"
                    );
                    // Keep the dispatcher alive if an update read sees revocation while
                    // auth.logOut is in flight. A rejected logout leaves the pump in control.
                    let output = flow.stream.upgrade();
                    flow.session.logout().await?;
                    flow.output = output;
                    flow.clear_pending = true;
                    flow.require_string_auth = false;
                    let stopped = self.pause(&mut flow, Phase::LoggedOut).await;
                    let cleared = self.clear_logout(&mut flow).await;
                    stopped.and(cleared)?;
                } else {
                    self.clear_logout(&mut flow).await?;
                }
            }
            _ => bail!("Unsupported Telegram account operation"),
        }
        Ok(self.phase().status())
    }

    async fn migrate_to_dc(&self, dc: i32) -> Result<Value> {
        let mut flow = self.flow.write().await;
        ensure!(
            matches!(
                self.phase(),
                Phase::Initial
                    | Phase::Unauthorized
                    | Phase::Qr { .. }
                    | Phase::Paused(None)
                    | Phase::LoggedOut
            ),
            "Direct DC migration requires an unauthorized QR login session"
        );
        self.probe(&mut flow).await?;
        ensure!(
            matches!(self.phase(), Phase::Unauthorized | Phase::Qr { .. }),
            "Direct DC migration requires an unauthorized QR login session"
        );
        let address = flow.session.migrate_to_dc(dc).await?;
        // A cached token belongs to its issuing DC. Re-export on the next poll.
        self.publish(Phase::Unauthorized);
        Ok(json!({"dc_id":dc, "server_address":address.ip().to_string(), "port":address.port()}))
    }

    pub async fn track_connection(&self, health: &Health) {
        let mut changes = self.phase.subscribe();
        loop {
            health.set_connected(changes.borrow_and_update().connected());
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// Resume the saved authorization, or drive login through the configured UI.
    pub async fn authorize(&self) -> Result<()> {
        use std::io::IsTerminal;
        self.authorize_with(std::io::stdin().is_terminal(), prompt_login_input, |url| {
            self.show_terminal_qr(url)
        })
        .await
    }

    async fn authorize_with(
        &self,
        interactive: bool,
        mut ask: impl AsyncFnMut(&str, bool) -> std::io::Result<String>,
        mut show_qr: impl FnMut(&str) -> Result<Option<(usize, usize)>>,
    ) -> Result<()> {
        let mut changes = self.phase.subscribe();
        self.login("status", Value::Null).await?;
        if matches!(self.phase(), Phase::Active(_)) {
            return Ok(());
        }
        if let Some(token) = &self.bot_token {
            self.login("bot", json!({"token":token})).await?;
            return Ok(());
        }
        if self.web_login {
            eprintln!(
                "{}",
                self.login_text(
                    "account_login_web_wait",
                    "Waiting for Telegram sign-in through the web interface.",
                )
            );
        }
        use std::io::IsTerminal;
        let mut configured_phone = self.phone.as_deref();
        let mut shown_qr = None;
        let mut use_qr = self.qr_login
            || (!self.web_login
                && configured_phone.is_none()
                && interactive
                && matches!(self.phase(), Phase::Initial | Phase::Unauthorized)
                && self.choose_terminal_login_method(&mut ask).await?);
        loop {
            let phase = self.phase();
            match phase {
                Phase::Active(_) => return Ok(()),
                Phase::Closed => bail!("Telegram login closed"),
                Phase::Paused(_) | Phase::LoggedOut | Phase::Passkey => changes.changed().await?,
                Phase::Connected(_) => {
                    self.login("status", Value::Null).await?;
                }
                Phase::Qr { ref url, .. } if self.web_login || use_qr => {
                    if !self.web_login && shown_qr.as_ref() != Some(url) {
                        if let Some((cols, rows)) = show_qr(url)? {
                            let prompt = self.login_text("account_login_qr_resize",
                                "Resize to {cols} columns × {rows} rows and press Enter, or enter 2 for phone login: ")
                                .replace("{cols}", &cols.to_string()).replace("{rows}", &rows.to_string());
                            if ask(&prompt, false).await?.trim() == "2" {
                                use_qr = false;
                            } else {
                                self.login("poll_qr", Value::Null).await?;
                            }
                            continue;
                        }
                        shown_qr = Some(url.clone());
                    }
                    tokio::select! {
                        result = changes.changed() => { result?; }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => { self.login("poll_qr", Value::Null).await?; }
                    }
                }
                _ if self.web_login => changes.changed().await?,
                Phase::Initial | Phase::Unauthorized if use_qr => {
                    ensure!(
                        interactive,
                        "{}",
                        self.login_text(
                            "account_login_qr_terminal_required",
                            "QR sign-in requires an interactive terminal or Web login",
                        )
                    );
                    self.login("qr", Value::Null).await?;
                }
                Phase::Initial | Phase::Unauthorized | Phase::Qr { .. } => {
                    let phone = match configured_phone.take() {
                        Some(phone) => phone.to_owned(),
                        None => {
                            ask(
                                self.login_text(
                                    "account_login_phone",
                                    "Telegram phone number (including country code): ",
                                ),
                                false,
                            )
                            .await?
                        }
                    };
                    if phone.trim().is_empty() {
                        continue;
                    }
                    if let Err(error) = self.login("phone", json!({"phone":phone})).await {
                        let invalid = error
                            .downcast_ref::<TransportError>()
                            .and_then(TransportError::rpc_error)
                            .is_some_and(|e| e.is("PHONE_NUMBER_INVALID"));
                        if !invalid || !interactive {
                            return Err(error);
                        }
                        eprintln!(
                            "{}",
                            self.login_text(
                                "account_login_phone_invalid",
                                "Invalid phone number. Include the country code."
                            )
                        );
                    }
                }
                Phase::CodeSent => {
                    let code = ask(
                        self.login_text("account_login_code", "Telegram sign-in code: "),
                        true,
                    )
                    .await?;
                    if code.trim().is_empty() {
                        continue;
                    }
                    if let Err(error) = self.login("code", json!({"code":code.trim()})).await {
                        let rpc = error
                            .downcast_ref::<TransportError>()
                            .and_then(TransportError::rpc_error);
                        if rpc.is_some_and(|e| {
                            e.is("PHONE_CODE_INVALID")
                                || e.is("PHONE_CODE_EXPIRED")
                                || e.is("EMAIL_VERIFY_CODE_INVALID")
                        }) {
                            eprintln!(
                                "{}",
                                self.login_text(
                                    "account_login_code_rejected",
                                    "Telegram rejected the sign-in code.",
                                )
                            );
                        } else {
                            return Err(error);
                        }
                    }
                }
                Phase::Password { hint } => {
                    if let Some(hint) = hint {
                        if std::io::stderr().is_terminal() {
                            eprintln!(
                                "{} {hint}",
                                self.login_text(
                                    "account_login_password_hint",
                                    "Telegram password hint:",
                                )
                            );
                        }
                    }
                    let password = ask(
                        self.login_text("account_login_password", "Telegram two-factor password: "),
                        true,
                    )
                    .await?;
                    if password.is_empty() {
                        continue;
                    }
                    if self.login("password", json!({"password":password})).await?["state"]
                        == "password_required"
                    {
                        eprintln!(
                            "{}",
                            self.login_text(
                                "account_login_password_rejected",
                                "Telegram rejected the password.",
                            )
                        );
                    }
                }
            }
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.close_checked(None).await.map(drop)
    }

    pub async fn close_for_restore(&self, owner: i64) -> Result<File> {
        self.close_checked(Some(owner))
            .await?
            .context("missing Telegram session lease")
    }

    async fn close_checked(&self, owner: Option<i64>) -> Result<Option<File>> {
        self.replacement.cancel_pending().await;
        let mut flow = self.flow.write().await;
        if let Some(owner) = owner {
            ensure!(
                self.phase() == Phase::Active(owner),
                "recovery owner is no longer active"
            );
        }
        let stopped = self.pause(&mut flow, Phase::Closed).await;
        let cleared = self.clear_logout(&mut flow).await;
        flow.output = None;
        // A retry may still need to reset this database. Keep its lease until that
        // succeeds so a second close cannot clear another process's new session.
        if owner.is_none() && cleared.is_ok() {
            if let Some(lease) = &flow.lease {
                FileExt::unlock(lease).context("release the Telegram session directory lock")?;
            }
            flow.lease = None;
        }
        stopped.and(cleared)?;
        Ok(flow.lease.take())
    }
}

#[async_trait]
impl Transport for Account {
    fn verify_command_owner(&self, owner: i64) -> Result<()> {
        ensure!(
            self.active_owner()? == owner,
            "command owner is no longer active"
        );
        Ok(())
    }

    async fn invoke_as_owner(&self, owner: i64, action: Action) -> Result<Value> {
        let flow = self.flow.read().await;
        ensure!(
            self.phase() == Phase::Active(owner),
            "command owner is no longer active"
        );
        flow.session.execute(action).await
    }

    async fn invoke(&self, action: Action) -> Result<Value> {
        if action.op == "account.migrate_to_dc" {
            let dc = action.extra["dc_id"]
                .as_i64()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 0)
                .context("Invalid Telegram login data center")?;
            let account = self.clone();
            return tokio::spawn(async move { account.migrate_to_dc(dc).await }).await?;
        }
        if matches!(
            action.op.as_str(),
            "account.status"
                | "account.start"
                | "account.connect"
                | "account.disconnect"
                | "account.logout"
        ) {
            // A worker timeout or cancelled caller must not interrupt an accepted logout
            // between Telegram's acknowledgement and the local checkpoint and reset.
            let account = self.clone();
            return tokio::spawn(async move { account.lifecycle(&action.op).await }).await?;
        }
        // Concurrent calls share a read lease; pause/logout drain them before changing the pool.
        let flow = self.flow.read().await;
        ensure!(
            matches!(self.phase(), Phase::Connected(_) | Phase::Active(_)),
            "Telegram account is not authorized"
        );
        flow.session.execute(action).await
    }
}

fn required<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("Missing Telegram login field {key}"))
}

#[async_trait]
impl Login for Account {
    fn active_owner(&self) -> Result<i64> {
        Account::active_owner(self)
    }

    async fn relogin(&self, request: pagermaid_web::Relogin) -> Result<pagermaid_web::LoginState> {
        self.replacement.handle(self, request).await
    }

    async fn login(&self, operation: &str, params: Value) -> Result<Value> {
        let mut flow = self.flow.clone().write_owned().await;
        // Once accepted, finish the transition even if its HTTP caller disconnects
        // while Telegram is consuming a one-time challenge or the update pump starts.
        let account = self.clone();
        let operation = operation.to_owned();
        tokio::spawn(async move { account.login_step(&mut flow, &operation, &params).await })
            .await?
    }
}

impl Account {
    async fn login_step(&self, flow: &mut Flow, operation: &str, params: &Value) -> Result<Value> {
        let mut phase = self.phase();
        ensure!(phase != Phase::Closed, "Telegram account is closed");
        let operation = match operation {
            // A timer queued for an earlier QR challenge must not replace a newer login.
            "poll_qr" if !matches!(phase, Phase::Qr { .. }) => return Ok(phase.json()),
            "poll_qr" => "qr",
            other => other,
        };
        let status = matches!(operation, "status" | "state");
        if phase == Phase::Initial
            || (!status && matches!(phase, Phase::Paused(_) | Phase::LoggedOut))
            || (matches!(operation, "passkey_options" | "qr") && phase == Phase::Unauthorized)
        {
            self.probe(flow).await?;
            phase = self.phase();
        }
        if matches!(phase, Phase::Connected(_)) {
            self.start(flow).await?;
            phase = self.phase();
        }
        if matches!(phase, Phase::Active(_)) {
            let mut state = phase.json();
            if matches!(operation, "passkey_options" | "passkey" | "password") {
                state["already_authorized"] = true.into();
            }
            return Ok(state);
        }
        if status
            || (operation == "qr" && matches!(phase, Phase::Password { .. } | Phase::CodeSent))
            || (matches!(operation, "passkey_options" | "passkey")
                && matches!(phase, Phase::Password { .. }))
        {
            return Ok(phase.json());
        }
        if operation == "passkey" && phase != Phase::Passkey {
            // A stale submission must not clear a newer phone or QR challenge.
            return Ok(json!({"state":"expired","authorized":false}));
        }
        let result = flow.session.login(operation, params).await;
        match result {
            Ok(LoginState::PasskeyOptions(options)) => {
                self.publish(Phase::Passkey);
                return Ok(json!({"state":"passkey_options","authorized":false,"options":options}));
            }
            Ok(LoginState::CodeSent) => self.publish(Phase::CodeSent),
            Ok(LoginState::Qr { url, expires }) => self.publish(Phase::Qr { url, expires }),
            Ok(LoginState::PasswordRequired { hint }) => self.publish(Phase::Password { hint }),
            Ok(LoginState::Authorized) => self.start(flow).await?,
            Ok(LoginState::Expired) => {
                self.publish(Phase::Unauthorized);
                return Ok(json!({"state":"expired","authorized":false}));
            }
            Err(error) => {
                let transport = error.downcast_ref::<TransportError>();
                if matches!(transport, Some(TransportError::InvalidPassword)) {
                    return Ok(phase.json());
                }
                if matches!(operation, "passkey_options" | "passkey")
                    || (operation == "phone" && transport.is_some())
                    || transport
                        .and_then(TransportError::rpc_error)
                        .is_some_and(|e| e.is("PHONE_CODE_EXPIRED"))
                {
                    self.publish(Phase::Unauthorized);
                }
                return Err(error);
            }
        }
        Ok(self.phase().json())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_configuration_honors_environment_and_existing_yaml_shapes() {
        let config = serde_yaml_ng::from_str(
            "api_id: '42'\napi_hash: yaml\nweb_login: False\nproxy_addr: '::1'\nproxy_port: 1080",
        )
        .unwrap();
        let settings = Settings::from_sources(Path::new("data"), &config, |name| match name {
            "API_HASH" => Some("fixture".into()),
            "WEB_LOGIN" => Some("YES".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(settings.telegram.api_id, 42);
        assert_eq!(settings.telegram.api_hash, "fixture");
        assert_eq!(
            settings.telegram.socks5_proxy.as_deref(),
            Some("socks5://[::1]:1080")
        );
        assert!(settings.web_login);
        assert!(settings.telegram.session_string.is_none());
    }

    #[test]
    fn terminal_login_catalog_has_all_supported_locales_and_falls_back_to_english() {
        let root = tempfile::tempdir().unwrap();
        let english = pagermaid_services::i18n::Catalog::load(root.path(), Some("en"));
        for language in ["zh-cn", "zh-tw", "en", "ja"] {
            let catalog = pagermaid_services::i18n::Catalog::load(root.path(), Some(language));
            for key in [
                "account_login_method",
                "account_login_method_invalid",
                "account_login_web_wait",
                "account_login_qr_terminal_required",
                "account_login_qr_open",
                "account_login_phone",
                "account_login_phone_invalid",
                "account_login_qr_resize",
                "account_login_code",
                "account_login_code_rejected",
                "account_login_password_hint",
                "account_login_password",
                "account_login_password_rejected",
            ] {
                assert!(!catalog.text(key, "").is_empty(), "{language}: {key}");
            }
        }
        assert_eq!(
            pagermaid_services::i18n::Catalog::load(root.path(), Some("unsupported"))
                .text("account_login_phone", "fallback"),
            english.text("account_login_phone", "")
        );
    }

    #[tokio::test]
    async fn pending_account_is_exclusive_and_closes_without_network_or_events() {
        let dir = tempfile::tempdir().unwrap();
        let settings =
            || Settings::from_sources(dir.path(), &serde_yaml_ng::Value::Null, |_| None).unwrap();
        let (account, mut events) = Account::from_settings(dir.path(), settings())
            .await
            .unwrap();
        assert!(events.try_recv().is_err());
        let result = Account::from_settings(dir.path(), settings()).await;
        assert!(result.is_err());
        let action = Action {
            op: "send".into(),
            chat_id: 1,
            message_id: None,
            text: "offline".into(),
            extra: Value::Null,
        };
        assert!(account.invoke(action).await.is_err()); // rejected locally, before any RPC
        account.close().await.unwrap();
        assert!(events.recv().await.is_none());
        let (next, _) = Account::from_settings(dir.path(), settings())
            .await
            .unwrap();
        next.close().await.unwrap();
    }
}
