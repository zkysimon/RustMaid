use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use pagermaid_web::{
    serve, validate_bind_host, Alias, Change, LoginState, LoginStep, Management, ManagementError,
    Query, Relogin, WebConfig, WebResult,
};
use reqwest::{header, Client, Method, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinHandle,
};

const KEY: &str = "fixture-web-key";
const API: &str = "/pagermaid/api/";

#[derive(Default, PartialEq)]
enum Stage {
    #[default]
    Start,
    Code,
    Password,
    Authorized,
}

#[derive(Default)]
struct Mock {
    calls: AtomicUsize,
    enabled: Mutex<bool>,
    setting: Mutex<Option<String>>,
    aliases: Mutex<Vec<Alias>>,
    groups: Mutex<BTreeMap<i64, bool>>,
    stage: Mutex<Stage>,
}

#[async_trait]
impl Management for Mock {
    async fn language(&self) -> Option<String> {
        Some("zh-tw".to_owned())
    }

    async fn query(&self, query: Query) -> WebResult<Value> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(match query {
            Query::Status => json!({"version":"fixture"}),
            Query::Health => {
                json!({"authorized": *self.stage.lock().unwrap() == Stage::Authorized})
            }
            Query::Commands => json!([{"command":"zeta","use":"z"},{"command":"alpha","use":"a"}]),
            Query::LocalPlugins => json!([{"name":"ping","status": *self.enabled.lock().unwrap()}]),
            Query::RemotePlugins => {
                json!([{"name":"sample","qualified_name":"pyro:sample","status":false}])
            }
            Query::Aliases => json!(*self.aliases.lock().unwrap()),
            Query::TestAlias { message } => {
                let aliases = self.aliases.lock().unwrap();
                json!(aliases
                    .iter()
                    .find(|row| row.command == message)
                    .map_or(&message, |row| &row.alias))
            }
            Query::Groups => json!(self
                .groups
                .lock()
                .unwrap()
                .iter()
                .map(|(id, status)| json!({"id": id, "status": status}))
                .collect::<Vec<_>>()),
            Query::Log { lines } => json!(format!("log tail: {lines}")),
        })
    }

    async fn apply(&self, change: Change) -> WebResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        match change {
            Change::SetLocalPlugin { plugin, enabled }
                if matches!(plugin.as_str(), "ping" | "legacy:ping") =>
            {
                *self.enabled.lock().unwrap() = enabled
            }
            Change::ReplaceAliases(rows) => *self.aliases.lock().unwrap() = rows,
            Change::SetGroupIgnored { id, ignored } => {
                self.groups.lock().unwrap().insert(id, ignored);
            }
            Change::ClearIgnoredGroups => self.groups.lock().unwrap().clear(),
            Change::Reload | Change::Restart => {}
            _ => return Err(ManagementError::Unsupported),
        }
        Ok(())
    }

    async fn search_plugins(&self, query: &str) -> WebResult<Value> {
        assert_eq!(query, "^sample$");
        self.query(Query::RemotePlugins).await
    }

    async fn show_plugin(&self, plugin: &str) -> WebResult<Value> {
        assert_eq!(plugin, "sample");
        Ok(json!({"name":plugin,"version":"1.2.3"}))
    }

    async fn update_plugin(&self, plugin: &str) -> WebResult<()> {
        assert_eq!(plugin, "sample");
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn plugin_setting(
        &self,
        plugin: &str,
        key: &str,
        value: Option<&str>,
        unset: bool,
    ) -> WebResult<Value> {
        assert_eq!((plugin, key), ("sample", "label"));
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut setting = self.setting.lock().unwrap();
        if unset || value.is_some() {
            *setting = value.map(str::to_owned);
            Ok(Value::Null)
        } else {
            Ok(json!(*setting))
        }
    }

    async fn relogin(&self, request: Relogin) -> WebResult<LoginState> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(match request {
            Relogin::Status => LoginState::Current {
                owner: Some(42),
                string_session: false,
            },
            Relogin::Start {
                owner: 42,
                step: LoginStep::Qr,
                ..
            } => LoginState::Qr("tg://login?token=new".into()),
            Relogin::Step {
                id,
                step: LoginStep::Qr,
            } if id == "this-tab" => LoginState::Review { owner: 77 },
            Relogin::Confirm { owner: 77, .. } => LoginState::Restarting { installed: true },
            Relogin::Cancel { .. } => LoginState::Cancelled,
            _ => LoginState::Expired,
        })
    }

    async fn login(&self, step: LoginStep) -> WebResult<LoginState> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut stage = self.stage.lock().unwrap();
        if *stage == Stage::Authorized {
            return Ok(LoginState::AlreadyAuthorized);
        }
        Ok(match step {
            LoginStep::Qr => LoginState::Qr("tg://login?token=fixture".to_owned()),
            LoginStep::PasskeyOptions => {
                LoginState::PasskeyOptions(json!({"challenge":"fixture","rpId":"example.test"}))
            }
            LoginStep::Passkey(c)
                if c.id == "fixture" && c.response.client_data_json == "fixture" =>
            {
                *stage = Stage::Password;
                LoginState::PasswordRequired {
                    hint: "test hint".into(),
                }
            }
            LoginStep::Phone(phone) if phone == "+15550100" => {
                *stage = Stage::Code;
                LoginState::CodeSent
            }
            LoginStep::Code(code) if *stage == Stage::Code && code == "00001" => {
                *stage = Stage::Password;
                LoginState::PasswordRequired {
                    hint: "test hint".into(),
                }
            }
            LoginStep::Password(password)
                if *stage == Stage::Password && password == "fixture-2fa" =>
            {
                *stage = Stage::Authorized;
                LoginState::Authorized
            }
            _ => return Err(ManagementError::Rejected("Invalid login step")),
        })
    }
}

struct Site {
    base: String,
    app: Arc<Mock>,
    client: Client,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), pagermaid_web::WebError>>,
}

impl Site {
    async fn start(config: WebConfig) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Arc::new(Mock::default());
        let (stop, done) = oneshot::channel();
        let task = tokio::spawn(serve(listener, app.clone(), config, async {
            let _ = done.await;
        }));
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            base,
            app,
            client,
            stop,
            task,
        }
    }

    fn at(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, format!("{}{path}", self.base))
    }

    fn api(&self, method: Method, path: &str) -> RequestBuilder {
        self.at(method, &format!("{API}{path}"))
            .header("token", KEY)
    }

    async fn end(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn json_body(request: RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

#[tokio::test]
async fn aborting_supervisor_closes_accepted_http_connections() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Mock::default()),
        WebConfig::new(KEY, 1514),
        std::future::pending(),
    ));
    let mut conn = BufReader::new(tokio::net::TcpStream::connect(addr).await.unwrap());
    conn.get_mut()
        .write_all(b"GET /admin HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut status = String::new();
    conn.read_line(&mut status).await.unwrap();
    assert!(status.starts_with("HTTP/1.1 200 "));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut Vec::new()))
        .await
        .expect("keep-alive connection outlived the supervisor")
        .unwrap();
}

#[tokio::test]
async fn routes_authenticate_before_extraction_and_never_dispatch_shell_or_eval() {
    let site = Site::start(WebConfig::new(KEY, 1514)).await;
    for name in [
        "status",
        "health",
        "help",
        "help?lang=ja",
        "get_local_plugins",
        "get_remote_plugins",
        "get_remote_plugins?query=sample",
        "get_remote_plugin?plugin=sample",
        "command_alias",
        "test_command_alias",
        "get_ignore_group_list",
        "log",
        "web_login",
        "web_login_passkey",
    ] {
        let response = site
            .at(Method::GET, &format!("{API}{name}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"detail":"登录验证失败或已失效，请重新登录"})
        );
    }
    for name in [
        "set_local_plugin_status",
        "remove_local_plugin",
        "set_remote_plugin_status",
        "update_plugin",
        "plugin_setting",
        "command_alias",
        "set_ignore_group_status",
        "clear_ignore_group",
        "bot_update",
        "bot_restart",
        "reload",
        "web_login",
        "web_login_code",
        "web_login_phone",
        "web_relogin",
        "web_login_passkey",
        "web_login_passkey_2fa",
    ] {
        let response = site
            .at(Method::POST, &format!("{API}{name}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
    }
    for page in ["/web_login", "/web_login_passkey"] {
        assert_eq!(
            site.at(Method::GET, page).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        let html = site
            .at(Method::GET, page)
            .header("token", KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        let body = html.text().await.unwrap();
        assert!(body.contains("<title>Telegram account · RustMaid</title>"));
        assert!(body.contains(r#"data-language="zh-tw""#));
    }
    for page in ["/login", "/admin"] {
        let response = site.at(Method::GET, page).send().await.unwrap();
        assert!(response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        let body = response.text().await.unwrap();
        assert!(body.contains(" · RustMaid</title>"));
        assert!(body.contains(r#"data-language="zh-tw""#));
    }
    for name in ["http", "admin", "login", "account", "i18n", "messages"] {
        let path = format!("/pagermaid/assets/{name}.js");
        let script = site.at(Method::GET, &path).send().await.unwrap();
        assert_eq!(script.status(), StatusCode::OK);
        assert_eq!(
            script.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
    }
    for name in ["coast", "icons", "mark"] {
        let path = format!("/pagermaid/assets/{name}.svg");
        let image = site.at(Method::GET, &path).send().await.unwrap();
        assert_eq!(image.status(), StatusCode::OK);
        assert_eq!(
            image.headers()[header::CONTENT_TYPE],
            "image/svg+xml; charset=utf-8"
        );
    }
    let redirect = site.at(Method::GET, "/").send().await.unwrap();
    assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect.headers()[header::LOCATION], "/admin");
    for name in ["run_sh", "run_eval"] {
        assert_eq!(
            site.api(Method::GET, name).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(site.app.calls.load(Ordering::Relaxed), 0);
    site.end().await;
}

#[tokio::test]
async fn help_accepts_only_bundled_language_overrides_after_authentication() {
    let site = Site::start(WebConfig::new(KEY, 1514)).await;
    for locale in ["en", "zh-cn", "zh-tw", "ja"] {
        let path = format!("help?lang={locale}");
        let help = site.api(Method::GET, &path).send().await.unwrap();
        assert_eq!(help.json::<Value>().await.unwrap()["data"]["total"], 2);
    }
    let invalid = site
        .api(Method::GET, "help?lang=custom")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.json::<Value>().await.unwrap()["status"], -100);
    assert_eq!(site.app.calls.load(Ordering::Relaxed), 4);
    site.end().await;
}

#[tokio::test]
async fn password_cookie_header_expiration_and_key_rotation() {
    let (tx, key) = watch::channel(KEY.to_owned());
    let mut config = WebConfig::from_watch(key, 1514);
    config.secure_cookies = true;
    let site = Site::start(config).await;
    let wrong = site
        .at(Method::POST, "/pagermaid/api/login")
        .json(&json!({"password":"incorrect"}))
        .send()
        .await
        .unwrap();
    assert!(!wrong.headers().contains_key(header::SET_COOKIE));
    assert_eq!(wrong.json::<Value>().await.unwrap()["status"], -100);
    let login = site
        .at(Method::POST, "/pagermaid/api/login")
        .json(&json!({"password":KEY}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.headers()[header::CACHE_CONTROL], "no-store");
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned();
    for attr in [
        "HttpOnly",
        "SameSite=Strict",
        "Max-Age=1800",
        "Secure",
        "Path=/",
    ] {
        assert!(cookie.contains(attr));
    }
    let auth = login.json::<Value>().await.unwrap();
    assert_eq!(auth["data"]["version"], 1514);
    let token = auth["data"]["token"].as_str().unwrap();
    let pair = cookie.split(';').next().unwrap();
    assert_eq!(pair, format!("token_ck={token}"));
    let status = || site.at(Method::GET, "/pagermaid/api/status");
    for req in [
        status().header("token", token),
        status().header("token", KEY),
        status().header(header::COOKIE, pair),
    ] {
        assert_eq!(json_body(req).await, json!({"version":"fixture"}));
    }
    assert_eq!(
        status()
            .header(header::COOKIE, pair)
            .header("token", "invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    for (algorithm, claims) in [
        (Algorithm::HS256, json!({"exp":1})),
        (Algorithm::HS256, json!({})),
        (Algorithm::HS384, json!({"exp":4102444800u64})),
    ] {
        let invalid = encode(
            &Header::new(algorithm),
            &claims,
            &EncodingKey::from_secret(KEY.as_bytes()),
        )
        .unwrap();
        assert_eq!(
            status()
                .header("token", invalid)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    tx.send("new-fixture-key".into()).unwrap();
    assert_eq!(
        status()
            .header("token", token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        json_body(status().header("token", "new-fixture-key")).await["version"],
        "fixture"
    );
    site.end().await;
}

#[tokio::test]
async fn loopback_and_origin_guards() {
    for host in ["0.0.0.0", "::", "test.invalid", "192.0.2.10"] {
        for key in ["", "  SECRET_KEY", "random_string_here "] {
            assert!(validate_bind_host(host, key).is_err());
        }
        assert!(validate_bind_host(host, KEY).is_ok());
    }
    for host in ["127.0.0.42", "::1", "LOCALHOST.", "[::ffff:127.0.0.1]"] {
        assert!(validate_bind_host(host, "").is_ok());
    }
    let mut config = WebConfig::new("", 1514);
    config.allowed_origins.push("*".into());
    let site = Site::start(config).await;
    let status = || site.at(Method::GET, "/pagermaid/api/status");
    assert_eq!(json_body(status()).await["version"], "fixture");
    assert_eq!(
        status()
            .header(header::HOST, "test.invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status()
            .header(header::ORIGIN, "https://test.invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        json_body(
            site.at(Method::POST, "/pagermaid/api/login")
                .json(&json!({}))
        )
        .await["status"],
        0
    );
    site.end().await;

    let mut config = WebConfig::new(KEY, 1514);
    config.allowed_origins = vec!["*".into(), "https://console.example".into()];
    let site = Site::start(config).await;
    let status = || site.at(Method::GET, "/pagermaid/api/status");
    let trusted = status()
        .header(header::COOKIE, format!("token_ck={KEY}"))
        .header(header::ORIGIN, "https://console.example")
        .send()
        .await
        .unwrap();
    assert_eq!(
        trusted.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://console.example"
    );
    assert_eq!(
        trusted.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
        "true"
    );
    assert_eq!(trusted.status(), StatusCode::OK);
    let cookie_only = status()
        .header(header::COOKIE, format!("token_ck={KEY}"))
        .header(header::ORIGIN, "https://elsewhere.example")
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_only.status(), StatusCode::FORBIDDEN);
    let explicit = status()
        .header("token", KEY)
        .header(header::ORIGIN, "https://elsewhere.example")
        .send()
        .await
        .unwrap();
    assert_eq!(explicit.status(), StatusCode::OK);
    assert!(!explicit
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
    site.end().await;
}

#[tokio::test]
async fn management_queries_and_mutations_use_the_application_state() {
    let site = Site::start(WebConfig::new(KEY, 1514)).await;
    let get = |name| site.api(Method::GET, name);
    let post = |name, body: Value| site.api(Method::POST, name).json(&body);
    assert_eq!(
        json_body(get("help")).await["data"],
        json!({
            "rows":[{"command":"alpha","use":"a"},{"command":"zeta","use":"z"}],"total":2
        })
    );
    assert_eq!(
        json_body(get("get_local_plugins")).await["data"]["rows"][0]["status"],
        false
    );
    assert_eq!(
        json_body(post(
            "set_local_plugin_status",
            json!({"plugin":"legacy:ping","status":1})
        ))
        .await["status"],
        0
    );
    assert_eq!(
        json_body(get("get_local_plugins")).await["data"]["rows"][0]["status"],
        true
    );
    let calls = site.app.calls.load(Ordering::Relaxed);
    for bad in [
        json!({"plugin":"../ping","status":0}),
        json!({"plugin":"ping","status":3}),
    ] {
        assert_ne!(
            json_body(post("set_local_plugin_status", bad)).await["status"],
            0
        );
    }
    assert_eq!(site.app.calls.load(Ordering::Relaxed), calls);
    let aliases = json!({"items":[{"command":"ping","alias":"pong"}]});
    assert_eq!(
        json_body(post("command_alias", aliases.clone())).await["status"],
        0
    );
    assert_eq!(json_body(get("command_alias")).await["data"], aliases);
    assert_eq!(
        json_body(get("test_command_alias?message=ping")).await["data"]["new_msg"],
        "pong"
    );
    assert_eq!(
        json_body(post(
            "set_ignore_group_status",
            json!({"id":"-100123","status":true})
        ))
        .await["status"],
        0
    );
    assert_eq!(
        json_body(get("get_ignore_group_list")).await["data"]["groups"][0],
        json!({"id":-100123,"status":true})
    );
    assert_eq!(
        json_body(post("clear_ignore_group", json!({}))).await["status"],
        0
    );
    assert_eq!(
        json_body(get("get_ignore_group_list")).await["data"]["groups"],
        json!([])
    );
    assert_eq!(
        get("log?num=2").send().await.unwrap().text().await.unwrap(),
        "log tail: 2"
    );
    assert_eq!(
        json_body(get("get_remote_plugins")).await["data"]["rows"][0]["name"],
        "sample"
    );
    assert_eq!(
        json_body(get("get_remote_plugins?query=%5Esample%24")).await["data"]["total"],
        1
    );
    assert_eq!(
        json_body(get("get_remote_plugin?plugin=sample")).await["data"],
        json!({"name":"sample","version":"1.2.3"})
    );
    assert_eq!(
        json_body(post("update_plugin", json!({"plugin":"sample"}))).await["status"],
        0
    );
    let setting = json!({"plugin":"sample","key":"label"});
    assert_eq!(
        json_body(post("plugin_setting", setting.clone())).await["data"]["value"],
        Value::Null
    );
    assert_eq!(
        json_body(post(
            "plugin_setting",
            json!({"plugin":"sample","key":"label","value":""})
        ))
        .await["status"],
        0
    );
    assert_eq!(
        json_body(post("plugin_setting", setting.clone())).await["data"]["value"],
        ""
    );
    assert_eq!(
        json_body(post(
            "plugin_setting",
            json!({"plugin":"sample","key":"label","unset":true})
        ))
        .await["status"],
        0
    );
    assert_eq!(
        json_body(post("plugin_setting", setting)).await["data"]["value"],
        Value::Null
    );
    let calls = site.app.calls.load(Ordering::Relaxed);
    assert_ne!(
        json_body(post(
            "plugin_setting",
            json!({"plugin":"sample","key":"label","unset":true,"value":"x"})
        ))
        .await["status"],
        0
    );
    assert_ne!(
        json_body(post("update_plugin", json!({"plugin":"../sample"}))).await["status"],
        0
    );
    assert_eq!(site.app.calls.load(Ordering::Relaxed), calls);
    assert_eq!(
        post("bot_update", json!({})).send().await.unwrap().status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(json_body(post("reload", json!({}))).await["status"], 0);
    assert_eq!(json_body(post("bot_restart", json!({}))).await, json!({}));
    site.end().await;
}

#[tokio::test]
async fn active_session_relogin_has_a_separate_challenge_and_explicit_confirmation() {
    let site = Site::start(WebConfig::new(KEY, 1514)).await;
    *site.app.stage.lock().unwrap() = Stage::Authorized;
    let post = |body: Value| site.api(Method::POST, "web_relogin").json(&body);
    assert_eq!(
        json_body(post(json!({"action":"status"}))).await,
        json!({"status":0,"owner":42,"string_session":false})
    );
    let qr = json_body(post(
        json!({"action":"start","owner":42,"id":"this-tab","step":{"method":"qr"}}),
    ))
    .await;
    assert_eq!(qr["status"], 1);
    assert!(qr["qr_svg"].as_str().unwrap().contains("<svg"));
    assert_eq!(
        json_body(site.api(Method::GET, "web_login")).await,
        json!({"status":0,"msg":"已登录"})
    );
    assert_eq!(
        json_body(post(
            json!({"action":"step","id":"this-tab","step":{"method":"qr"}})
        ))
        .await,
        json!({"status":5,"owner":77})
    );
    assert_eq!(
        json_body(post(json!({"action":"confirm","id":"this-tab","owner":77}))).await,
        json!({"status":6,"installed":true})
    );
    let malformed =
        post(json!({"action":"step","step":{"method":"password","value":"private-marker"}}))
            .send()
            .await
            .unwrap();
    assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!malformed.text().await.unwrap().contains("private-marker"));
    site.end().await;
}

#[tokio::test]
async fn qr_phone_passkey_and_password_forward_to_one_account() {
    for passkey in [false, true] {
        let site = Site::start(WebConfig::new(KEY, 1514)).await;
        let get = |name| site.api(Method::GET, name);
        let post = |name, body: Value| site.api(Method::POST, name).json(&body);
        let qr = json_body(get("web_login")).await;
        assert_eq!(
            qr,
            json!({"status":1,"msg":"未扫码","content":"tg://login?token=fixture"})
        );
        assert!(json_body(get("web_login?image=true")).await["qr_svg"]
            .as_str()
            .unwrap()
            .contains("<svg"));
        let malformed = post(
            "web_login",
            json!({"password":{"private":"sensitive-marker"}}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!malformed.text().await.unwrap().contains("sensitive-marker"));
        let required = if passkey {
            assert_eq!(
                json_body(get("web_login_passkey")).await["content"]["rpId"],
                "example.test"
            );
            assert_eq!(
                post("web_login_passkey", json!({}))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
            json_body(post("web_login_passkey", json!({
                "id":"fixture","rawId":"fixture","type":"public-key",
                "response":{"authenticatorData":"fixture","clientDataJSON":"fixture","signature":"fixture","userHandle":null}
            }))).await
        } else {
            assert_eq!(
                json_body(post("web_login_phone", json!({"phone":"+15550100"}))).await["status"],
                4
            );
            json_body(post("web_login_code", json!({"code":"00001"}))).await
        };
        assert_eq!(
            required,
            json!({"status":2,"msg":"需要密码","content":"test hint"})
        );
        let route = if passkey {
            "web_login_passkey_2fa"
        } else {
            "web_login"
        };
        assert_eq!(
            json_body(post(route, json!({"password":"fixture-2fa"}))).await["status"],
            0
        );
        assert_eq!(
            json_body(get("web_login")).await,
            json!({"status":0,"msg":"已登录"})
        );
        assert_eq!(json_body(get("health")).await, json!({"authorized":true}));
        site.end().await;
    }
}
