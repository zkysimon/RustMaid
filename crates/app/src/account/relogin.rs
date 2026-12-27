//! Web-only reauthorization. A candidate has its own Telegram connection and
//! SQLite database. It never starts a pump or services plugin actions.
use super::*;
use pagermaid_web::{LoginState as Reply, LoginStep, Relogin};
use tempfile::TempPath;
use tokio::{sync::Mutex, time::Instant};

const LIFETIME: Duration = Duration::from_secs(5 * 60);

pub(super) struct Replacement {
    config: Option<AccountConfig>,
    pending: Mutex<Option<Attempt>>,
}

struct Attempt {
    id: String,
    previous: i64,
    deadline: Instant,
    session: Box<dyn Session>,
    file: TempPath,
    phase: Phase,
}

impl Replacement {
    #[cfg(test)]
    pub(super) async fn stage_for_test(
        self: &Arc<Self>,
        id: &str,
        previous: i64,
        session: Box<dyn Session>,
    ) -> Result<std::path::PathBuf> {
        let mut attempt = self
            .begin(self.config.as_ref().unwrap(), id.into(), previous)
            .await?;
        attempt.session.disconnect().await?;
        attempt.session = session;
        let path = attempt.file.to_path_buf();
        *self.pending.lock().await = Some(attempt);
        Ok(path)
    }

    pub(super) fn new(config: &AccountConfig) -> Self {
        Self {
            config: config.session_string.is_none().then(|| config.clone()),
            pending: Mutex::new(None),
        }
    }

    pub(super) async fn cancel_pending(&self) {
        let mut pending = self.pending.lock().await;
        discard(&mut pending).await;
    }

    async fn begin(
        self: &Arc<Self>,
        config: &AccountConfig,
        id: String,
        previous: i64,
    ) -> Result<Attempt> {
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid login attempt"
        );
        let mut config = config.clone();
        // Keep the .session suffix at the top level of data/ so live backups
        // exclude the candidate and all of its SQLite companions.
        let file = tempfile::Builder::new()
            .prefix(".relogin-")
            .suffix(".session")
            .tempfile_in(
                config
                    .session_path
                    .parent()
                    .context("missing session directory")?,
            )?
            .into_temp_path();
        config.session_path = file.to_path_buf();
        let session = LiveSession::open(AccountSession::new(config)?).await?;
        let deadline = Instant::now() + LIFETIME;
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(replacement) = weak.upgrade() {
                let mut pending = replacement.pending.lock().await;
                if pending
                    .as_ref()
                    .is_some_and(|a| a.deadline <= Instant::now())
                {
                    discard(&mut pending).await;
                }
            }
        });
        Ok(Attempt {
            id,
            previous,
            deadline,
            session: Box::new(session),
            file,
            phase: Phase::Initial,
        })
    }

    pub(super) async fn handle(
        self: &Arc<Self>,
        account: &Account,
        request: Relogin,
    ) -> Result<Reply> {
        if matches!(request, Relogin::Status) {
            // Resolve initial authorization once. Reading the active owner must
            // not wait on ordinary Telegram actions or expose pending secrets.
            if matches!(account.phase(), Phase::Initial | Phase::Connected(_)) {
                account.login("status", Value::Null).await?;
            }
            return Ok(Reply::Current {
                owner: account.phase().owner(),
                string_session: self.config.is_none(),
            });
        }
        let config = self
            .config
            .as_ref()
            .context("STRING_SESSION takes precedence")?;
        // Never hold the running account's write lock while waiting for QR,
        // code or password RPCs on the independent connection.
        let mut pending = self.pending.lock().await;
        let (id, step) = match request {
            Relogin::Status => unreachable!(),
            Relogin::Start { id, owner, step } => {
                ensure!(account.active_owner()? == owner, "active account changed");
                ensure!(
                    matches!(
                        step,
                        LoginStep::Phone(_) | LoginStep::Qr | LoginStep::PasskeyOptions
                    ),
                    "invalid initial step"
                );
                let next = self.begin(config, id.clone(), owner).await?;
                discard(&mut pending).await;
                *pending = Some(next);
                (id, Some(step))
            }
            Relogin::Step { id, step } => (id, Some(step)),
            Relogin::Cancel { id } => {
                if pending.as_ref().is_some_and(|a| a.id == id) {
                    discard(&mut pending).await;
                }
                return Ok(Reply::Cancelled);
            }
            Relogin::Confirm { id, owner } => {
                if !pending
                    .as_ref()
                    .is_some_and(|a| a.phase == Phase::Connected(owner))
                {
                    return Ok(Reply::Expired);
                }
                (id, None)
            }
        };
        let Some(attempt) = pending.as_mut().filter(|a| a.id == id) else {
            return Ok(Reply::Expired);
        };
        if attempt.deadline <= Instant::now()
            || account.active_owner().ok() != Some(attempt.previous)
        {
            discard(&mut pending).await;
            return Ok(Reply::Expired);
        }
        if let Some(step) = step {
            // An out-of-order step (e.g. a late QR poll after verification)
            // expires that request only. Never discard a later challenge for it.
            match tokio::time::timeout_at(attempt.deadline, attempt.advance(step)).await {
                Ok(result) => return result,
                Err(_) => {
                    discard(&mut pending).await;
                    return Ok(Reply::Expired);
                }
            }
        }
        let attempt = pending.take().context("missing login attempt")?;
        attempt.install(account, &config.session_path).await
    }
}

async fn discard(slot: &mut Option<Attempt>) {
    if let Some(mut attempt) = slot.take() {
        if matches!(attempt.phase, Phase::Connected(_)) {
            // The user abandoned a newly authorized device. Only sign out the
            // disposable connection, never the instance's active authorization.
            let _ = tokio::time::timeout(Duration::from_secs(3), attempt.session.logout()).await;
        }
        let _ = attempt.session.disconnect().await;
    }
}

impl Attempt {
    async fn advance(&mut self, step: LoginStep) -> Result<Reply> {
        let (operation, params) = crate::admin_http::login_params(step);
        if !matches!(
            (&self.phase, operation),
            (Phase::Initial, "phone" | "qr" | "passkey_options")
                | (Phase::Qr { .. }, "qr")
                | (Phase::CodeSent, "code")
                | (Phase::Passkey, "passkey")
                | (Phase::Password { .. }, "password")
        ) {
            return Ok(Reply::Expired);
        }
        let state = match self.session.login(operation, &params).await {
            Ok(state) => state,
            Err(e) if matches!(e.downcast_ref(), Some(TransportError::InvalidPassword)) => {
                return Ok(Reply::PasswordRequired {
                    hint: match &self.phase {
                        Phase::Password { hint } => hint.clone().unwrap_or_default(),
                        _ => return Err(e),
                    },
                });
            }
            Err(e)
                if e.downcast_ref::<TransportError>()
                    .and_then(TransportError::rpc_error)
                    .is_some_and(|rpc| rpc.is("PHONE_CODE_EXPIRED")) =>
            {
                return Ok(Reply::Expired)
            }
            Err(e) => return Err(e),
        };
        Ok(match state {
            LoginState::Qr { url, expires } => {
                self.phase = Phase::Qr {
                    url: url.clone(),
                    expires,
                };
                Reply::Qr(url)
            }
            LoginState::CodeSent => {
                self.phase = Phase::CodeSent;
                Reply::CodeSent
            }
            LoginState::PasskeyOptions(options) => {
                self.phase = Phase::Passkey;
                Reply::PasskeyOptions(options)
            }
            LoginState::PasswordRequired { hint } => {
                self.phase = Phase::Password { hint: hint.clone() };
                Reply::PasswordRequired {
                    hint: hint.unwrap_or_default(),
                }
            }
            LoginState::Expired => Reply::Expired,
            LoginState::Authorized => {
                let owner = self
                    .session
                    .probe()
                    .await?
                    .context("new login is unauthorized")?;
                self.phase = Phase::Connected(owner);
                Reply::Review { owner }
            }
        })
    }

    async fn install(mut self, account: &Account, destination: &Path) -> Result<Reply> {
        // Reopen the staged file and verify the persisted identity with Telegram
        // before touching the old session. Both pools must be closed for rename.
        self.session.disconnect().await?;
        let verified = self.session.probe().await;
        self.session.disconnect().await?;
        ensure!(
            verified?.is_some_and(|id| self.phase == Phase::Connected(id)),
            "new session changed"
        );
        check_companions(&self.file)?;
        File::options().write(true).open(&self.file)?.sync_all()?;
        let mut flow = account.flow.write().await;
        ensure!(
            account.active_owner()? == self.previous && flow.lease.is_some(),
            "old session changed"
        );
        // Keep the sender and directory lease until normal runtime shutdown.
        // No old callback may reopen the file or act as the new owner.
        let installed = account
            .pause(&mut flow, Phase::Closed)
            .await
            .and_then(|()| check_companions(destination))
            .and_then(|()| self.file.persist(destination).map_err(|e| e.error.into()));
        if installed.is_err() {
            eprintln!("Could not replace the Telegram session. Restarting with the original file.");
        }
        // Even a failed atomic rename needs a restart to resume the old account.
        Ok(Reply::Restarting {
            installed: installed.is_ok(),
        })
    }
}

fn check_companions(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut companion = path.as_os_str().to_owned();
        companion.push(suffix);
        ensure!(
            !Path::new(&companion).try_exists()?,
            "SQLite session still has a companion file"
        );
    }
    Ok(())
}
