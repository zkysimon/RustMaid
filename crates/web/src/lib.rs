//! Serve or merge the RustMaid management routes on an already-bound listener.

mod api;
mod auth;
mod backend;
mod legacy;
mod log;
mod pages;
pub mod web_lifecycle;
pub use auth::validate_bind_host;
pub use legacy::LegacyConsole;
pub use log::{instance_log_export, instance_log_tail};

use std::{future::Future, io, net::SocketAddr, sync::Arc};

use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
    Router,
};
use tokio::{net::TcpListener, sync::watch};

pub use backend::*;

/// Locales supported by the embedded UI and its localized command list.
pub const LANGUAGES: [&str; 4] = ["zh-cn", "zh-tw", "en", "ja"];

pub struct WebConfig {
    secret: watch::Receiver<String>,
    pub version_code: u32,
    /// Trusted browser origins. A wildcard requires an explicit token header
    /// for cross-origin requests. Same-origin use needs no configuration.
    pub allowed_origins: Vec<String>,
    /// Set when browsers access the console over HTTPS, including via a proxy.
    pub secure_cookies: bool,
}

impl WebConfig {
    pub fn new(secret: impl Into<String>, version_code: u32) -> Self {
        let (_, secret) = watch::channel(secret.into());
        Self::from_watch(secret, version_code)
    }

    /// Take one key snapshot per request. Changing the key revokes old tokens.
    pub fn from_watch(secret: watch::Receiver<String>, version_code: u32) -> Self {
        Self {
            secret,
            version_code,
            allowed_origins: Vec::new(),
            secure_cookies: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("a non-default WEB_SECRET_KEY is required for a non-loopback listener")]
    PrivateKeyRequired,
    #[error("invalid web origin (expected an HTTP or HTTPS origin)")]
    InvalidOrigin,
    #[error("could not initialize the web token signing key")]
    SigningKey,
    #[error(transparent)]
    Io(#[from] io::Error),
}

struct State {
    backend: Arc<dyn Management>,
    auth: auth::Auth,
    version_code: u32,
}

type Shared = Arc<State>;

/// Attach at the root with Router::merge. Use the actual serving listener so
/// the public-bind guard is evaluated against the bound address.
pub fn router(
    listener: &TcpListener,
    backend: Arc<dyn Management>,
    config: WebConfig,
) -> Result<Router, WebError> {
    build(listener.local_addr()?, backend, config)
}

fn build(
    addr: SocketAddr,
    backend: Arc<dyn Management>,
    config: WebConfig,
) -> Result<Router, WebError> {
    let version_code = config.version_code;
    let auth = auth::Auth::new(addr.ip(), config)?;
    let cors = auth.cors_layer();
    let state = Arc::new(State {
        backend,
        auth,
        version_code,
    });
    let protected = Router::new()
        .nest("/pagermaid/api", api::routes())
        .route("/web_login", get(pages::account))
        .route("/web_login_passkey", get(pages::account))
        .route_layer(middleware::from_fn(auth::authenticate));
    Ok(Router::new()
        .merge(protected)
        .route("/", get(pages::index))
        .route("/admin", get(pages::admin))
        .route("/login", get(pages::login))
        .route("/pagermaid/api/login", post(auth::login))
        .merge(pages::assets())
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(cors)
        .layer(middleware::from_fn_with_state(state.clone(), auth::guard))
        .with_state(state))
}

/// Serve only these routes and share shutdown with the application.
pub async fn serve(
    listener: TcpListener,
    backend: Arc<dyn Management>,
    config: WebConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), WebError> {
    let routes = router(&listener, backend, config)?;
    serve_routes(listener, routes, shutdown).await
}

pub async fn serve_routes(
    listener: TcpListener,
    routes: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), WebError> {
    serve_on(listener, routes, shutdown).await
}

async fn serve_on(
    listener: impl axum::serve::Listener<Addr = SocketAddr>,
    routes: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), WebError> {
    // Axum drives its shutdown signal in a separate task. Wake that task and
    // close accepted connections when the app supervisor aborts this future.
    let (_owner, cancelled) = tokio::sync::oneshot::channel::<()>();
    axum::serve(listener, routes)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown => (),
                _ = cancelled => (),
            }
        })
        .await?;
    Ok(())
}
