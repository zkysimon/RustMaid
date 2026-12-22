//! Forward a legacy view to the protected routes of this running console.
//! The verb and path come from the operation, never from the worker.
use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
    Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tower::ServiceExt;

#[cfg(test)]
mod tests;

pub struct LegacyConsole(Router);

/// An in-process request extension. HTTP clients cannot supply it as a header.
#[derive(Clone)]
pub(crate) struct Forwarded;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum View {
    BotRestart,
    BotUpdate,
    SetRemotePluginStatus,
    AddCommandAlias,
    SetIgnoreGroupStatus,
    ClearIgnoreGroup,
    SetLocalPluginStatus,
    RemoveLocalPlugin,
    GetRemotePlugins,
    GetLog,
    WebLoginQrcode,
    WebLoginPassword,
    GetPasskeyParameters,
    VerifyPasskey,
    #[serde(rename = "verify_2fa")]
    Verify2fa,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forward {
    view: View,
    data: Value,
    headers: RequestHeaders,
}

// A cookie must stay a cookie. The normal origin guard treats explicit token
// headers differently from cookies for cross-origin requests.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestHeaders {
    host: String,
    token: Option<String>,
    token_ck: Option<String>,
    origin: Option<String>,
    sec_fetch_site: Option<String>,
}

fn group_id(data: &Value) -> Option<i64> {
    data["id"]
        .as_i64()
        .or_else(|| data["id"].as_str()?.trim().parse().ok())
}

impl LegacyConsole {
    /// Used with the same protected router served on the active, credential-checked listener.
    pub fn new(protected_routes: Router) -> Self {
        Self(protected_routes)
    }

    pub async fn forward(&self, payload: Value) -> Result<Value, &'static str> {
        let Forward {
            view,
            data,
            headers,
        } = serde_json::from_value(payload).map_err(|_| "Invalid legacy management request")?;
        if headers.token.as_deref().unwrap_or_default().is_empty()
            && headers.token_ck.as_deref().unwrap_or_default().is_empty()
        {
            return Err("Web management permission denied");
        }
        // These operations accept only their historical form. In particular the
        // worker cannot choose a download URL, binary, filesystem path or verb.
        match view {
            View::BotRestart | View::BotUpdate
                if !data.is_null() && !data.as_object().is_some_and(|form| form.is_empty()) =>
            {
                return Err("Invalid legacy management request");
            }
            View::SetRemotePluginStatus
                if !data.as_object().is_some_and(|form| {
                    form.len() == 2 && form.contains_key("plugin") && form.contains_key("status")
                }) =>
            {
                return Err("Invalid legacy management request")
            }
            _ => (),
        }
        let (method, endpoint) = match view {
            View::BotRestart => (Method::POST, "bot_restart"),
            View::BotUpdate => (Method::POST, "bot_update"),
            View::SetRemotePluginStatus => (Method::POST, "set_remote_plugin_status"),
            View::AddCommandAlias => (Method::POST, "command_alias"),
            View::SetIgnoreGroupStatus => (Method::POST, "set_ignore_group_status"),
            View::ClearIgnoreGroup => (Method::POST, "clear_ignore_group"),
            View::SetLocalPluginStatus => (Method::POST, "set_local_plugin_status"),
            View::RemoveLocalPlugin => (Method::POST, "remove_local_plugin"),
            View::GetRemotePlugins => (Method::GET, "get_remote_plugins"),
            View::GetLog => (Method::GET, "log"),
            View::WebLoginQrcode => (Method::GET, "web_login"),
            View::WebLoginPassword => (Method::POST, "web_login"),
            View::GetPasskeyParameters => (Method::GET, "web_login_passkey"),
            View::VerifyPasskey => (Method::POST, "web_login_passkey"),
            View::Verify2fa => (Method::POST, "web_login_passkey_2fa"),
        };
        let account_view = matches!(
            view,
            View::WebLoginQrcode
                | View::WebLoginPassword
                | View::GetPasskeyParameters
                | View::VerifyPasskey
                | View::Verify2fa
        );
        let mut uri = format!("/pagermaid/api/{endpoint}");
        let body = if method == Method::POST {
            Body::from(serde_json::to_vec(&data).map_err(|_| "Invalid management input")?)
        } else {
            if matches!(view, View::GetLog) {
                let lines = data.as_i64().ok_or("Invalid log count")?;
                uri.push_str(&format!("?num={lines}"));
            }
            Body::empty()
        };
        let mut request = Request::builder()
            .extension(Forwarded)
            .method(method)
            .uri(uri)
            .header(header::HOST, headers.host)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = headers.token {
            request = request.header("token", token);
        }
        if let Some(cookie) = headers.token_ck {
            if cookie.contains(';') {
                return Err("Invalid management cookie");
            }
            request = request.header(header::COOKIE, format!("token_ck={cookie}"));
        }
        if let Some(origin) = headers.origin {
            request = request.header(header::ORIGIN, origin);
        }
        if let Some(site) = headers.sec_fetch_site {
            request = request.header("sec-fetch-site", site);
        }
        let request = request
            .body(body)
            .map_err(|_| "Invalid management headers")?;
        let response = self
            .0
            .clone()
            .oneshot(request)
            .await
            .expect("infallible Axum router");
        match response.status() {
            StatusCode::OK => (),
            // Preserve a native adapter's explicit, safe failure for an
            // unavailable login method or application update.
            StatusCode::NOT_IMPLEMENTED if account_view || matches!(view, View::BotUpdate) => (),
            StatusCode::UNPROCESSABLE_ENTITY if matches!(view, View::AddCommandAlias) => {
                return Ok(json!({"status":1,"msg":"命令别名保存失败"}));
            }
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                return Err("Web management permission denied");
            }
            StatusCode::UNPROCESSABLE_ENTITY if matches!(view, View::SetIgnoreGroupStatus) => {
                let message = if group_id(&data).is_none() {
                    "无效的群组 ID"
                } else {
                    "Invalid status"
                };
                return Ok(json!({"status":-100,"msg":message}));
            }
            _ => return Err("Web management request failed"),
        }
        // A worker frame is limited to 16 MiB, including its JSON envelope.
        let bytes = to_bytes(response.into_body(), 15 * 1024 * 1024)
            .await
            .map_err(|_| "Management response exceeds the worker limit")?;
        if matches!(view, View::GetLog) {
            return String::from_utf8(bytes.to_vec())
                .map(Value::String)
                .map_err(|_| "Invalid log response");
        }
        let mut reply: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid management response")?;
        if reply["status"] != 0 {
            if matches!(view, View::SetRemotePluginStatus) {
                reply["status"] = 1.into();
            }
            if matches!(view, View::WebLoginPassword) && reply["status"] == 1 {
                reply["msg"] = "需要重新扫码".into();
            }
            if matches!(view, View::AddCommandAlias) {
                return Ok(json!({"status":1,"msg":"命令别名保存失败"}));
            }
            if matches!(view, View::SetIgnoreGroupStatus) && group_id(&data).is_none() {
                return Ok(json!({"status":-100,"msg":"无效的群组 ID"}));
            }
            return Ok(reply);
        }
        let enabled = data["status"] == true || data["status"] == 1;
        let plugin = || data["plugin"].as_str().ok_or("Missing plugin name");
        reply["msg"] = match view {
            View::BotRestart => return Ok(reply),
            View::BotUpdate => "更新成功，请重启 PagerMaid 以应用更新。".into(),
            View::SetRemotePluginStatus => format!(
                "成功{} {}",
                if enabled { "安装" } else { "卸载" },
                plugin()?
            )
            .into(),
            View::AddCommandAlias => "命令别名保存成功".into(),
            View::SetIgnoreGroupStatus => {
                let id = group_id(&data).ok_or("Invalid group ID")?;
                format!("成功{} {id}", if enabled { "忽略" } else { "取消忽略" }).into()
            }
            View::ClearIgnoreGroup => "成功清空忽略列表".into(),
            View::SetLocalPluginStatus => format!(
                "成功{} {}",
                if enabled { "开启" } else { "关闭" },
                plugin()?
            )
            .into(),
            View::RemoveLocalPlugin => format!("成功卸载 {}", plugin()?).into(),
            View::GetRemotePlugins => {
                let rows = reply["data"]["rows"]
                    .as_array_mut()
                    .ok_or("Invalid catalog list")?;
                for row in rows {
                    let row = row.as_object_mut().ok_or("Invalid catalog entry")?;
                    // The old RemotePlugin constructor takes installed from the feed;
                    // status reflects the enabled file in this instance.
                    let listed = row.remove("listed_installed").unwrap_or(Value::Bool(false));
                    row.insert("installed".into(), listed);
                    row.retain(|field, _| {
                        matches!(
                            field.as_str(),
                            "name"
                                | "status"
                                | "installed"
                                | "version"
                                | "section"
                                | "maintainer"
                                | "size"
                                | "supported"
                                | "des"
                                | "des_short"
                                | "remote_source"
                        )
                    });
                }
                return Ok(reply);
            }
            View::GetLog => unreachable!("handled as text above"),
            View::WebLoginQrcode
            | View::WebLoginPassword
            | View::GetPasskeyParameters
            | View::VerifyPasskey
            | View::Verify2fa => return Ok(reply),
        };
        Ok(reply)
    }
}
