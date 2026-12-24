use super::*;
use pagermaid_telegram::AccountHandle;

/// The account state machine owns the pump and serializes mutations. This boundary
/// contains the operations that require a Telegram connection or its selected storage.
#[async_trait]
pub(super) trait Session: Send + Sync {
    async fn probe(&mut self) -> Result<Option<i64>>;
    async fn identity_label(&mut self) -> Result<String> {
        Ok("Telegram account".into())
    }
    async fn start(&mut self, output: mpsc::Sender<Event>) -> Result<(i64, Pump)>;
    async fn login(&mut self, operation: &str, params: &Value) -> Result<LoginState>;
    async fn migrate_to_dc(&mut self, dc: i32) -> Result<std::net::SocketAddr>;
    async fn execute(&self, action: Action) -> Result<Value>;
    async fn logout(&self) -> Result<()>;
    async fn disconnect(&mut self) -> Result<()>;
    async fn clear(&mut self) -> Result<()>;
}

pub(super) struct LiveSession {
    source: AccountSession,
    connection: Option<Telegram>,
    handle: Option<AccountHandle>,
}

impl LiveSession {
    pub(super) async fn open(source: AccountSession) -> Result<Self> {
        let connection = Some(source.connect().await?);
        Ok(Self {
            source,
            connection,
            handle: None,
        })
    }

    fn connection(&mut self) -> Result<&mut Telegram> {
        self.connection
            .as_mut()
            .context("Telegram account is disconnected")
    }
}

#[async_trait]
impl Session for LiveSession {
    async fn probe(&mut self) -> Result<Option<i64>> {
        if self.connection.is_none() {
            self.connection = Some(self.source.connect().await?);
        }
        let handle = self.connection()?.authorized_handle().await?;
        let id = handle.as_ref().map(AccountHandle::self_id);
        if self.handle.as_ref().map(AccountHandle::self_id) != id {
            self.handle = handle;
        }
        Ok(id)
    }

    async fn identity_label(&mut self) -> Result<String> {
        self.connection()?
            .identity_label()
            .await
            .map_err(Into::into)
    }

    async fn start(&mut self, output: mpsc::Sender<Event>) -> Result<(i64, Pump)> {
        let (handle, events) = self.connection()?.start().await?;
        let id = handle.self_id();
        self.handle = Some(handle);
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move { Ok(events.forward(output, stopped).await?) });
        Ok((
            id,
            Pump {
                stop: Some(stop),
                task,
            },
        ))
    }

    async fn login(&mut self, operation: &str, params: &Value) -> Result<LoginState> {
        let account = self.connection()?;
        Ok(match operation {
            "phone" => account.request_code(required(params, "phone")?).await?,
            "code" => account.sign_in_code(required(params, "code")?).await?,
            "password" => {
                account
                    .sign_in_password(required(params, "password")?)
                    .await?;
                LoginState::Authorized
            }
            "bot" => {
                account.sign_in_bot(required(params, "token")?).await?;
                LoginState::Authorized
            }
            "qr" => account.qr_login().await?,
            "passkey_options" => account.passkey_options().await?,
            "passkey" => account.sign_in_passkey(params).await?,
            _ => bail!("Unsupported Telegram login operation"),
        })
    }

    async fn migrate_to_dc(&mut self, dc: i32) -> Result<std::net::SocketAddr> {
        Ok(self.connection()?.migrate_to_dc(dc).await?)
    }

    async fn execute(&self, action: Action) -> Result<Value> {
        let handle = self
            .handle
            .as_ref()
            .context("Telegram account is not authorized")?;
        Ok(handle.execute(&action).await?)
    }

    async fn logout(&self) -> Result<()> {
        Ok(self
            .connection
            .as_ref()
            .context("Telegram account is disconnected")?
            .logout()
            .await?)
    }

    async fn disconnect(&mut self) -> Result<()> {
        let closed = match &self.connection {
            Some(connection) => connection.close().await,
            None => Ok(()),
        };
        self.handle = None;
        self.connection = None;
        Ok(closed?)
    }

    async fn clear(&mut self) -> Result<()> {
        Ok(self.source.clear_after_logout().await?)
    }
}
