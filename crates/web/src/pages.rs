use axum::{
    http::header,
    response::{Html, Redirect},
    routing::get,
    Router,
};

use crate::Shared;

pub(crate) async fn index() -> Redirect {
    Redirect::temporary("/admin")
}

pub(crate) async fn admin() -> Html<&'static str> {
    Html(include_str!("../assets/admin.html"))
}

pub(crate) async fn login() -> Html<&'static str> {
    Html(include_str!("../assets/login.html"))
}

pub(crate) async fn account() -> Html<&'static str> {
    Html(include_str!("../assets/account.html"))
}

pub(crate) fn assets() -> Router<Shared> {
    let js = [("content-type", "text/javascript; charset=utf-8")];
    Router::new()
        .route(
            "/pagermaid/assets/console.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../assets/console.css"),
                )
            }),
        )
        .route(
            "/pagermaid/assets/http.js",
            get(move || async move { (js, include_str!("../assets/http.js")) }),
        )
        .route(
            "/pagermaid/assets/admin.js",
            get(move || async move { (js, include_str!("../assets/admin.js")) }),
        )
        .route(
            "/pagermaid/assets/login.js",
            get(move || async move { (js, include_str!("../assets/login.js")) }),
        )
        .route(
            "/pagermaid/assets/account.js",
            get(move || async move { (js, include_str!("../assets/account.js")) }),
        )
}
