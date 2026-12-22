use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

use grammers_client::{
    client::PasswordToken,
    sender::{
        ConnectionParams, NoRetries, SenderPoolFatHandle, UpdatesConfiguration, UpdatesReceiver,
    },
    session::{
        storages::MemorySession,
        types::{PeerId, PeerInfo, UpdateState, UpdatesState},
        updates::UpdatesLike,
    },
    tl, Client, InvocationError, SenderPool, SignInError,
};
use tokio::{
    sync::{mpsc, Mutex},
    task::JoinHandle,
};

use crate::{session::open_session, AccountHandle, EventReceiver, Result, TransportError};

mod passkey;

pub(crate) type Driver = Arc<Mutex<Option<JoinHandle<()>>>>;

pub(crate) async fn join_driver(driver: &Driver) -> Result<()> {
    let mut slot = driver.lock().await;
    if let Some(task) = slot.as_mut() {
        let result = task.await;
        *slot = None;
        result?;
    }
    Ok(())
}

/// A grammers SQLite session path and the application's Telegram API credentials.
pub struct AccountConfig {
    pub session_path: PathBuf,
    pub api_id: i32,
    pub api_hash: String,
    pub use_ipv6: bool,
    pub socks5_proxy: Option<String>,
    /// A legacy SDK session string has precedence over the session file and stays memory-only.
    pub session_string: Option<String>,
}

impl AccountConfig {
    pub fn new(session_path: impl Into<PathBuf>, api_id: i32, api_hash: impl Into<String>) -> Self {
        Self {
            session_path: session_path.into(),
            api_id,
            api_hash: api_hash.into(),
            use_ipv6: false,
            socks5_proxy: None,
            session_string: None,
        }
    }
}

// Login challenges are only for the requesting console. Avoid exposing them via Debug.
#[derive(PartialEq, Eq)]
pub enum LoginState {
    CodeSent,
    PasskeyOptions(serde_json::Value),
    Qr { url: String, expires: i32 },
    PasswordRequired { hint: Option<String> },
    Authorized,
    Expired,
}

enum Challenge {
    None,
    Code {
        phone: String,
        hash: String,
        email_code: bool,
    },
    Password(Option<PasswordToken>),
    Passkey(passkey::Pending),
    Qr {
        url: String,
        expires: i32,
        seen: usize,
    },
}

/// Login and session setup before the action handle becomes available.
pub struct Account {
    client: Client,
    pool: SenderPoolFatHandle,
    updates: Option<mpsc::Receiver<UpdatesLike>>,
    api_hash: String,
    challenge: Challenge,
    driver: Driver,
    expected_owner: Arc<OnceLock<i64>>,
}

/// Storage and connection settings retained across sender-pool restarts.
pub struct AccountSession {
    config: AccountConfig,
    memory: Option<Arc<MemorySession>>,
    expected_owner: Arc<OnceLock<i64>>,
}

impl AccountSession {
    pub fn new(mut config: AccountConfig) -> Result<Self> {
        if config.api_id <= 0 || config.api_hash.trim().is_empty() {
            return Err(TransportError::Invalid(
                "A positive Telegram API ID and an API hash are required",
            ));
        }
        let data = config
            .session_string
            .take()
            .map(|value| crate::legacy_session::string_session(&value))
            .transpose()?;
        let imported_owner = data.as_ref().and_then(|data| {
            data.peer_infos.values().find_map(|info| match info {
                PeerInfo::User {
                    id,
                    is_self: Some(true),
                    ..
                } => Some(*id),
                _ => None,
            })
        });
        let expected_owner = Arc::new(OnceLock::new());
        if let Some(id) = imported_owner {
            expected_owner.get_or_init(|| id);
        }
        Ok(Self {
            config,
            memory: data.map(|data| Arc::new(MemorySession::from(data))),
            expected_owner,
        })
    }

    /// Open a fresh pool on the retained session after closing the previous pool.
    pub async fn connect(&self) -> Result<Account> {
        let params = ConnectionParams {
            app_version: format!("RustMaid {}", env!("CARGO_PKG_VERSION")),
            retry_policy: Box::new(NoRetries),
            use_ipv6: self.config.use_ipv6,
            proxy_url: self.config.socks5_proxy.clone(),
            ..Default::default()
        };
        let SenderPool {
            runner,
            handle,
            updates,
        } = match &self.memory {
            Some(session) => {
                SenderPool::with_configuration(session.clone(), self.config.api_id, params)
            }
            None => SenderPool::with_configuration(
                Arc::new(open_session(&self.config.session_path).await?),
                self.config.api_id,
                params,
            ),
        };
        if let Some(PeerInfo::User { id, .. }) = handle.session.peer(PeerId::self_user()).await? {
            if *self.expected_owner.get_or_init(|| id) != id {
                return Err(TransportError::Invalid(
                    "The saved Telegram session owner has changed",
                ));
            }
        }
        Ok(Account {
            client: Client::new(handle.clone()),
            pool: handle,
            updates: Some(updates),
            api_hash: self.config.api_hash.clone(),
            challenge: Challenge::None,
            driver: Arc::new(Mutex::new(Some(tokio::spawn(runner.run())))),
            expected_owner: self.expected_owner.clone(),
        })
    }

    /// Clear only the selected storage after Telegram acknowledges logout and the pool stops.
    pub async fn clear_after_logout(&mut self) -> Result<()> {
        if self.memory.is_some() {
            self.memory = Some(Arc::new(MemorySession::default()));
        } else {
            crate::session::clear_session(&self.config.session_path).await?;
        }
        self.expected_owner = Arc::default();
        Ok(())
    }
}

impl Account {
    /// Open or create one local session. Grammers connects to Telegram on the first RPC.
    pub async fn connect(config: AccountConfig) -> Result<Self> {
        AccountSession::new(config)?.connect().await
    }

    /// Revoke the current authorization on Telegram. An RPC rejection leaves the pool open.
    pub async fn logout(&self) -> Result<()> {
        self.client.sign_out().await?;
        Ok(())
    }

    /// Disconnect a pending login without signing the session out.
    pub async fn close(&self) -> Result<()> {
        self.pool.quit();
        join_driver(&self.driver).await
    }

    /// Ask Telegram whether the existing session is authorized (also detects revocation).
    pub async fn is_authorized(&self) -> Result<bool> {
        Ok(self.client.is_authorized().await?)
    }

    pub async fn sign_in_bot(&mut self, token: &str) -> Result<()> {
        self.client.bot_sign_in(token, &self.api_hash).await?;
        self.challenge = Challenge::None;
        Ok(())
    }

    /// Request a sign-in code. A previously authorized number can succeed immediately.
    pub async fn request_code(&mut self, phone: &str) -> Result<LoginState> {
        self.challenge = Challenge::None;
        let phone = phone.trim();
        if phone.is_empty() {
            return Err(TransportError::Invalid(
                "A phone number with country code is required",
            ));
        }
        let request = tl::functions::auth::SendCode {
            phone_number: phone.to_owned(),
            api_id: self.pool.api_id,
            api_hash: self.api_hash.clone(),
            settings: tl::types::CodeSettings {
                allow_flashcall: false,
                current_number: false,
                allow_app_hash: false,
                allow_missed_call: false,
                allow_firebase: false,
                unknown_number: false,
                logout_tokens: None,
                token: None,
                app_sandbox: None,
            }
            .into(),
        };
        let response = match self.client.invoke(&request).await {
            Err(InvocationError::Rpc(error)) if error.code == 303 => {
                let dc = error
                    .value
                    .and_then(|dc| i32::try_from(dc).ok())
                    .filter(|dc| *dc > 0)
                    .ok_or(InvocationError::Rpc(error))?;
                let previous = self.pool.session.home_dc_id()?;
                self.pool.session.set_home_dc_id(dc).await?;
                self.pool.disconnect_from_dc(previous);
                self.client.invoke(&request).await?
            }
            result => result?,
        };
        use tl::enums::auth::{SentCode, SentCodeType};
        match response {
            SentCode::Success(success) => self.complete_login(success.authorization).await,
            SentCode::PaymentRequired(_) => Err(TransportError::Invalid(
                "Telegram requires the official client's payment flow to send a login code",
            )),
            SentCode::Code(sent) => {
                let email_code = match sent.r#type {
                    SentCodeType::SetUpEmailRequired(_) => {
                        return Err(TransportError::Invalid(
                            "Telegram requires setting up a login email in an official client",
                        ))
                    }
                    SentCodeType::FirebaseSms(_) => {
                        return Err(TransportError::Invalid(
                            "Telegram requires official-device verification for this SMS code",
                        ))
                    }
                    SentCodeType::EmailCode(_) => true,
                    _ => false,
                };
                self.challenge = Challenge::Code {
                    phone: phone.to_owned(),
                    hash: sent.phone_code_hash,
                    email_code,
                };
                Ok(LoginState::CodeSent)
            }
        }
    }

    pub async fn sign_in_code(&mut self, code: &str) -> Result<LoginState> {
        let Challenge::Code {
            phone,
            hash,
            email_code,
        } = &self.challenge
        else {
            return Err(TransportError::Invalid("Request a sign-in code first"));
        };
        let request = tl::functions::auth::SignIn {
            phone_number: phone.clone(),
            phone_code_hash: hash.clone(),
            phone_code: (!email_code).then(|| code.trim().to_owned()),
            email_verification: email_code.then(|| {
                tl::types::EmailVerificationCode {
                    code: code.trim().to_owned(),
                }
                .into()
            }),
        };
        let response = self.client.invoke(&request).await;
        self.code_response(response).await
    }

    async fn code_response(
        &mut self,
        response: std::result::Result<tl::enums::auth::Authorization, InvocationError>,
    ) -> Result<LoginState> {
        match response {
            Ok(authorization) => self.complete_login(authorization).await,
            Err(error) if error.is("SESSION_PASSWORD_NEEDED") => self.password_required().await,
            Err(error) => {
                if error.is("PHONE_CODE_EXPIRED") {
                    self.challenge = Challenge::None;
                }
                Err(error.into())
            }
        }
    }

    async fn complete_login(
        &mut self,
        authorization: tl::enums::auth::Authorization,
    ) -> Result<LoginState> {
        let tl::enums::auth::Authorization::Authorization(authorization) = authorization else {
            return Err(TransportError::Invalid(
                "Create the Telegram account in an official client before signing in",
            ));
        };
        self.accept_owner(&authorization.user).await?;
        self.challenge = Challenge::None;
        Ok(LoginState::Authorized)
    }

    async fn password_required(&mut self) -> Result<LoginState> {
        let token = self.password_token().await?;
        let hint = token.hint().map(str::to_owned);
        self.challenge = Challenge::Password(Some(token));
        Ok(LoginState::PasswordRequired { hint })
    }

    /// Ask Telegram for a QR token or finish a token authorized on another device.
    pub async fn qr_login(&mut self) -> Result<LoginState> {
        let seen = self.updates.as_ref().map_or(0, |updates| updates.len());
        if let Challenge::Qr {
            url,
            expires,
            seen: previous,
        } = &self.challenge
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if *previous == seen && i64::from(*expires) > now as i64 {
                return Ok(LoginState::Qr {
                    url: url.clone(),
                    expires: *expires,
                });
            }
        }
        let result = self
            .client
            .invoke(&tl::functions::auth::ExportLoginToken {
                api_id: self.pool.api_id,
                api_hash: self.api_hash.clone(),
                except_ids: Vec::new(),
            })
            .await;
        use tl::enums::auth::LoginToken;
        let result = match result {
            Ok(LoginToken::MigrateTo(migration)) => {
                let old_dc = self.pool.session.home_dc_id()?;
                self.pool.session.set_home_dc_id(migration.dc_id).await?;
                self.pool.disconnect_from_dc(old_dc);
                self.client
                    .invoke(&tl::functions::auth::ImportLoginToken {
                        token: migration.token,
                    })
                    .await
            }
            result => result,
        };
        match result {
            Ok(LoginToken::Token(token)) => {
                let url = format!("tg://login?token={}", URL_SAFE_NO_PAD.encode(token.token));
                self.challenge = Challenge::Qr {
                    url: url.clone(),
                    expires: token.expires,
                    seen,
                };
                Ok(LoginState::Qr {
                    url,
                    expires: token.expires,
                })
            }
            Ok(LoginToken::Success(success)) => self.complete_login(success.authorization).await,
            Ok(LoginToken::MigrateTo(_)) => Err(TransportError::Invalid(
                "Telegram requested another QR datacenter migration",
            )),
            Err(error) if error.is("SESSION_PASSWORD_NEEDED") => self.password_required().await,
            Err(error) if error.is("AUTH_TOKEN_EXPIRED") || error.is("AUTH_TOKEN_INVALID") => {
                self.challenge = Challenge::None;
                Ok(LoginState::Expired)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn password_token(&self) -> Result<PasswordToken> {
        let settings = self
            .client
            .invoke(&tl::functions::account::GetPassword {})
            .await?;
        Ok(PasswordToken::new(settings.into()))
    }

    /// Submit the cloud password. Grammers performs Telegram's two-factor authentication.
    /// The caller can retry this method after an invalid password.
    pub async fn sign_in_password(&mut self, password: &str) -> Result<()> {
        let Challenge::Password(token) = &mut self.challenge else {
            return Err(TransportError::Invalid(
                "Telegram has not requested a two-factor password",
            ));
        };
        let token = match token.take() {
            Some(token) => token,
            None => self.password_token().await?,
        };
        match self.client.check_password(token, password).await {
            Ok(_) => {
                self.challenge = Challenge::None;
                Ok(())
            }
            Err(SignInError::InvalidPassword(token)) => {
                self.challenge = Challenge::Password(Some(token));
                Err(TransportError::InvalidPassword)
            }
            Err(SignInError::Other(error)) => Err(error.into()),
            Err(_) => Err(TransportError::Invalid(
                "Telegram requires a new sign-in challenge",
            )),
        }
    }

    /// Check the identity with Telegram before granting access to account actions.
    /// A 401 means the transport is connected and needs login. Other errors propagate.
    pub async fn authorized_handle(&self) -> Result<Option<AccountHandle>> {
        match self.verify_owner().await {
            Ok(handle) => Ok(Some(handle)),
            Err(error) if error.rpc_error().is_some_and(|rpc| rpc.code == 401) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn verify_owner(&self) -> Result<AccountHandle> {
        let users = self
            .client
            .invoke(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await?;
        let [user] = users.as_slice() else {
            return Err(TransportError::Invalid(
                "Telegram did not return one account identity",
            ));
        };
        let self_id = self.accept_owner(user).await?;
        Ok(AccountHandle::new(
            self.client.clone(),
            self.pool.clone(),
            self_id,
            self.driver.clone(),
        ))
    }

    async fn accept_owner(&self, user: &tl::enums::User) -> Result<i64> {
        let self_id = match user {
            tl::enums::User::User(me) if me.is_self && PeerId::user(me.id).is_some() => me.id,
            _ => {
                return Err(TransportError::Invalid(
                    "Telegram did not return the current account identity",
                ))
            }
        };
        if let Some(PeerInfo::User { id, .. }) = self.pool.session.peer(PeerId::self_user()).await?
        {
            if id != self_id {
                return Err(TransportError::Invalid(
                    "Telegram returned a different account than the saved session owner",
                ));
            }
        }
        if *self.expected_owner.get_or_init(|| self_id) != self_id {
            return Err(TransportError::Invalid(
                "Telegram returned a different account than the session owner",
            ));
        }
        self.pool.session.cache_peer(PeerInfo::from(user)).await?;
        Ok(self_id)
    }

    /// Verify the active identity and resume the last saved update cursor.
    pub async fn start(&mut self) -> Result<(AccountHandle, EventReceiver)> {
        if self.updates.is_none() {
            return Err(TransportError::Invalid(
                "The Telegram update receiver has already been taken",
            ));
        }
        let handle = self.verify_owner().await?;
        let events = self.resume_updates(handle.self_id()).await?;
        Ok((handle, events))
    }

    async fn resume_updates(&mut self, self_id: i64) -> Result<EventReceiver> {
        let saved = self.pool.session.updates_state().await?;
        if saved.pts == 0 {
            let tl::enums::updates::State::State(state) = self
                .client
                .invoke(&tl::functions::updates::GetState {})
                .await?;
            self.pool
                .session
                .set_update_state(UpdateState::All(UpdatesState {
                    pts: state.pts,
                    qts: state.qts,
                    date: state.date,
                    seq: state.seq,
                    channels: saved.channels,
                }))
                .await?;
        }
        let updates = UpdatesReceiver::create(
            self.pool.thin.clone(),
            self.pool.session.clone(),
            self.updates.take().unwrap(),
            UpdatesConfiguration { catch_up: true },
        )
        .await?;
        Ok(EventReceiver::new(
            updates,
            self.pool.session.clone(),
            self_id,
        ))
    }
}

#[cfg(test)]
mod tests;
