use std::{
    net::IpAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{Request, State},
    http::{header, uri::Authority, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json,
};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use tower_http::cors::{AllowCredentials, AllowOrigin, CorsLayer};

use crate::{api::Input, Shared, WebConfig, WebError};

const TTL: u64 = 30 * 60;
const DENIED: &str = "登录验证失败或已失效，请重新登录";
const KEY_REQUIRED: &str = "监听非回环地址时，必须设置非默认的 WEB_SECRET_KEY";

#[derive(Clone)]
pub(crate) struct RequestKey(Arc<String>);

pub(crate) struct Auth {
    secret: watch::Receiver<String>,
    public_bind: bool,
    local_signer: [u8; 32],
    trusted_origins: Vec<HeaderValue>,
    wildcard: bool,
    secure_cookies: bool,
}

fn private_key(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty()
        && !key.eq_ignore_ascii_case("secret_key")
        && !key.eq_ignore_ascii_case("random_string_here")
}

fn origin_uri(origin: &HeaderValue) -> Option<Uri> {
    let uri: Uri = origin.to_str().ok()?.parse().ok()?;
    let authority = uri.authority()?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || authority.as_str().contains('@')
        || !matches!(uri.path(), "" | "/")
        || uri.query().is_some()
    {
        return None;
    }
    Some(uri)
}

fn loopback_host(host: &str) -> bool {
    if host.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// Validate a configured hostname before DNS resolution, including when an
/// arbitrary hostname happens to resolve to a loopback address.
pub fn validate_bind_host(host: &str, secret: &str) -> Result<(), WebError> {
    if !loopback_host(host) && !private_key(secret) {
        Err(WebError::PrivateKeyRequired)
    } else {
        Ok(())
    }
}

impl Auth {
    pub(crate) fn new(ip: IpAddr, config: WebConfig) -> Result<Self, WebError> {
        let public_bind = !ip.to_canonical().is_loopback();
        if public_bind && !private_key(&config.secret.borrow()) {
            return Err(WebError::PrivateKeyRequired);
        }
        let mut trusted_origins = Vec::new();
        let mut wildcard = false;
        for origin in config.allowed_origins {
            if origin == "*" {
                wildcard = true;
            } else {
                let origin = HeaderValue::from_str(&origin).map_err(|_| WebError::InvalidOrigin)?;
                origin_uri(&origin).ok_or(WebError::InvalidOrigin)?;
                trusted_origins.push(origin);
            }
        }
        // Keyless loopback mode still issues a session cookie, signed with a
        // process-local random key rather than the empty string.
        let mut local_signer = [0; 32];
        getrandom::fill(&mut local_signer).map_err(|_| WebError::SigningKey)?;
        Ok(Self {
            secret: config.secret,
            public_bind,
            trusted_origins,
            wildcard,
            local_signer,
            secure_cookies: config.secure_cookies,
        })
    }

    pub(crate) fn cors_layer(&self) -> CorsLayer {
        let origins = self.trusted_origins.clone();
        let cookie_origins = self.trusted_origins.clone();
        let wildcard = self.wildcard;
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(move |origin, _| {
                origins.contains(origin) || (wildcard && origin_uri(origin).is_some())
            }))
            .allow_credentials(AllowCredentials::predicate(move |origin, _| {
                cookie_origins.contains(origin)
            }))
            .allow_headers([header::CONTENT_TYPE, HeaderName::from_static("token")])
            .allow_methods([Method::GET, Method::POST])
    }

    fn allow_request(&self, req: &Request, secret: &str) -> Result<(), Response> {
        // A worker cannot attest the socket on which an ASGI app accepted its
        // request. Require a private console on the very key snapshot that
        // authenticate() will use, including after a live key rotation.
        if req.extensions().get::<crate::legacy::Forwarded>().is_some()
            && (!private_key(secret) || secret.trim().len() < 32)
        {
            return Err(detail(
                StatusCode::FORBIDDEN,
                "Forwarding requires a private console key",
            ));
        }
        if self.public_bind && !private_key(secret) {
            return Err(detail(StatusCode::SERVICE_UNAVAILABLE, KEY_REQUIRED));
        }
        let headers = req.headers();
        let host = req.uri().authority().cloned().or_else(|| {
            headers
                .get(header::HOST)?
                .to_str()
                .ok()?
                .parse::<Authority>()
                .ok()
        });
        // An unconfigured console only accepts a loopback browser authority.
        if !private_key(secret) && !host.as_ref().is_some_and(|h| loopback_host(h.host())) {
            return Err(detail(StatusCode::FORBIDDEN, "Loopback host required"));
        }
        let Some(origin) = headers.get(header::ORIGIN) else {
            if req.method() == Method::POST
                && headers
                    .get("sec-fetch-site")
                    .is_some_and(|site| site == "cross-site")
            {
                return Err(detail(StatusCode::FORBIDDEN, "Origin not allowed"));
            }
            return Ok(());
        };
        let uri = origin_uri(origin)
            .ok_or_else(|| detail(StatusCode::FORBIDDEN, "Origin not allowed"))?;
        // Browsers set Sec-Fetch-Site themselves, including behind TLS proxies.
        let same_origin = headers
            .get("sec-fetch-site")
            .is_some_and(|s| s == "same-origin")
            || (uri.authority() == host.as_ref()
                && uri.scheme_str() == Some(if self.secure_cookies { "https" } else { "http" }));
        let wildcard_header_auth = self.wildcard
            && private_key(secret)
            && (req.method() == Method::OPTIONS
                || headers.get("token").is_some_and(|token| !token.is_empty()));
        if same_origin || self.trusted_origins.contains(origin) || wildcard_header_auth {
            Ok(())
        } else {
            Err(detail(StatusCode::FORBIDDEN, "Origin not allowed"))
        }
    }
}

fn detail(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({ "detail": message }))).into_response()
}

pub(crate) async fn guard(State(state): State<Shared>, mut req: Request, next: Next) -> Response {
    let key = state.auth.secret.borrow().clone();
    let mut response = match state.auth.allow_request(&req, &key) {
        Ok(()) => {
            req.extensions_mut().insert(RequestKey(Arc::new(key)));
            next.run(req).await
        }
        Err(response) => response,
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
    ));
    response
}

fn credential(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get("token").filter(|v| !v.is_empty()) {
        return value.to_str().ok();
    }
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix("token_ck="))
}

#[derive(Deserialize, Serialize)]
struct Claims {
    exp: u64,
}

fn valid_token(token: &str, secret: &str) -> bool {
    if bool::from(token.as_bytes().ct_eq(secret.as_bytes())) {
        return true;
    }
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .is_ok()
}

pub(crate) async fn authenticate(
    Extension(key): Extension<RequestKey>,
    req: Request,
    next: Next,
) -> Response {
    if key.0.is_empty() || credential(req.headers()).is_some_and(|token| valid_token(token, &key.0))
    {
        next.run(req).await
    } else {
        detail(StatusCode::BAD_REQUEST, DENIED)
    }
}

#[derive(Deserialize)]
pub(crate) struct WebPassword {
    password: Option<String>,
}

pub(crate) async fn login(
    State(state): State<Shared>,
    Extension(key): Extension<RequestKey>,
    Input(form): Input<WebPassword>,
) -> Response {
    if !key.0.is_empty()
        && !form
            .password
            .is_some_and(|p| bool::from(p.as_bytes().ct_eq(key.0.as_bytes())))
    {
        return Json(json!({ "status": -100, "msg": "登录失败，请检查输入的密钥" }))
            .into_response();
    }
    let signing_key = if key.0.is_empty() {
        &state.auth.local_signer[..]
    } else {
        key.0.as_bytes()
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "System clock unavailable",
        );
    };
    let Ok(token) = encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            exp: now.as_secs() + TTL,
        },
        &EncodingKey::from_secret(signing_key),
    ) else {
        return detail(StatusCode::INTERNAL_SERVER_ERROR, "Could not issue session");
    };
    let secure = if state.auth.secure_cookies {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("token_ck={token}; Path=/; Max-Age={TTL}; HttpOnly; SameSite=Strict{secure}");
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "status": 0, "msg": "登录成功", "data": { "version": state.version_code, "token": token } })),
    ).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_bind_guard_survives_key_reconfiguration() {
        let (keys, rx) = watch::channel("nondefault-fixture-key".to_string());
        let ip: IpAddr = "0.0.0.0".parse().unwrap();
        let auth = Auth::new(ip, WebConfig::from_watch(rx, 1514)).unwrap();
        let request = Request::builder()
            .uri("/pagermaid/api/login")
            .header(header::HOST, "127.0.0.1")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(auth.allow_request(&request, &auth.secret.borrow()).is_ok());
        keys.send(" RANDOM_STRING_HERE ".into()).unwrap();
        assert_eq!(
            auth.allow_request(&request, &auth.secret.borrow())
                .unwrap_err()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(matches!(
            Auth::new(ip, WebConfig::new("", 1514)),
            Err(WebError::PrivateKeyRequired)
        ));
    }
}
