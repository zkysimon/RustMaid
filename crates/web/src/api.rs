use axum::{
    extract::{FromRequest, Query as Parameters, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use qrcode::{render::svg, QrCode};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};

use crate::{
    Alias, Change, LoginState, LoginStep, ManagementError, PasskeyCredential, Query, Relogin,
    Shared, WebResult,
};

pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route("/status", get(|State(s)| snapshot(s, Query::Status)))
        .route("/health", get(|State(s)| snapshot(s, Query::Health)))
        .route("/help", get(help))
        .route(
            "/get_local_plugins",
            get(|State(s)| rows(s, Query::LocalPlugins, "name")),
        )
        .route("/get_remote_plugins", get(remote_plugins))
        .route("/get_remote_plugin", get(remote_plugin))
        .route("/update_plugin", post(update_plugin))
        .route("/plugin_setting", post(plugin_setting))
        .route("/set_local_plugin_status", post(set_local))
        .route("/remove_local_plugin", post(remove_local))
        .route("/set_remote_plugin_status", post(set_remote))
        .route(
            "/command_alias",
            get(|State(s)| list(s, Query::Aliases, "items")).post(set_aliases),
        )
        .route("/test_command_alias", get(test_alias))
        .route(
            "/get_ignore_group_list",
            get(|State(s)| list(s, Query::Groups, "groups")),
        )
        .route("/set_ignore_group_status", post(set_group))
        .route(
            "/clear_ignore_group",
            post(|State(s)| apply(s, Change::ClearIgnoredGroups)),
        )
        .route("/reload", post(|State(s)| apply(s, Change::Reload)))
        .route("/bot_update", post(|State(s)| apply(s, Change::Update)))
        .route("/bot_restart", post(restart))
        .route("/log", get(log))
        .route("/web_login", get(qr).post(password))
        .route("/web_relogin", post(relogin))
        .route("/web_login_phone", post(phone))
        .route("/web_login_code", post(code))
        .route("/web_login_passkey", get(passkey_options).post(passkey))
        .route("/web_login_passkey_2fa", post(password))
}

/// Do not expose deserialization errors containing user input in a response.
pub(crate) struct Input<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Input<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(data)| Input(data))
            .map_err(|error| {
                (
                    error.status(),
                    Json(json!({"detail": "Invalid JSON request"})),
                )
                    .into_response()
            })
    }
}

impl ManagementError {
    fn status_message(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Rejected(message) => (StatusCode::OK, message),
            Self::LocalPluginNotFound => (StatusCode::OK, "Local plugin is not installed"),
            Self::Unsupported => (
                StatusCode::NOT_IMPLEMENTED,
                "This operation is unavailable in this runtime",
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Application service unavailable",
            ),
        }
    }
}

impl IntoResponse for ManagementError {
    fn into_response(self) -> Response {
        let (http_status, msg) = self.status_message();
        (http_status, Json(json!({"status": -100, "msg": msg}))).into_response()
    }
}

fn envelope(data: Value) -> Json<Value> {
    Json(json!({"status": 0, "msg": "ok", "data": data}))
}

async fn snapshot(state: Shared, query: Query) -> WebResult<Json<Value>> {
    let data = state.backend.query(query).await?;
    if !data.is_object() {
        return Err(ManagementError::Unavailable);
    }
    Ok(Json(data))
}

async fn rows(state: Shared, query: Query, key: &str) -> WebResult<Json<Value>> {
    sorted_rows(state.backend.query(query).await?, key)
}

#[derive(Deserialize)]
struct Help {
    lang: Option<String>,
}

async fn help(
    State(state): State<Shared>,
    Parameters(query): Parameters<Help>,
) -> WebResult<Json<Value>> {
    match query.lang {
        None => rows(state, Query::Commands, "command").await,
        Some(language) if crate::LANGUAGES.contains(&language.as_str()) => {
            let data = state.backend.localized_commands(&language).await?;
            sorted_rows(data, "command")
        }
        Some(_) => Err(ManagementError::Rejected("Unsupported language")),
    }
}

fn sorted_rows(mut data: Value, key: &str) -> WebResult<Json<Value>> {
    let rows = data.as_array_mut().ok_or(ManagementError::Unavailable)?;
    if rows.iter().any(|row| !row[key].is_string()) {
        return Err(ManagementError::Unavailable);
    }
    rows.sort_by(|a, b| a[key].as_str().cmp(&b[key].as_str()));
    Ok(envelope(json!({ "total": rows.len(), "rows": rows })))
}

async fn list(state: Shared, query: Query, key: &str) -> WebResult<Json<Value>> {
    let data = state.backend.query(query).await?;
    if !data.is_array() {
        return Err(ManagementError::Unavailable);
    }
    Ok(envelope(json!({ (key): data })))
}

async fn apply(state: Shared, change: Change) -> WebResult<Json<Value>> {
    state.backend.apply(change).await?;
    Ok(Json(json!({ "status": 0, "msg": "ok" })))
}

async fn restart(State(state): State<Shared>) -> WebResult<Json<Value>> {
    state.backend.apply(Change::Restart).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Flag {
    Bool(bool),
    Number(u8),
}

impl Flag {
    fn value(self) -> WebResult<bool> {
        match self {
            Self::Bool(value) => Ok(value),
            Self::Number(0) => Ok(false),
            Self::Number(1) => Ok(true),
            _ => Err(ManagementError::Rejected("Invalid status")),
        }
    }
}

#[derive(Deserialize)]
struct TogglePlugin {
    plugin: String,
    status: Flag,
}

#[derive(Deserialize)]
struct Plugin {
    plugin: String,
}

fn plugin_id(id: String) -> WebResult<String> {
    let name = match id.split_once(':') {
        Some(("pyro" | "modify" | "pm" | "legacy", name)) => name,
        Some(_) => return Err(ManagementError::Rejected("Invalid plugin name")),
        None => &id,
    };
    if matches!(name, "" | "." | "..")
        || name.trim() != name
        || name.contains([':', '/', '\\', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return Err(ManagementError::Rejected("Invalid plugin name"));
    }
    Ok(id)
}

#[derive(Deserialize)]
struct Search {
    query: Option<String>,
}

async fn remote_plugins(
    State(s): State<Shared>,
    Parameters(search): Parameters<Search>,
    forwarded: Option<Extension<crate::legacy::Forwarded>>,
) -> WebResult<Json<Value>> {
    if forwarded.is_some() {
        return sorted_rows(s.backend.legacy_remote_plugins().await?, "name");
    }
    match search.query.as_deref().filter(|query| !query.is_empty()) {
        Some(query) => sorted_rows(s.backend.search_plugins(query).await?, "name"),
        None => rows(s, Query::RemotePlugins, "name").await,
    }
}

async fn remote_plugin(
    State(s): State<Shared>,
    Parameters(f): Parameters<Plugin>,
) -> WebResult<Json<Value>> {
    let name = plugin_id(f.plugin)?;
    let plugin = s.backend.show_plugin(&name).await?;
    if plugin.is_null() {
        return Err(ManagementError::Rejected("Plugin not found"));
    }
    if !plugin["name"].is_string() {
        return Err(ManagementError::Unavailable);
    }
    Ok(envelope(plugin))
}

async fn update_plugin(State(s): State<Shared>, Input(f): Input<Plugin>) -> WebResult<Json<Value>> {
    let plugin = plugin_id(f.plugin)?;
    s.backend.update_plugin(&plugin).await?;
    Ok(Json(json!({ "status": 0, "msg": "ok" })))
}

#[derive(Deserialize)]
struct Setting {
    plugin: String,
    key: String,
    value: Option<String>,
    #[serde(default)]
    unset: bool,
}

async fn plugin_setting(
    State(s): State<Shared>,
    Input(f): Input<Setting>,
) -> WebResult<Json<Value>> {
    let plugin = plugin_id(f.plugin)?;
    if f.value.is_some() && f.unset {
        return Err(ManagementError::Rejected("Choose either a value or unset"));
    }
    let value = s
        .backend
        .plugin_setting(&plugin, &f.key, f.value.as_deref(), f.unset)
        .await?;
    Ok(envelope(json!({"value":value})))
}

async fn set_local(
    State(s): State<Shared>,
    Input(f): Input<TogglePlugin>,
) -> WebResult<Json<Value>> {
    let plugin = plugin_id(f.plugin)?;
    let change = Change::SetLocalPlugin {
        plugin: plugin.clone(),
        enabled: f.status.value()?,
    };
    apply_local(s, change, &plugin).await
}

async fn remove_local(State(s): State<Shared>, Input(f): Input<Plugin>) -> WebResult<Json<Value>> {
    let plugin = plugin_id(f.plugin)?;
    let change = Change::RemoveLocalPlugin {
        plugin: plugin.clone(),
    };
    apply_local(s, change, &plugin).await
}

async fn apply_local(s: Shared, change: Change, plugin: &str) -> WebResult<Json<Value>> {
    match apply(s, change).await {
        Err(ManagementError::LocalPluginNotFound) => Ok(Json(
            json!({"status":-100,"msg":format!("插件 {plugin} 不存在")}),
        )),
        result => result,
    }
}

async fn set_remote(
    State(s): State<Shared>,
    Input(f): Input<TogglePlugin>,
) -> WebResult<Json<Value>> {
    apply(
        s,
        Change::SetRemotePlugin {
            plugin: plugin_id(f.plugin)?,
            installed: f.status.value()?,
        },
    )
    .await
}

#[derive(Deserialize)]
struct Aliases {
    items: Vec<Alias>,
}

async fn set_aliases(State(s): State<Shared>, Input(f): Input<Aliases>) -> WebResult<Json<Value>> {
    apply(s, Change::ReplaceAliases(f.items)).await
}

#[derive(Deserialize)]
struct Message {
    message: String,
}

async fn test_alias(
    State(s): State<Shared>,
    Parameters(q): Parameters<Message>,
) -> WebResult<Json<Value>> {
    let value = s
        .backend
        .query(Query::TestAlias { message: q.message })
        .await?;
    if !value.is_string() {
        return Err(ManagementError::Unavailable);
    }
    Ok(envelope(json!({"new_msg": value})))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GroupId {
    Number(i64),
    Text(String),
}

#[derive(Deserialize)]
struct Group {
    id: GroupId,
    status: Flag,
}

async fn set_group(State(s): State<Shared>, Input(f): Input<Group>) -> WebResult<Json<Value>> {
    let id = match f.id {
        GroupId::Number(id) => id,
        GroupId::Text(id) => id
            .trim()
            .parse()
            .map_err(|_| ManagementError::Rejected("Invalid group ID"))?,
    };
    apply(
        s,
        Change::SetGroupIgnored {
            id,
            ignored: f.status.value()?,
        },
    )
    .await
}

#[derive(Deserialize)]
struct Log {
    num: Option<String>,
}

async fn log(State(s): State<Shared>, Parameters(q): Parameters<Log>) -> WebResult<String> {
    let lines = q
        .num
        .as_deref()
        .and_then(|num| num.parse().ok())
        .unwrap_or(100);
    match s.backend.query(Query::Log { lines }).await? {
        Value::String(text) => Ok(text),
        _ => Err(ManagementError::Unavailable),
    }
}

#[derive(Deserialize)]
struct QrOptions {
    #[serde(default)]
    image: bool,
}

async fn qr(State(s): State<Shared>, Parameters(q): Parameters<QrOptions>) -> Response {
    account(s, LoginStep::Qr, q.image).await
}

async fn passkey_options(State(s): State<Shared>) -> Response {
    account(s, LoginStep::PasskeyOptions, false).await
}

async fn passkey(State(s): State<Shared>, Input(f): Input<PasskeyCredential>) -> Response {
    account(s, LoginStep::Passkey(f), false).await
}

#[derive(Deserialize)]
struct Phone {
    phone: String,
}
#[derive(Deserialize)]
struct Code {
    code: String,
}
#[derive(Deserialize)]
struct Password {
    password: String,
}

async fn phone(State(s): State<Shared>, Input(f): Input<Phone>) -> Response {
    account(s, LoginStep::Phone(f.phone), false).await
}

async fn code(State(s): State<Shared>, Input(f): Input<Code>) -> Response {
    account(s, LoginStep::Code(f.code), false).await
}

async fn password(State(s): State<Shared>, Input(f): Input<Password>) -> Response {
    account(s, LoginStep::Password(f.password), false).await
}

async fn account(s: Shared, step: LoginStep, image: bool) -> Response {
    let retry = matches!(step, LoginStep::Password(_));
    let passkey = matches!(step, LoginStep::PasskeyOptions | LoginStep::Passkey(_));
    login_response(s.backend.login(step).await, image, retry, passkey)
}

async fn relogin(State(s): State<Shared>, Input(request): Input<Relogin>) -> Response {
    let retry = matches!(
        request,
        Relogin::Step {
            step: LoginStep::Password(_),
            ..
        }
    );
    match s.backend.relogin(request).await {
        Ok(LoginState::Expired) => Json(json!({
            "status": 3, "expired": true, "msg": "This sign-in expired. Choose a login method to start again."
        })).into_response(),
        result => login_response(result, true, retry, false),
    }
}

fn login_response(
    result: WebResult<LoginState>,
    image: bool,
    retry: bool,
    passkey: bool,
) -> Response {
    let body = match result {
        Ok(LoginState::Current {
            owner,
            string_session,
        }) => json!({"status":0, "owner":owner, "string_session":string_session}),
        Ok(LoginState::Review { owner }) => json!({"status":5,"owner":owner}),
        Ok(LoginState::Restarting { installed }) => json!({"status":6,"installed":installed}),
        Ok(LoginState::Cancelled) => json!({"status":0,"cancelled":true}),
        Ok(LoginState::AlreadyAuthorized) => json!({"status": 0, "msg": "已登录"}),
        Ok(LoginState::Authorized) => json!({"status": 0, "msg": "登录成功"}),
        Ok(LoginState::Qr(url)) => {
            let mut body = json!({"status": 1, "msg": "未扫码", "content": url});
            if image {
                let Ok(qr) = QrCode::new(url.as_bytes()) else {
                    return ManagementError::Unavailable.into_response();
                };
                body["qr_svg"] =
                    Value::String(qr.render::<svg::Color>().min_dimensions(224, 224).build());
            }
            body
        }
        Ok(LoginState::PasskeyOptions(options)) => {
            json!({"status": 1, "msg": "Success", "content": options})
        }
        Ok(LoginState::PasswordRequired { hint }) => json!({
            "status": 2, "msg": if retry { "密码错误" } else { "需要密码" }, "content": hint,
        }),
        Ok(LoginState::Expired) if passkey => {
            json!({"status": 3, "msg": "通行密钥登录已过期，请重新获取登录参数"})
        }
        Ok(LoginState::Expired) => json!({"status": 3, "msg": "登录状态过期，请重新扫码登录"}),
        Ok(LoginState::CodeSent) => json!({"status": 4, "msg": "Code sent"}),
        Err(error) => {
            let (status, msg) = error.status_message();
            return (status, Json(json!({"status": 3, "msg": msg}))).into_response();
        }
    };
    Json(body).into_response()
}
