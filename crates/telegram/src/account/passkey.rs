//! Telegram verifies the authenticator's assertion on the session that requested it.
use std::{future::Future, time::Duration};

use base64::{
    alphabet,
    engine::{
        general_purpose::{GeneralPurpose, URL_SAFE_NO_PAD},
        DecodePaddingMode, GeneralPurposeConfig,
    },
    Engine,
};
use grammers_client::{tl, InvocationError};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::time::{timeout, Instant};

use super::{Account, Challenge, LoginState};
use crate::{Result, TransportError};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const INVALID_OPTIONS: &str = "Telegram returned invalid passkey request options";
const INVALID_ASSERTION: &str = "Invalid passkey assertion";

#[derive(Deserialize)]
struct OptionsEnvelope {
    #[serde(rename = "publicKey")]
    public_key: RequestOptions,
}

// Only browser request options may leave the account. Preserve a supplied allowCredentials
// list and userVerification policy when forwarding Telegram's challenge.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestOptions {
    challenge: String,
    rp_id: String,
    #[serde(deserialize_with = "milliseconds")]
    timeout: u32,
    user_verification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    allow_credentials: Option<Vec<Descriptor>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hints: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize, Serialize)]
struct Descriptor {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    transports: Option<Vec<String>>,
}

fn milliseconds<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<u32, D::Error> {
    let value = Value::deserialize(input)?;
    value
        .as_u64()
        .and_then(|ms| u32::try_from(ms).ok())
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(|| serde::de::Error::custom(INVALID_OPTIONS))
}

pub(super) struct Pending {
    dc: i32,
    deadline: Instant,
    options: Value,
}

impl Pending {
    fn from_reply(dc: i32, reply: tl::enums::auth::PasskeyLoginOptions) -> Result<Self> {
        let tl::enums::auth::PasskeyLoginOptions::Options(reply) = reply;
        let tl::enums::DataJson::Json(data) = reply.options;
        let OptionsEnvelope { public_key } = serde_json::from_str(&data.data)
            .map_err(|_| TransportError::Invalid(INVALID_OPTIONS))?;
        if public_key.challenge.is_empty()
            || public_key.rp_id.is_empty()
            || !matches!(
                public_key.user_verification.as_str(),
                "required" | "preferred" | "discouraged"
            )
        {
            return Err(TransportError::Invalid(INVALID_OPTIONS));
        }
        Ok(Self {
            dc,
            deadline: Instant::now() + Duration::from_millis(u64::from(public_key.timeout)),
            options: serde_json::to_value(public_key)
                .map_err(|_| TransportError::Invalid(INVALID_OPTIONS))?,
        })
    }

    fn current(&self, dc: i32) -> bool {
        self.dc == dc && Instant::now() < self.deadline
    }
}

fn field<'a>(object: &'a Value, name: &str) -> Result<&'a str> {
    object[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(TransportError::Invalid(INVALID_ASSERTION))
}

// The legacy page uses padded base64 and WebAuthn JSON uses unpadded base64url.
fn bytes(encoded: &str) -> Result<Vec<u8>> {
    const CONFIG: GeneralPurposeConfig =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    const STANDARD: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, CONFIG);
    const URL_SAFE: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, CONFIG);
    let encoding = if encoded.contains(['+', '/']) {
        &STANDARD
    } else {
        &URL_SAFE
    };
    encoding
        .decode(encoded)
        .map_err(|_| TransportError::Invalid(INVALID_ASSERTION))
}

fn text(encoded: &str) -> Result<String> {
    String::from_utf8(bytes(encoded)?).map_err(|_| TransportError::Invalid(INVALID_ASSERTION))
}

fn finish_request(assertion: &Value) -> Result<tl::functions::auth::FinishPasskeyLogin> {
    if assertion["type"] != "public-key" {
        return Err(TransportError::Invalid(INVALID_ASSERTION));
    }
    let response = &assertion["response"];
    // Unlike WebAuthn's nullable userHandle, Telegram requires the device's UTF-8 handle.
    let handle = field(response, "userHandle").map_err(|_| {
        TransportError::Invalid("Telegram passkey sign-in requires a user handle from your device.")
    })?;
    let response = tl::types::InputPasskeyResponseLogin {
        // clientDataJSON is signed. Keep its exact UTF-8 bytes, including whitespace.
        client_data: tl::types::DataJson {
            data: text(field(response, "clientDataJSON")?)?,
        }
        .into(),
        authenticator_data: bytes(field(response, "authenticatorData")?)?,
        signature: bytes(field(response, "signature")?)?,
        user_handle: text(handle)?,
    };
    Ok(tl::functions::auth::FinishPasskeyLogin {
        credential: tl::types::InputPasskeyCredentialPublicKey {
            id: field(assertion, "id")?.to_owned(),
            raw_id: URL_SAFE_NO_PAD.encode(bytes(field(assertion, "rawId")?)?),
            response: response.into(),
        }
        .into(),
        from_dc_id: None,
        from_auth_key_id: None,
    })
}

impl Account {
    /// Fetch publicKey request options for this account's current home DC.
    pub async fn passkey_options(&mut self) -> Result<LoginState> {
        let client = self.client.clone();
        self.begin_passkey(|dc, request| async move { client.invoke_in_dc(dc, &request).await })
            .await
    }

    async fn begin_passkey<F>(
        &mut self,
        send: impl FnOnce(i32, tl::functions::auth::InitPasskeyLogin) -> F,
    ) -> Result<LoginState>
    where
        F: Future<
            Output = std::result::Result<tl::enums::auth::PasskeyLoginOptions, InvocationError>,
        >,
    {
        let dc = self.pool.session.home_dc_id()?;
        if let Challenge::Passkey(pending) = &self.challenge {
            if pending.current(dc) {
                return Ok(LoginState::PasskeyOptions(pending.options.clone()));
            }
        }
        self.challenge = Challenge::None;
        let request = tl::functions::auth::InitPasskeyLogin {
            api_id: self.pool.api_id,
            api_hash: self.api_hash.clone(),
        };
        match timeout(RPC_TIMEOUT, send(dc, request)).await {
            Ok(Ok(reply)) => {
                let pending = Pending::from_reply(dc, reply)?;
                if !pending.current(dc) {
                    return Ok(LoginState::Expired);
                }
                let options = pending.options.clone();
                self.challenge = Challenge::Passkey(pending);
                Ok(LoginState::PasskeyOptions(options))
            }
            Ok(Err(error)) => self.passkey_error(error).await,
            Err(_) => Ok(LoginState::Expired),
        }
    }

    /// Submit a device-provided WebAuthn JSON assertion once on the originating session/DC.
    pub async fn sign_in_passkey(&mut self, assertion: &Value) -> Result<LoginState> {
        let client = self.client.clone();
        self.finish_passkey(assertion, |dc, request| async move {
            client.invoke_in_dc(dc, &request).await
        })
        .await
    }

    async fn finish_passkey<F>(
        &mut self,
        assertion: &Value,
        send: impl FnOnce(i32, tl::functions::auth::FinishPasskeyLogin) -> F,
    ) -> Result<LoginState>
    where
        F: Future<Output = std::result::Result<tl::enums::auth::Authorization, InvocationError>>,
    {
        let Challenge::Passkey(pending) = &self.challenge else {
            return Ok(LoginState::Expired);
        };
        let dc = self.pool.session.home_dc_id()?;
        let current = pending.current(dc);
        self.challenge = Challenge::None;
        if !current {
            return Ok(LoginState::Expired);
        }
        let request = finish_request(assertion)?;
        match timeout(RPC_TIMEOUT, send(dc, request)).await {
            Ok(Ok(authorization)) => self.complete_login(authorization).await,
            Ok(Err(error)) => self.passkey_error(error).await,
            // Telegram may have consumed the assertion. A fresh login probes the session.
            Err(_) => Ok(LoginState::Expired),
        }
    }

    async fn passkey_error(&mut self, error: InvocationError) -> Result<LoginState> {
        if error.is("SESSION_PASSWORD_NEEDED") {
            // Telegram has already requested 2FA. If fetching its hint fails,
            // sign_in_password can fetch a fresh SDK password token on this same session.
            if let Ok(Ok(state)) = timeout(RPC_TIMEOUT, self.password_required()).await {
                return Ok(state);
            }
            self.challenge = Challenge::Password(None);
            return Ok(LoginState::PasswordRequired { hint: None });
        }
        if error.is("AUTH_TOKEN_EXPIRED") || error.is("AUTH_TOKEN_INVALID") || error.is("TIMEOUT") {
            return Ok(LoginState::Expired);
        }
        let message = match error {
            InvocationError::Rpc(e) if e.code == 303 => {
                "Telegram requested a different data center. Use QR or phone sign-in."
            }
            InvocationError::Rpc(e) if e.is("PASSKEY_ORIGIN_MISMATCH") => {
                "Telegram rejected this passkey origin. Use QR or phone sign-in."
            }
            _ => "Telegram could not complete passkey sign-in. Request new options and try again.",
        };
        Err(TransportError::Invalid(message))
    }
}

#[cfg(test)]
mod tests;
