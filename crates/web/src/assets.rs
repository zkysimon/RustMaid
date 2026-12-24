//! Static files shared by the native console and the ASGI compatibility routes.

macro_rules! asset {
    ($file:literal, $mime:literal) => {
        (
            concat!("/pagermaid/assets/", $file),
            $mime,
            include_str!(concat!("../assets/", $file)),
        )
    };
}

pub(super) const ASSETS: &[(&str, &str, &str)] = &[
    asset!("console.css", "text/css"),
    asset!("admin.js", "text/javascript"),
    asset!("account.js", "text/javascript"),
    asset!("login.js", "text/javascript"),
    asset!("http.js", "text/javascript"),
    asset!("i18n.js", "text/javascript"),
    asset!("messages.js", "text/javascript"),
    asset!("icons.svg", "image/svg+xml"),
    asset!("coast.svg", "image/svg+xml"),
    asset!("mark.svg", "image/svg+xml"),
];
