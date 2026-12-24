use axum::{
    extract::State,
    http::header,
    response::{Html, Redirect},
    routing::get,
    Router,
};

use crate::Shared;

#[path = "assets.rs"]
mod files;

pub(crate) async fn index() -> Redirect {
    Redirect::temporary("/admin")
}

async fn page(state: Shared, template: &'static str) -> Html<String> {
    // Never interpolate a custom language file name in HTML.
    let configured = state.backend.language().await;
    let locale = configured
        .as_deref()
        .filter(|name| crate::LANGUAGES.contains(name))
        .unwrap_or_default();
    Html(template.replacen(
        "data-language=\"\"",
        &format!("data-language=\"{locale}\""),
        1,
    ))
}

pub(crate) async fn admin(State(state): State<Shared>) -> Html<String> {
    page(state, include_str!("../assets/admin.html")).await
}

pub(crate) async fn login(State(state): State<Shared>) -> Html<String> {
    page(state, include_str!("../assets/login.html")).await
}

pub(crate) async fn account(State(state): State<Shared>) -> Html<String> {
    page(state, include_str!("../assets/account.html")).await
}

pub(crate) fn assets() -> Router<Shared> {
    let mut routes = Router::new();
    for &(path, mime, content) in files::ASSETS {
        let content_type = format!("{mime}; charset=utf-8");
        routes = routes.route(
            path,
            get(move || async move { ([(header::CONTENT_TYPE, content_type)], content) }),
        );
    }
    routes
}
