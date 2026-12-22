use std::{
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use grammers_client::{tl, InvocationError};
use tl::enums::auth::LoginToken;
use tl::functions::auth::ImportLoginToken;

use super::{Account, Challenge, LoginState};
use crate::{Result, TransportError};
use tokio::time::timeout;

const QR_RPC_TIMEOUT: Duration = Duration::from_secs(30);

impl Account {
    fn check_dc(&self, dc: i32) -> Result<()> {
        if dc <= 0 || self.pool.session.dc_option(dc)?.is_none() {
            return Err(TransportError::Invalid(
                "Unknown Telegram login data center",
            ));
        }
        Ok(())
    }

    async fn select_login_dc(&mut self, dc: i32) -> Result<()> {
        let old = self.pool.session.home_dc_id()?;
        if old != dc {
            if let Err(error) = self.pool.session.set_home_dc_id(dc).await {
                // SQLite's session also caches the selected DC in memory.
                self.pool.session.set_home_dc_id(old).await?;
                return Err(error.into());
            }
            // Grammers marks a sender as the source of home updates at creation.
            // Reopen the auxiliary connection as the home sender on its next RPC.
            self.pool.disconnect_from_dc(dc);
            self.pool.disconnect_from_dc(old);
            self.challenge = Challenge::None;
        }
        Ok(())
    }

    /// Move a pending login to a known DC on the existing sender pool. The
    /// parent verifies the account is unauthorized before allowing this call.
    pub async fn migrate_to_dc(&mut self, dc: i32) -> Result<std::net::SocketAddr> {
        let client = self.client.clone();
        self.migrate_pending(dc, |dc, request| async move {
            client.invoke_in_dc(dc, &request).await
        })
        .await
    }

    async fn migrate_pending<F>(
        &mut self,
        dc: i32,
        probe: impl FnOnce(i32, tl::functions::help::GetNearestDc) -> F,
    ) -> Result<std::net::SocketAddr>
    where
        F: Future<Output = std::result::Result<tl::enums::NearestDc, InvocationError>>,
    {
        if self.updates.is_none()
            || !matches!(self.challenge, Challenge::None | Challenge::Qr { .. })
        {
            return Err(TransportError::Invalid(
                "Cannot migrate this login challenge",
            ));
        }
        self.check_dc(dc)?;
        // A failed lookup/connection leaves the original home and challenge intact.
        let tl::enums::NearestDc::Dc(target) = timeout(
            QR_RPC_TIMEOUT,
            probe(dc, tl::functions::help::GetNearestDc {}),
        )
        .await
        .map_err(|_| TransportError::Invalid("Telegram login data center did not respond"))??;
        if target.this_dc != dc {
            return Err(TransportError::Invalid(
                "Telegram did not confirm the requested login data center",
            ));
        }
        let target = self
            .pool
            .session
            .dc_option(dc)?
            .ok_or(TransportError::Invalid(
                "Telegram did not supply an endpoint for the requested login data center",
            ))?;
        let address = if self.use_ipv6 {
            target.ipv6.into()
        } else {
            target.ipv4.into()
        };
        self.select_login_dc(dc).await?;
        self.challenge = Challenge::None;
        Ok(address)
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
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if *previous == seen && i64::from(*expires) > now as i64 {
                return Ok(LoginState::Qr {
                    url: url.clone(),
                    expires: *expires,
                });
            }
        }
        let request = tl::functions::auth::ExportLoginToken {
            api_id: self.pool.api_id,
            api_hash: self.api_hash.clone(),
            except_ids: Vec::new(),
        };
        let Ok(result) = timeout(QR_RPC_TIMEOUT, self.client.invoke(&request)).await else {
            self.challenge = Challenge::None;
            return Ok(LoginState::Expired);
        };
        let client = self.client.clone();
        self.qr_response(result, seen, |dc, request| async move {
            client.invoke_in_dc(dc, &request).await
        })
        .await
    }

    async fn qr_response<F>(
        &mut self,
        result: std::result::Result<LoginToken, InvocationError>,
        seen: usize,
        import: impl FnOnce(i32, ImportLoginToken) -> F,
    ) -> Result<LoginState>
    where
        F: Future<Output = std::result::Result<LoginToken, InvocationError>>,
    {
        let result = match result {
            Ok(LoginToken::MigrateTo(migration)) => {
                let dc = migration.dc_id;
                self.check_dc(dc)?;
                // The token never leaves this account. Telegram's target DC
                // may require 2FA there even though the import returns an RPC error.
                let Ok(imported) = timeout(
                    QR_RPC_TIMEOUT,
                    import(
                        dc,
                        ImportLoginToken {
                            token: migration.token,
                        },
                    ),
                )
                .await
                else {
                    // Telegram may already have consumed this token on its
                    // nominated DC. The next QR request probes there for a late login.
                    self.select_login_dc(dc).await?;
                    self.challenge = Challenge::None;
                    return Ok(LoginState::Expired);
                };
                match imported {
                    Ok(LoginToken::Success(success)) => {
                        // A different identity must never select a new home DC.
                        let state = self.complete_login(success.authorization).await?;
                        self.select_login_dc(dc).await?;
                        return Ok(state);
                    }
                    Ok(LoginToken::Token(_)) => self.select_login_dc(dc).await?,
                    Err(ref e) if e.is("SESSION_PASSWORD_NEEDED") => {
                        self.select_login_dc(dc).await?
                    }
                    _ => (),
                }
                imported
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
            Err(error) if error.is("SESSION_PASSWORD_NEEDED") => {
                // Keep Telegram's requirement even if fetching the optional hint fails.
                self.challenge = Challenge::Password(None);
                match timeout(QR_RPC_TIMEOUT, self.password_required()).await {
                    Ok(Ok(state)) => Ok(state),
                    _ => Ok(LoginState::PasswordRequired { hint: None }),
                }
            }
            Err(error) if error.is("AUTH_TOKEN_EXPIRED") || error.is("AUTH_TOKEN_INVALID") => {
                self.challenge = Challenge::None;
                Ok(LoginState::Expired)
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
