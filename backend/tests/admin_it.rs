//! 管理端集成测试。
//!
//! 覆盖范围：
//! - 统计接口（时区、钩子类型分布）
//! - 通道与机器人的 QQ 主机白名单、通道凭据轮换
//! - 系统设置目录导出、持久化、校验与即时生效
//! - 用户管理（角色与状态保护、邀请码）与资源隔离
//! - OAuth 提供方 CRUD、密钥回显掩码、GitHub 预设
//! - 推送日志分页 / 过滤
//!
//! 驱动方式：`actix_web::test::init_service` + `TestRequest`，数据库为真实 MySQL。
//! 进程内只执行一次 `sqlx::migrate!`，并用全局互斥锁串行化测试：
//! `system_settings` 与登录失败计数是全局状态，测试之间不能并行改写。
//! 每个用例都使用随机前缀创建独立账号/资源，避免互相干扰。

mod common;

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::http::header::{self, HeaderMap};
use actix_web::http::{Method, StatusCode};
use actix_web::test::{self, TestRequest};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::{Duration as ChronoDuration, NaiveDateTime, Timelike, Utc};
use hmac::{Hmac, Mac};
use qbotmessager::auth::{passwords, sessions};
use qbotmessager::config::Config;
use qbotmessager::crypto::{decrypt_secret, encrypt_secret, hash_token};
use qbotmessager::db::models::{
    PushLogDeliveryLinksUpdate, ROLE_SUPER_ADMIN, ROLE_USER, STATUS_ACTIVE, STATUS_DISABLED,
};
use qbotmessager::db::queries;
use qbotmessager::plugins::custom;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

/// 测试账号统一密码。
const PASSWORD: &str = "TestPassw0rd!";

/// 进程内串行化：运行期设置与登录限速器都是全局可变状态。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 进程内只执行一次迁移，避免并发 DDL 冲突。
static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_admin".to_string()
        });
    // 库名固定为本套件的库：与其它套件隔离，避免并跑时互相清库。
    common::with_database(&url, "qbot_test_admin")
}

async fn test_pool() -> MySqlPool {
    MIGRATED
        .get_or_init(|| async {
            let pool = MySqlPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(StdDuration::from_secs(15))
                .connect(&database_url())
                .await
                .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）");
            qbotmessager::db::run_migrations(&pool)
                .await
                .expect("执行数据库迁移失败");
            qbotmessager::plugins::install_builtins(&pool)
                .await
                .expect("播种内置插件失败");
        })
        .await;
    MySqlPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(StdDuration::from_secs(15))
        .connect(&database_url())
        .await
        .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）")
}

// --------------------------------------------------------------------------- 夹具

struct Fixture {
    pool: MySqlPool,
    state: Arc<AppState>,
    prefix: String,
    fernet_key: String,
}

impl Fixture {
    /// 直接改写内存中的运行期设置（不落库，只影响本测试的 AppState）。
    fn apply_settings(&self, changes: Value) {
        let mut runtime = self.state.runtime.write().unwrap();
        let object = changes.as_object().expect("设置必须是 JSON 对象");
        let values = runtime.validate(object).expect("设置校验失败");
        runtime.apply(&values);
    }
}

async fn setup() -> Fixture {
    // reqwest（rustls-no-provider）需要进程级 CryptoProvider。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pool = test_pool().await;
    let fernet_key = URL_SAFE.encode([9u8; 32]);
    let config = Config {
        mysql_url: database_url(),
        app_secret_key: Some(fernet_key.clone()),
        app_name: "QBotMessager".to_string(),
        cookie_name: "sid".to_string(),
        bootstrap_admin_email: String::new(),
        bootstrap_admin_password: String::new(),
        qq_appid: String::new(),
        qq_app_secret: String::new(),
        openids: Vec::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 10,
        db_max_overflow: 20,
        db_pool_timeout: 10,
        push_queue_max: 20,
        push_queue_max_per_user: 20,
        app_mode: Default::default(),
        maintenance_mode: false,
        worker_shards: 1,
        worker_shard_indices: vec![0],
        retention: Default::default(),
        trust_proxy: false,
        trusted_proxies: Vec::new(),
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 2,
    };
    let runtime = RuntimeSettings::new(Some(fernet_key.clone()));
    let http = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .build()
        .expect("构造 HTTP 客户端失败");
    let state = Arc::new(AppState::new(
        pool.clone(),
        Arc::new(config),
        runtime,
        http,
        None,
    ));
    Fixture {
        pool,
        state,
        prefix: format!("admin{}", uuid::Uuid::new_v4().simple()),
        fernet_key,
    }
}

macro_rules! app {
    ($state:expr) => {
        actix_web::test::init_service(
            actix_web::App::new()
                .app_data(actix_web::web::Data::from($state))
                .configure(qbotmessager::api::configure),
        )
        .await
    };
}

// --------------------------------------------------------------------------- 请求

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!("响应不是 JSON（{}）：{err}\n{}", self.status, self.text())
        })
    }

    fn detail(&self) -> String {
        self.json()
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }
}

fn request(
    method: Method,
    uri: &str,
    body: Option<&Value>,
    cookies: &[(&str, &str)],
) -> TestRequest {
    let mut request = TestRequest::default().method(method).uri(uri);
    if let Some(body) = body {
        request = request
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload(body.to_string());
    }
    if !cookies.is_empty() {
        let joined = cookies
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        request = request.insert_header((header::COOKIE, joined));
    }
    request
}

async fn call<S, R, B, E>(app: &S, request: R) -> Reply
where
    S: Service<R, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: Debug,
{
    let response = test::call_service(app, request).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = test::read_body(response).await.to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

macro_rules! send {
    ($app:expr, $req:expr) => {
        call(&$app, $req.to_request()).await
    };
}

macro_rules! assert_status {
    ($reply:expr, $expected:expr) => {{
        let reply = $reply;
        assert_eq!(
            reply.status,
            $expected,
            "期望 {}，实际 {}：{}",
            $expected,
            reply.status,
            reply.text()
        );
        reply
    }};
}

fn get_with(uri: &str, cookies: &[(&str, &str)]) -> TestRequest {
    request(Method::GET, uri, None, cookies)
}

fn post_json_with(uri: &str, body: &Value, cookies: &[(&str, &str)]) -> TestRequest {
    request(Method::POST, uri, Some(body), cookies)
}

fn patch_json_with(uri: &str, body: &Value, cookies: &[(&str, &str)]) -> TestRequest {
    request(Method::PATCH, uri, Some(body), cookies)
}

fn delete_with(uri: &str, cookies: &[(&str, &str)]) -> TestRequest {
    request(Method::DELETE, uri, None, cookies)
}

fn cookies(token: &str) -> Vec<(&str, &str)> {
    vec![("sid", token)]
}

fn custom_signature(
    secret: &str,
    uri: &str,
    body: &Value,
    timestamp: &str,
    nonce: &str,
    delivery_id: &str,
) -> String {
    let raw = serde_json::to_vec(body).expect("序列化自定义 Webhook 失败");
    let body_hash = Sha256::digest(&raw);
    let canonical = format!(
        "POST\n{uri}\n{timestamp}\n{nonce}\n{}\nx-delivery-id:{delivery_id}\nx-request-id:request-id",
        hex_lower(&body_hash)
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(canonical.as_bytes());
    format!("sha256={}", hex_lower(&mac.finalize().into_bytes()))
}

fn custom_webhook_request(
    plugin_id: &str,
    body: &Value,
    token: &str,
    secret: &str,
    signature: Option<&str>,
) -> TestRequest {
    let uri = format!("/webhook/{plugin_id}");
    let timestamp = Utc::now().timestamp().to_string();
    let nonce = format!("nonce-{}", uuid::Uuid::new_v4().simple());
    let delivery_id = format!("delivery-{}", uuid::Uuid::new_v4().simple());
    let signature = signature
        .map(|value| value.to_string())
        .unwrap_or_else(|| custom_signature(secret, &uri, body, &timestamp, &nonce, &delivery_id));
    TestRequest::default()
        .method(Method::POST)
        .uri(&uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token))
        .insert_header((custom::TIMESTAMP_HEADER, timestamp))
        .insert_header((custom::NONCE_HEADER, nonce))
        .insert_header((custom::SIGNATURE_HEADER, signature))
        .insert_header(("X-Delivery-Id", delivery_id))
        .insert_header(("x-request-id", "request-id"))
        .set_payload(serde_json::to_vec(body).expect("序列化自定义 Webhook 失败"))
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// --------------------------------------------------------------------------- 账号

struct Account {
    id: i64,
    email: String,
    name: String,
}

async fn make_account(
    fixture: &Fixture,
    label: &str,
    password: Option<&str>,
    role: &str,
    status: &str,
) -> Account {
    let email = format!("{}-{label}@example.com", fixture.prefix);
    let name = format!("{}-{label}", fixture.prefix);
    let password_hash =
        password.map(|value| passwords::hash_password_with(value, b"test-salt-16byte", 1_000));
    let id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&email)
    .bind(&name)
    .bind(password_hash.as_deref())
    .bind(role)
    .bind(status)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入测试账号失败")
    .last_insert_id() as i64;
    Account { id, email, name }
}

async fn token_for(fixture: &Fixture, user_id: i64) -> String {
    let user = queries::users::find_by_id(&fixture.pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号不存在");
    sessions::create_session(&fixture.pool, &user, 72, None, None)
        .await
        .expect("创建会话失败")
}

async fn make_admin(fixture: &Fixture, label: &str) -> (Account, String) {
    let account = make_account(
        fixture,
        label,
        Some(PASSWORD),
        ROLE_SUPER_ADMIN,
        STATUS_ACTIVE,
    )
    .await;
    let token = token_for(fixture, account.id).await;
    (account, token)
}

async fn make_user(fixture: &Fixture, label: &str) -> (Account, String) {
    let account = make_account(fixture, label, Some(PASSWORD), ROLE_USER, STATUS_ACTIVE).await;
    let token = token_for(fixture, account.id).await;
    (account, token)
}

/// 与 `src/crypto.rs::mask_stored_secret` 相同的掩码规则：密文/降级明文固定掩码，裸值保留首尾各 2 位。
fn mask_expected(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with("enc1:") || value.starts_with("plain1:") {
        return "********".to_string();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..2].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(6))
}

fn find_setting<'a>(payload: &'a Value, key: &str) -> &'a Value {
    payload["groups"]
        .as_array()
        .expect("设置响应缺少 groups")
        .iter()
        .flat_map(|group| group["items"].as_array().expect("分组缺少 items"))
        .find(|item| item["key"].as_str() == Some(key))
        .unwrap_or_else(|| panic!("设置中缺少 {key}"))
}

/// 插入一条推送日志，返回主键。
#[allow(clippy::too_many_arguments)]
async fn insert_push_log(
    fixture: &Fixture,
    owner_id: i64,
    hook_type: &str,
    push_source: &str,
    status: &str,
    content_preview: &str,
    request_id: &str,
    created_at: NaiveDateTime,
) -> i64 {
    let (error_code, error_message) = if status == "failed" {
        (Some("50012"), Some("机器人已被移除"))
    } else {
        (None, None)
    };
    sqlx::query(
        "INSERT INTO push_logs (owner_user_id, hook_type, push_source, source_msgtype, target, \
         content_preview, content_len, status, error_code, error_message, duration_ms, \
         request_id, created_at) VALUES (?, ?, ?, 'text', ?, ?, ?, ?, ?, ?, 12.5, ?, ?)",
    )
    .bind(owner_id)
    .bind(hook_type)
    .bind(push_source)
    .bind(format!("user:{request_id}"))
    .bind(content_preview)
    .bind(content_preview.chars().count() as i32)
    .bind(status)
    .bind(error_code)
    .bind(error_message)
    .bind(request_id)
    .bind(created_at)
    .execute(&fixture.pool)
    .await
    .expect("插入推送日志失败")
    .last_insert_id() as i64
}

// --------------------------------------------------------------------------- 权限

#[actix_web::test]
async fn requires_login_returns_401() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());

    for uri in [
        "/api/bot-profiles",
        "/api/channels",
        "/api/logs",
        "/api/admin/users",
        "/api/admin/invites",
        "/api/admin/oauth-providers",
        "/api/admin/settings",
        "/api/admin/alerts",
        "/api/stats",
    ] {
        let reply = send!(app, request(Method::GET, uri, None, &[]));
        let reply = assert_status!(reply, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.detail(), "未登录", "{uri}");
    }

    let reply = send!(
        app,
        request(
            Method::POST,
            "/api/admin/invites",
            Some(&json!({"max_uses": 1})),
            &[]
        )
    );
    assert_status!(reply, StatusCode::UNAUTHORIZED);

    let reply = send!(app, get_with("/api/bot-profiles", &[("sid", "bad-token")]));
    let reply = assert_status!(reply, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.detail(), "未登录");
}

#[actix_web::test]
async fn non_super_admin_is_scoped_and_forbidden() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "scope").await;
    let auth = cookies(&token);

    // 资源端点可用，但只见自己的数据。
    let bots = send!(app, get_with("/api/bot-profiles", &auth));
    let bots = assert_status!(bots, StatusCode::OK);
    assert_eq!(bots.json(), json!([]));

    let channels = send!(app, get_with("/api/channels", &auth));
    assert_status!(channels, StatusCode::OK);

    let logs = send!(app, get_with("/api/logs", &auth));
    let logs = assert_status!(logs, StatusCode::OK);
    assert_eq!(logs.json()["total"], json!(0));
    assert_eq!(logs.json()["items"], json!([]));

    let own = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "x", "qq_appid": "1", "qq_app_secret": "s"}),
            &auth
        )
    );
    let own = assert_status!(own, StatusCode::CREATED);
    let own_id = own.json()["id"].as_i64().unwrap();
    let list = send!(app, get_with("/api/bot-profiles", &auth));
    let list = assert_status!(list, StatusCode::OK);
    assert_eq!(list.json()[0]["id"], json!(own_id));
    assert_eq!(list.json()[0]["owner_email"], json!(user.email));
    assert_eq!(list.json()[0]["owner_name"], json!(user.name));

    // 超管专属端点一律 403。
    for uri in [
        "/api/admin/users",
        "/api/admin/invites",
        "/api/admin/oauth-providers",
        "/api/admin/settings",
        "/api/admin/alerts",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅超级管理员可操作", "{uri}");
    }

    let patch = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"register_enabled": false}),
            &auth
        )
    );
    let patch = assert_status!(patch, StatusCode::FORBIDDEN);
    assert_eq!(patch.detail(), "仅超级管理员可操作");

    let create_invite = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &auth)
    );
    assert_status!(create_invite, StatusCode::FORBIDDEN);

    let revoke = send!(app, delete_with("/api/admin/invites/1", &auth));
    assert_status!(revoke, StatusCode::FORBIDDEN);

    let create_provider = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": "x",
                "display_name": "x",
                "client_id": "x",
                "client_secret": "x",
                "authorization_url": "https://x.example/auth",
                "token_url": "https://x.example/token",
                "userinfo_url": "https://x.example/me",
            }),
            &auth
        )
    );
    assert_status!(create_provider, StatusCode::FORBIDDEN);

    // 统计对普通用户开放，但只统计自己。
    let stats = send!(app, get_with("/api/stats", &auth));
    let stats = assert_status!(stats, StatusCode::OK);
    assert_eq!(stats.json()["scope"], json!("mine"));

    // 停用账号的会话被拒绝。
    let disabled = make_account(
        &fixture,
        "disabled",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_DISABLED,
    )
    .await;
    let disabled_token = token_for(&fixture, disabled.id).await;
    let reply = send!(
        app,
        get_with("/api/bot-profiles", &cookies(&disabled_token))
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "账号已停用");
}

#[actix_web::test]
async fn alerts_list_contract_and_super_admin_only() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let (_, token) = make_admin(&fixture, "alerts").await;
    let now = Utc::now().naive_utc();
    let firing_kind = format!("test_alert_firing_{}", fixture.prefix);
    let resolved_kind = format!("test_alert_resolved_{}", fixture.prefix);
    for (kind, status, resolved_at) in [
        (&firing_kind, "firing", None),
        (
            &resolved_kind,
            "resolved",
            Some(now - ChronoDuration::minutes(1)),
        ),
    ] {
        sqlx::query(
            "INSERT INTO system_alerts \
             (severity, alert_type, dedupe_key, status, title, body, first_seen_at, last_seen_at, \
              resolved_at, created_at, updated_at) \
             VALUES ('P0', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(format!("{kind}:dedupe"))
        .bind(status)
        .bind(format!("{kind} 标题"))
        .bind(format!("{kind} 正文"))
        .bind(now - ChronoDuration::minutes(5))
        .bind(now)
        .bind(resolved_at)
        .bind(now - ChronoDuration::minutes(5))
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("插入告警失败");
    }

    let app = app!(fixture.state.clone());
    let auth = cookies(&token);
    let reply = send!(app, get_with("/api/admin/alerts", &auth));
    let reply = assert_status!(reply, StatusCode::OK);
    let body = reply.json();
    let rows = body.as_array().expect("告警列表应为数组");
    let firing = rows
        .iter()
        .find(|row| row["kind"] == firing_kind)
        .expect("缺少 firing 告警");
    assert_eq!(firing["level"], "P0");
    assert_eq!(firing["status"], "active");
    assert_eq!(firing["title"], format!("{firing_kind} 标题"));
    assert_eq!(firing["message"], format!("{firing_kind} 正文"));
    assert!(firing["created_at"].as_str().is_some());
    assert_eq!(firing["recovered_at"], Value::Null);

    let resolved = rows
        .iter()
        .find(|row| row["kind"] == resolved_kind)
        .expect("缺少 resolved 告警");
    assert_eq!(resolved["status"], "recovered");
    assert!(resolved["recovered_at"].as_str().is_some());

    let (_, user_token) = make_user(&fixture, "alerts-user").await;
    let reply = send!(app, get_with("/api/admin/alerts", &cookies(&user_token)));
    assert_status!(reply, StatusCode::FORBIDDEN);
}

#[actix_web::test]
async fn super_admin_writes_require_recent_step_up() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, token) = make_admin(&fixture, "stepup").await;
    let auth = cookies(&token);

    let read = send!(app, get_with("/api/admin/users", &auth));
    assert_status!(read, StatusCode::OK);

    sqlx::query("UPDATE sessions SET verified_at = ? WHERE token_hash = ?")
        .bind(Utc::now().naive_utc() - ChronoDuration::minutes(11))
        .bind(sessions::hash_token(&token))
        .execute(&fixture.pool)
        .await
        .expect("过期 step-up 失败");
    let stale = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &auth)
    );
    let stale = assert_status!(stale, StatusCode::FORBIDDEN);
    assert_eq!(stale.detail(), "请重新验证身份后再操作");

    let verified = send!(
        app,
        post_json_with("/api/auth/me/verify", &json!({"password": PASSWORD}), &auth)
    );
    assert_status!(verified, StatusCode::OK);
    let fresh = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &auth)
    );
    assert_status!(fresh, StatusCode::CREATED);
}

// ------------------------------------------------------------------------- 机器人

#[actix_web::test]
async fn bot_create_validates_qq_host_allowlist() {
    // 与 test_create_bot_rejects_qq_host_outside_allowlist
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "host").await;
    let auth = cookies(&token);

    let ok = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "白名单机器人",
                "qq_appid": "102000002",
                "qq_app_secret": "s",
                "qq_host": "https://api.bot.qq.com",
            }),
            &auth
        )
    );
    let ok = assert_status!(ok, StatusCode::CREATED);
    assert!(ok.json()["id"].as_i64().unwrap() > 0);

    let bad_host = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "白名单机器人",
                "qq_appid": "102000002",
                "qq_app_secret": "s",
                "qq_host": "https://169.254.169.254",
            }),
            &auth
        )
    );
    let bad_host = assert_status!(bad_host, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_host.detail(), "QQ 接口地址不在允许的主机列表中");

    let bad_scheme = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "x",
                "qq_appid": "1",
                "qq_app_secret": "s",
                "qq_host": "http://api.bot.qq.com",
            }),
            &auth
        )
    );
    let bad_scheme = assert_status!(bad_scheme, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        bad_scheme.detail(),
        "QQ 接口地址必须是以 https:// 开头的完整地址"
    );

    for (host, expected) in [
        ("https://api.bot.qq.com:8443", "默认端口 443"),
        ("https://api.bot.qq.com/v2", "不能包含路径"),
        ("https://user@api.bot.qq.com", "不能包含用户信息"),
    ] {
        let reply = send!(
            app,
            post_json_with(
                "/api/bot-profiles",
                &json!({
                    "name": "x",
                    "qq_appid": "hostcase",
                    "qq_app_secret": "s",
                    "qq_host": host,
                }),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains(expected),
            "host={host} detail={}",
            reply.detail()
        );
    }

    let bad_openid = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "x",
                "qq_appid": "openidbad",
                "qq_app_secret": "s",
                "default_openids": ["ok", "bad/path"],
            }),
            &auth
        )
    );
    let bad_openid = assert_status!(bad_openid, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        bad_openid.detail().contains("只能包含字母"),
        "{}",
        bad_openid.detail()
    );

    let bad_group = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "x",
                "qq_appid": "groupbad",
                "qq_app_secret": "s",
                "default_group_openid": "g/1",
            }),
            &auth
        )
    );
    let bad_group = assert_status!(bad_group, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        bad_group.detail().contains("只能包含字母"),
        "{}",
        bad_group.detail()
    );

    let empty_name = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "", "qq_appid": "1", "qq_app_secret": "s"}),
            &auth
        )
    );
    let empty_name = assert_status!(empty_name, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(empty_name.detail(), "名称至少 1 个字符");

    let too_many = (0..51).map(|index| format!("u{index}")).collect::<Vec<_>>();
    let too_many = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "x",
                "qq_appid": "1",
                "qq_app_secret": "s",
                "default_openids": too_many,
            }),
            &auth
        )
    );
    let too_many = assert_status!(too_many, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(too_many.detail(), "默认目标最多 50 个");

    // 只有第一个请求成功。
    let list = send!(app, get_with("/api/bot-profiles", &auth));
    let list = assert_status!(list, StatusCode::OK);
    assert_eq!(list.json().as_array().unwrap().len(), 1);
}

#[actix_web::test]
async fn bot_profile_crud_and_secret_masking() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "botcrud").await;
    let auth = cookies(&token);

    let plaintext = "super-secret-value-1234";
    let created = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "主机器人",
                "qq_appid": "102000001",
                "qq_app_secret": plaintext,
                "default_openids": [" u1 ", "", "u2"],
                "default_group_openid": "g1",
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED);
    let bot_id = created.json()["id"].as_i64().unwrap();

    let list = send!(app, get_with("/api/bot-profiles", &auth));
    let list = assert_status!(list, StatusCode::OK);
    let item = &list.json()[0];
    assert_eq!(item["id"], json!(bot_id));
    assert_eq!(item["owner_email"], json!(user.email));
    assert_eq!(item["owner_name"], json!(user.name));
    assert_eq!(item["qq_appid"], json!("102000001"));
    assert_eq!(item["qq_host"], json!("https://api.bot.qq.com"));
    assert_eq!(item["default_openids"], json!(["u1", "u2"]));
    assert_eq!(item["default_group_openid"], json!("g1"));
    assert_eq!(item["enabled"], json!(true));
    assert_eq!(item["has_secret"], json!(true));

    let stored: String = sqlx::query_scalar("SELECT qq_app_secret FROM bot_profiles WHERE id = ?")
        .bind(bot_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert!(stored.starts_with("enc1:"), "{stored}");
    assert!(!stored.contains(plaintext));
    let masked = mask_expected(&stored);
    assert_eq!(item["qq_app_secret_masked"], json!(masked));
    assert!(!list.text().contains(plaintext), "列表不得回显明文密钥");

    // 修改：名称、密钥、主机（带尾斜杠应被规范化）、目标与启用状态。
    let patched = send!(
        app,
        patch_json_with(
            &format!("/api/bot-profiles/{bot_id}"),
            &json!({
                "name": "改过的机器人",
                "qq_app_secret": "rotated-secret-abcdef",
                "qq_host": "https://api.bot.qq.com/",
                "default_openids": ["x"],
                "default_group_openid": "",
                "enabled": false,
            }),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK);
    assert_eq!(patched.json(), json!({"id": bot_id}));

    let list = send!(app, get_with("/api/bot-profiles", &auth));
    let list = assert_status!(list, StatusCode::OK);
    let item = &list.json()[0];
    assert_eq!(item["name"], json!("改过的机器人"));
    assert_eq!(item["qq_host"], json!("https://api.bot.qq.com"));
    assert_eq!(item["default_openids"], json!(["x"]));
    assert_eq!(item["default_group_openid"], Value::Null);
    assert_eq!(item["enabled"], json!(false));
    let stored_after: String =
        sqlx::query_scalar("SELECT qq_app_secret FROM bot_profiles WHERE id = ?")
            .bind(bot_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stored_after.starts_with("enc1:"));
    assert_ne!(stored_after, stored);
    assert_eq!(
        item["qq_app_secret_masked"],
        json!(mask_expected(&stored_after))
    );

    // 空串清空密钥。
    let cleared = send!(
        app,
        patch_json_with(
            &format!("/api/bot-profiles/{bot_id}"),
            &json!({"qq_app_secret": ""}),
            &auth
        )
    );
    assert_status!(cleared, StatusCode::OK);
    let list = send!(app, get_with("/api/bot-profiles", &auth));
    let item = &list.json()[0];
    assert_eq!(item["qq_app_secret_masked"], json!(""));
    assert_eq!(item["has_secret"], json!(false));

    let deleted = send!(
        app,
        delete_with(&format!("/api/bot-profiles/{bot_id}"), &auth)
    );
    let deleted = assert_status!(deleted, StatusCode::OK);
    assert_eq!(deleted.json(), json!({"ok": true}));

    let list = send!(app, get_with("/api/bot-profiles", &auth));
    assert_eq!(list.json(), json!([]));

    let missing = send!(
        app,
        delete_with(&format!("/api/bot-profiles/{bot_id}"), &auth)
    );
    let missing = assert_status!(missing, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "机器人配置不存在");
}

#[actix_web::test]
async fn bot_appid_is_unique_per_owner() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "appid").await;

    let first = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "主机器人", "qq_appid": "dup-app", "qq_app_secret": "s"}),
            &cookies(&token)
        )
    );
    let first = assert_status!(first, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    let duplicate = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "重复", "qq_appid": "dup-app", "qq_app_secret": "s"}),
            &cookies(&token)
        )
    );
    let duplicate = assert_status!(duplicate, StatusCode::CONFLICT);
    assert_eq!(duplicate.detail(), "该 AppID 已绑定到您的其他机器人");

    let second = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "副机器人", "qq_appid": "other-app", "qq_app_secret": "s"}),
            &cookies(&token)
        )
    );
    let second = assert_status!(second, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    let patch = send!(
        app,
        patch_json_with(
            &format!("/api/bot-profiles/{second}"),
            &json!({"qq_appid": "dup-app"}),
            &cookies(&token)
        )
    );
    assert_status!(patch, StatusCode::CONFLICT);

    // 不同用户可以使用相同 AppID，互不影响。
    let (_other, other_token) = make_user(&fixture, "appid2").await;
    let other = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "他人机器人", "qq_appid": "dup-app", "qq_app_secret": "s"}),
            &cookies(&other_token)
        )
    );
    let other = assert_status!(other, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    assert_ne!(first, other);
}

#[actix_web::test]
async fn bot_ownership_isolation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, admin_token) = make_admin(&fixture, "botadmin").await;
    let (user, user_token) = make_user(&fixture, "botuser").await;

    let admin_bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "管理员机器人", "qq_appid": "1", "qq_app_secret": "s"}),
            &cookies(&admin_token)
        )
    );
    let admin_bot = assert_status!(admin_bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();

    let user_bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "用户机器人", "qq_appid": "2", "qq_app_secret": "s"}),
            &cookies(&user_token)
        )
    );
    let user_bot = assert_status!(user_bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();

    // 普通用户看不到、也改不了他人的机器人。
    let list = send!(app, get_with("/api/bot-profiles", &cookies(&user_token)));
    let list = assert_status!(list, StatusCode::OK);
    assert_eq!(
        list.json(),
        json!([{
            "id": user_bot,
            "owner_user_id": user.id,
            "owner_email": user.email,
            "owner_name": user.name,
            "name": "用户机器人",
            "qq_appid": "2",
            "qq_app_secret_masked": mask_expected(
                &sqlx::query_scalar::<_, String>("SELECT qq_app_secret FROM bot_profiles WHERE id = ?")
                    .bind(user_bot)
                    .fetch_one(&fixture.pool)
                    .await
                    .unwrap()
            ),
            "has_secret": true,
            "qq_host": "https://api.bot.qq.com",
            "default_openids": [],
            "default_group_openid": null,
            "enabled": true,
        }])
    );

    let hijack = send!(
        app,
        patch_json_with(
            &format!("/api/bot-profiles/{admin_bot}"),
            &json!({"name": "hijack"}),
            &cookies(&user_token)
        )
    );
    let hijack = assert_status!(hijack, StatusCode::NOT_FOUND);
    assert_eq!(hijack.detail(), "机器人配置不存在");

    let remove = send!(
        app,
        delete_with(
            &format!("/api/bot-profiles/{admin_bot}"),
            &cookies(&user_token)
        )
    );
    assert_status!(remove, StatusCode::NOT_FOUND);

    // 超级管理员可见全部用户资源。
    let all = send!(app, get_with("/api/bot-profiles", &cookies(&admin_token)));
    let all = assert_status!(all, StatusCode::OK);
    let rows = all.json();
    let find = |id: i64| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(id))
            .cloned()
            .unwrap_or_else(|| panic!("管理员列表缺少机器人 {id}"))
    };
    assert_eq!(find(admin_bot)["owner_email"], json!(admin.email));
    assert_eq!(find(admin_bot)["owner_name"], json!(admin.name));
    assert_eq!(find(user_bot)["owner_email"], json!(user.email));
    assert_eq!(find(user_bot)["owner_name"], json!(user.name));

    let stats = send!(app, get_with("/api/stats", &cookies(&admin_token)));
    assert_eq!(
        assert_status!(stats, StatusCode::OK).json()["scope"],
        json!("all")
    );
}

// ------------------------------------------------------------------------- 通道

#[actix_web::test]
async fn channel_crud_rotate_and_secret() {
    // 以及 test_admin_api.py 中的通道 CRUD 契约
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "channel").await;
    let auth = cookies(&token);

    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "通道机器人", "qq_appid": "1", "qq_app_secret": "s"}),
            &auth
        )
    );
    let bot_id = assert_status!(bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();

    let dingtalk = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "dingtalk", "push_source": "订单系统", "bot_profile_id": bot_id}),
            &auth
        )
    );
    let dingtalk = assert_status!(dingtalk, StatusCode::CREATED).json();
    let dingtalk_id = dingtalk["id"].as_i64().unwrap();
    let dingtalk_token = dingtalk["webhook_token"].as_str().unwrap().to_string();
    assert_eq!(dingtalk_token.len(), 32);
    assert!(dingtalk.get("secret").is_none());

    let list = send!(app, get_with("/api/channels", &auth));
    let list = assert_status!(list, StatusCode::OK);
    let item = &list.json()[0];
    assert_eq!(item["id"], json!(dingtalk_id));
    assert_eq!(item["hook_type"], json!("dingtalk"));
    assert_eq!(item["push_source"], json!("订单系统"));
    assert_eq!(item["bot_profile_id"], json!(bot_id));
    assert_eq!(item["owner_email"], json!(user.email));
    assert_eq!(item["owner_name"], json!(user.name));
    // 令牌只存哈希，列表不再返回明文。
    assert!(item.get("webhook_token").is_none());
    assert_eq!(item["has_secret"], json!(false));
    assert_eq!(item["enabled"], json!(true));
    let url = item["webhook_url"].as_str().unwrap();
    assert!(url.ends_with("/webhook/dingtalk"), "{url}");
    assert!(!url.contains(&dingtalk_token));

    // 库里只有哈希，明文不可还原。
    let stored_hash: String =
        sqlx::query_scalar("SELECT webhook_token_hash FROM channels WHERE id = ?")
            .bind(dingtalk_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored_hash, sessions::hash_token(&dingtalk_token));
    assert_ne!(stored_hash, dingtalk_token);

    let patched = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{dingtalk_id}"),
            &json!({"enabled": false}),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK);
    assert_eq!(patched.json(), json!({"id": dingtalk_id, "enabled": false}));
    let list = send!(app, get_with("/api/channels", &auth));
    assert_eq!(list.json()[0]["enabled"], json!(false));

    let rotated = send!(
        app,
        post_json_with(
            &format!("/api/channels/{dingtalk_id}/rotate"),
            &json!({}),
            &auth
        )
    );
    let rotated = assert_status!(rotated, StatusCode::OK).json();
    let new_token = rotated["webhook_token"].as_str().unwrap();
    assert_ne!(new_token, dingtalk_token);
    assert_eq!(new_token.len(), 32);
    assert!(rotated.get("secret").is_none());

    // GitHub 通道：创建时生成签名密钥，轮换时 token 与 secret 一起变化。
    let github = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "github", "bot_profile_id": bot_id}),
            &auth
        )
    );
    let github = assert_status!(github, StatusCode::CREATED).json();
    let github_id = github["id"].as_i64().unwrap();
    let github_token = github["webhook_token"].as_str().unwrap().to_string();
    let github_secret = github["secret"].as_str().unwrap().to_string();
    assert!(!github_secret.is_empty());
    assert!(
        github["webhook_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/webhook/github/{github_token}"))
    );

    let stored_extra: Value = sqlx::query_scalar("SELECT extra FROM channels WHERE id = ?")
        .bind(github_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    let secret_cipher = stored_extra["secret_cipher"].as_str().unwrap();
    assert!(secret_cipher.starts_with("enc1:"));
    assert!(!secret_cipher.contains(&github_secret));

    let github_rotated = send!(
        app,
        post_json_with(
            &format!("/api/channels/{github_id}/rotate"),
            &json!({}),
            &auth
        )
    );
    let github_rotated = assert_status!(github_rotated, StatusCode::OK).json();
    assert_ne!(
        github_rotated["webhook_token"].as_str().unwrap(),
        github_token
    );
    assert_ne!(github_rotated["secret"].as_str().unwrap(), github_secret);

    // 非法钩子类型与越权操作。
    let bad_hook_type = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "slack", "bot_profile_id": bot_id}),
            &auth
        )
    );
    let bad_hook_type = assert_status!(bad_hook_type, StatusCode::BAD_REQUEST);
    assert_eq!(bad_hook_type.detail(), "钩子类型不受支持");

    let too_long_source = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "push_source": "x".repeat(65),
                "bot_profile_id": bot_id
            }),
            &auth
        )
    );
    let too_long_source = assert_status!(too_long_source, StatusCode::BAD_REQUEST);
    assert_eq!(too_long_source.detail(), "推送来源最长为 64 个字符");

    let (_other, other_token) = make_user(&fixture, "channelother").await;
    let other_auth = cookies(&other_token);
    let foreign_create = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "dingtalk", "bot_profile_id": bot_id}),
            &other_auth
        )
    );
    let foreign_create = assert_status!(foreign_create, StatusCode::NOT_FOUND);
    assert_eq!(foreign_create.detail(), "机器人配置不存在");

    let foreign_patch = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{dingtalk_id}"),
            &json!({"enabled": true}),
            &other_auth
        )
    );
    let foreign_patch = assert_status!(foreign_patch, StatusCode::NOT_FOUND);
    assert_eq!(foreign_patch.detail(), "通道不存在");

    let deleted = send!(
        app,
        delete_with(&format!("/api/channels/{dingtalk_id}"), &auth)
    );
    assert_eq!(
        assert_status!(deleted, StatusCode::OK).json(),
        json!({"ok": true})
    );
    let list = send!(app, get_with("/api/channels", &auth));
    let rows = list.json();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != json!(dingtalk_id))
    );
}

// ------------------------------------------------------------------------- 插件

#[actix_web::test]
async fn plugin_metadata_is_user_readable_and_toggle_super_admin_only() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, user_token) = make_user(&fixture, "pluguser").await;
    let (_admin, admin_token) = make_admin(&fixture, "plugadmin").await;
    sqlx::query("UPDATE plugins SET enabled = TRUE")
        .execute(&fixture.pool)
        .await
        .expect("重置插件状态失败");

    // /api/admin/* 一律要求超管；普通用户从 /api/plugins 读取元数据。
    let denied_list = send!(app, get_with("/api/admin/plugins", &cookies(&user_token)));
    assert_status!(denied_list, StatusCode::FORBIDDEN);

    let list = send!(app, get_with("/api/plugins", &cookies(&user_token)));
    let list = assert_status!(list, StatusCode::OK).json();
    let rows = list.as_array().expect("插件列表必须是数组");
    // 自定义插件由独立接口管理；这里只断言内置插件数量，避免受其它用例残留影响。
    assert_eq!(
        rows.iter()
            .filter(|row| row["source"] == json!("builtin"))
            .count(),
        5
    );
    // 普通用户看不到全站通道数；该用户没有通道，所有计数应为 0。
    assert!(
        rows.iter().all(|row| row["channel_count"] == json!(0)),
        "普通用户插件列表不应暴露全站通道数"
    );

    let feishu = rows
        .iter()
        .find(|row| row["id"] == json!("feishu"))
        .expect("缺少飞书插件");
    assert_eq!(feishu["available"], json!(true));
    assert_eq!(feishu["installed"], json!(true));
    assert_eq!(feishu["enabled"], json!(true));
    assert_eq!(feishu["source"], json!("builtin"));
    assert!(
        feishu["webhook_url"]
            .as_str()
            .unwrap()
            .ends_with("/webhook/feishu")
    );

    let github = rows
        .iter()
        .find(|row| row["id"] == json!("github"))
        .expect("缺少 GitHub 插件");
    assert!(
        github["webhook_url"]
            .as_str()
            .unwrap()
            .ends_with("/webhook/github/{token}")
    );
    assert_eq!(github["channel_fields"][0]["key"], json!("secret"));

    let denied = send!(
        app,
        patch_json_with(
            "/api/admin/plugins/feishu",
            &json!({"enabled": false}),
            &cookies(&user_token)
        )
    );
    assert_status!(denied, StatusCode::FORBIDDEN);

    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/plugins/feishu",
            &json!({"enabled": false}),
            &cookies(&admin_token)
        )
    );
    let patched = assert_status!(patched, StatusCode::OK).json();
    assert_eq!(patched["enabled"], json!(false));

    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "插件机器人", "qq_appid": "1", "qq_app_secret": "s"}),
            &cookies(&admin_token)
        )
    );
    let bot_id = assert_status!(bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();

    let blocked = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "feishu", "bot_profile_id": bot_id}),
            &cookies(&admin_token)
        )
    );
    let blocked = assert_status!(blocked, StatusCode::BAD_REQUEST);
    assert_eq!(blocked.detail(), "插件未启用");

    let audit: (String,) = sqlx::query_as(
        "SELECT action FROM admin_audit_logs WHERE action = 'plugin.disable' \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&fixture.pool)
    .await
    .expect("缺少插件停用审计");
    assert_eq!(audit.0, "plugin.disable");

    let enabled = send!(
        app,
        patch_json_with(
            "/api/admin/plugins/feishu",
            &json!({"enabled": true}),
            &cookies(&admin_token)
        )
    );
    let enabled = assert_status!(enabled, StatusCode::OK).json();
    assert_eq!(enabled["enabled"], json!(true));
}

#[actix_web::test]
async fn custom_plugin_crud_validation_and_channel_lifecycle() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "customadmin").await;
    let (_user, user_token) = make_user(&fixture, "customuser").await;
    let auth = cookies(&admin_token);

    // 仅超级管理员可管理自定义插件。
    assert_status!(
        send!(
            app,
            get_with("/api/admin/custom-plugins", &cookies(&user_token))
        ),
        StatusCode::FORBIDDEN
    );
    assert_status!(
        send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({"slug": "forbidden", "name": "无权限"}),
                &cookies(&user_token)
            )
        ),
        StatusCode::FORBIDDEN
    );

    let suffix = fixture.prefix.clone();
    let slug = format!("{suffix}-order");
    let plugin_id = format!("custom-{slug}");

    // 字段映射类型非法。
    assert_status!(
        send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({
                    "slug": format!("{suffix}-bad"),
                    "name": "非法映射",
                    "message_rules": {"title": 1},
                }),
                &auth
            )
        ),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": slug,
                "name": "订单自定义",
                "description": "测试插件",
                "delivery_headers": ["X-Delivery-Id", "x-request-id", "X-Delivery-Id"],
                "message_rules": {"title": "$.title", "content": "$.content"},
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    assert_eq!(created["slug"], json!(slug));
    assert_eq!(created["hook_type"], json!(plugin_id));
    assert_eq!(created["enabled"], json!(true));
    assert_eq!(
        created["delivery_headers"],
        json!(["X-Delivery-Id", "x-request-id"])
    );
    assert_eq!(created["message_rules"]["content"], json!("$.content"));
    let url = created["webhook_url"].as_str().expect("缺少 webhook_url");
    assert!(url.ends_with(&format!("/webhook/{plugin_id}")), "{url}");

    // 重复 slug 映射为 409。
    assert_status!(
        send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({"slug": slug, "name": "重复"}),
                &auth
            )
        ),
        StatusCode::CONFLICT
    );

    // MariaDB/MySQL 的 JSON 列可正常解码。
    let (headers, rules): (Value, Value) =
        sqlx::query_as("SELECT delivery_headers, message_rules FROM custom_plugins WHERE slug = ?")
            .bind(&slug)
            .fetch_one(&fixture.pool)
            .await
            .expect("读取自定义插件失败");
    assert_eq!(headers, json!(["X-Delivery-Id", "x-request-id"]));
    assert_eq!(rules["content"], json!("$.content"));

    let list = assert_status!(
        send!(app, get_with("/api/admin/custom-plugins", &auth)),
        StatusCode::OK
    )
    .json();
    assert!(
        list.as_array()
            .expect("自定义插件列表必须是数组")
            .iter()
            .any(|row| row["slug"] == json!(slug))
    );

    // 自定义插件以普通插件身份出现在插件列表中，供通道创建使用。
    let plugins = assert_status!(
        send!(app, get_with("/api/admin/plugins", &auth)),
        StatusCode::OK
    )
    .json();
    assert!(
        plugins
            .as_array()
            .expect("插件列表必须是数组")
            .iter()
            .any(|row| row["id"] == json!(plugin_id))
    );

    // 创建机器人 + 通道：Webhook 地址必须包含本次下发的 token。
    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "自定义机器人", "qq_appid": "1", "qq_app_secret": "s"}),
            &auth
        )
    );
    let bot_id = assert_status!(bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": plugin_id, "bot_profile_id": bot_id}),
            &auth
        )
    );
    let channel = assert_status!(channel, StatusCode::CREATED).json();
    let channel_id = channel["id"].as_i64().unwrap();
    let token = channel["webhook_token"].as_str().unwrap().to_string();
    let secret = channel["secret"]
        .as_str()
        .expect("自定义通道缺少签名密钥")
        .to_string();
    let channel_url = channel["webhook_url"].as_str().unwrap();
    assert!(
        channel_url.ends_with(&format!("/webhook/{plugin_id}")),
        "{channel_url}"
    );

    let body = json!({"title": "自定义签名", "content": "验签通过"});
    let missing = custom_webhook_request(&plugin_id, &body, &token, &secret, Some("sha256=bad"));
    let missing = send!(app, missing);
    assert_status!(missing, StatusCode::UNAUTHORIZED);
    let valid = custom_webhook_request(&plugin_id, &body, &token, &secret, None);
    let valid = send!(app, valid);
    let valid = assert_status!(valid, StatusCode::BAD_REQUEST);
    assert!(valid.text().contains("通道没有可用的投递目标"));

    // 停用后从插件注册表移除，重新启用后恢复。
    let disabled = send!(
        app,
        patch_json_with(
            &format!("/api/admin/custom-plugins/{slug}"),
            &json!({"enabled": false}),
            &auth
        )
    );
    assert_status!(disabled, StatusCode::OK);
    let plugins = assert_status!(
        send!(app, get_with("/api/admin/plugins", &auth)),
        StatusCode::OK
    )
    .json();
    assert!(
        !plugins
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(plugin_id))
    );
    let enabled = send!(
        app,
        patch_json_with(
            &format!("/api/admin/custom-plugins/{slug}"),
            &json!({"enabled": true}),
            &auth
        )
    );
    assert_status!(enabled, StatusCode::OK);

    // 删除：插件行删除，同 hook_type 的通道自动停用但数据保留。
    assert_status!(
        send!(
            app,
            delete_with(&format!("/api/admin/custom-plugins/{slug}"), &auth)
        ),
        StatusCode::OK
    );
    let plugin_row: Option<(String,)> = sqlx::query_as("SELECT id FROM plugins WHERE id = ?")
        .bind(&plugin_id)
        .fetch_optional(&fixture.pool)
        .await
        .expect("查询插件安装行失败");
    assert!(plugin_row.is_none());
    let channel_enabled: bool = sqlx::query_scalar("SELECT enabled FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询通道失败");
    assert!(!channel_enabled);

    // slug 边界：25/26/64 字符可创建，65 字符拒绝。
    let unique = uuid::Uuid::new_v4().simple().to_string();
    for length in [25usize, 26, 64] {
        let boundary_slug = if length <= unique.len() {
            unique[..length].to_string()
        } else {
            format!("{unique}{}", "a".repeat(length - unique.len()))
        };
        assert_status!(
            send!(
                app,
                post_json_with(
                    "/api/admin/custom-plugins",
                    &json!({"slug": boundary_slug, "name": "边界"}),
                    &auth
                )
            ),
            StatusCode::CREATED
        );
        assert_status!(
            send!(
                app,
                delete_with(&format!("/api/admin/custom-plugins/{boundary_slug}"), &auth)
            ),
            StatusCode::OK
        );
    }
    let too_long = format!("{unique}{}", "a".repeat(64 - unique.len() + 1));
    assert_status!(
        send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({"slug": too_long, "name": "超长"}),
                &auth
            )
        ),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[actix_web::test]
async fn custom_plugin_token_only_channel_lifecycle() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "tokenonlyadmin").await;
    let auth = cookies(&admin_token);

    let slug = format!("{}-tokenonly", fixture.prefix);
    let plugin_id = format!("custom-{slug}");
    let created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": slug,
                "name": "Token-only 自定义插件",
                "message_rules": {"title": "$.title", "content": "$.content"},
            }),
            &auth
        )
    );
    assert_status!(created, StatusCode::CREATED);

    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "Token-only 机器人", "qq_appid": "token-only", "qq_app_secret": "s"}),
            &auth
        )
    );
    let bot_id = assert_status!(bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();

    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": plugin_id,
                "bot_profile_id": bot_id,
                "auth_mode": "token",
            }),
            &auth
        )
    );
    let channel = assert_status!(channel, StatusCode::CREATED).json();
    let channel_id = channel["id"].as_i64().unwrap();
    let token = channel["webhook_token"].as_str().unwrap().to_string();
    assert_eq!(channel["auth_mode"], json!("token"));
    assert!(
        channel.get("secret").is_none(),
        "token-only 通道不应返回 Secret"
    );

    let uri = format!("/webhook/{plugin_id}");
    let body = json!({"title": "Token-only", "content": "无需签名头"});
    let request = TestRequest::default()
        .method(Method::POST)
        .uri(&uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token.as_str()))
        .set_payload(serde_json::to_vec(&body).expect("序列化自定义 Webhook 失败"));
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert!(
        reply.text().contains("通道没有可用的投递目标"),
        "token-only 请求应通过鉴权并进入目标解析"
    );

    let channels =
        assert_status!(send!(app, get_with("/api/channels", &auth)), StatusCode::OK).json();
    let listed = channels
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(channel_id))
        .expect("通道列表中缺少 token-only 通道");
    assert_eq!(listed["auth_mode"], json!("token"));
    assert_eq!(listed["has_secret"], json!(false));

    let rotated = send!(
        app,
        post_json_with(
            &format!("/api/channels/{channel_id}/rotate"),
            &json!({}),
            &auth
        )
    );
    let rotated = assert_status!(rotated, StatusCode::OK).json();
    assert_eq!(rotated["auth_mode"], json!("token"));
    assert!(
        rotated.get("secret").is_none(),
        "轮换不应为 token-only 通道生成 Secret"
    );

    let extra: Value = sqlx::query_scalar("SELECT extra FROM channels WHERE id = ?")
        .bind(channel_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("读取 token-only 通道配置失败");
    assert_eq!(extra["auth_mode"], json!("token"));
    assert!(extra.get("secret_cipher").is_none());

    let github = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "github",
                "bot_profile_id": bot_id,
                "auth_mode": "token",
            }),
            &auth
        )
    );
    assert_status!(github, StatusCode::BAD_REQUEST);

    let invalid = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": plugin_id,
                "bot_profile_id": bot_id,
                "auth_mode": "invalid",
            }),
            &auth
        )
    );
    assert_status!(invalid, StatusCode::UNPROCESSABLE_ENTITY);
}

// ------------------------------------------------------------------------- 日志

#[actix_web::test]
async fn logs_pagination_and_filters() {
    // test_failure_returns_502_and_logs_error 的读取侧）
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_user(&fixture, "logs").await;
    let auth = cookies(&owner_token);
    let (other, other_token) = make_user(&fixture, "logsother").await;

    let keyword = format!("{}-kw", fixture.prefix);
    let now = Utc::now().naive_utc();
    let mut ids = Vec::new();
    for index in 0..25 {
        let hook_type = if index % 2 == 0 { "dingtalk" } else { "wecom" };
        let push_source = if index % 2 == 0 {
            "订单系统"
        } else {
            "监控告警"
        };
        let status = if index % 2 == 0 { "success" } else { "failed" };
        let preview = if index % 5 == 0 {
            format!("{keyword}-{index}")
        } else {
            format!("{}-plain-{index}", fixture.prefix)
        };
        let request_id = format!("{}-log-{index}", fixture.prefix);
        ids.push(
            insert_push_log(
                &fixture,
                owner.id,
                hook_type,
                push_source,
                status,
                &preview,
                &request_id,
                now - ChronoDuration::seconds(index as i64),
            )
            .await,
        );
    }

    // 默认分页。
    let first = send!(app, get_with("/api/logs", &auth));
    let first = assert_status!(first, StatusCode::OK).json();
    assert_eq!(first["total"], json!(25));
    assert_eq!(first["page"], json!(1));
    assert_eq!(first["page_size"], json!(20));
    assert_eq!(first["items"].as_array().unwrap().len(), 20);
    let first_item = &first["items"][0];
    assert_eq!(first_item["owner_email"], json!(owner.email));
    assert_eq!(first_item["hook_type"], json!("dingtalk"));
    assert_eq!(first_item["push_source"], json!("订单系统"));
    assert_eq!(first_item["status"], json!("success"));
    assert_eq!(
        first_item["target"],
        json!(format!("user:{}-log-24", fixture.prefix))
    );
    assert!(first_item["created_at"].as_str().is_some());
    assert_eq!(first_item["duration_ms"], json!(12.5));

    // 分页边界。
    let page_two = send!(app, get_with("/api/logs?page=2&page_size=10", &auth));
    let page_two = assert_status!(page_two, StatusCode::OK).json();
    assert_eq!(page_two["page"], json!(2));
    assert_eq!(page_two["page_size"], json!(10));
    assert_eq!(page_two["items"].as_array().unwrap().len(), 10);
    let page_three = send!(app, get_with("/api/logs?page=3&page_size=10", &auth));
    let page_three = assert_status!(page_three, StatusCode::OK).json();
    assert_eq!(page_three["items"].as_array().unwrap().len(), 5);

    // 钩子类型、状态、关键词过滤。
    let dingtalk = send!(app, get_with("/api/logs?hook_type=dingtalk", &auth));
    let dingtalk = assert_status!(dingtalk, StatusCode::OK).json();
    assert_eq!(dingtalk["total"], json!(13));
    assert!(
        dingtalk["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["hook_type"] == json!("dingtalk"))
    );

    let failed = send!(app, get_with("/api/logs?status=failed", &auth));
    let failed = assert_status!(failed, StatusCode::OK).json();
    assert_eq!(failed["total"], json!(12));
    assert_eq!(failed["items"][0]["error_code"], json!("50012"));

    let keyword_rows = send!(
        app,
        get_with(&format!("/api/logs?keyword={keyword}"), &auth)
    );
    let keyword_rows = assert_status!(keyword_rows, StatusCode::OK).json();
    assert_eq!(keyword_rows["total"], json!(5));

    let combined = send!(
        app,
        get_with("/api/logs?hook_type=wecom&status=failed", &auth)
    );
    let combined = assert_status!(combined, StatusCode::OK).json();
    assert_eq!(combined["total"], json!(12));

    // 非法分页参数。
    for query in [
        "page=0",
        "page=10001",
        "page=abc",
        "page_size=0",
        "page_size=201",
        "page_size=abc",
    ] {
        let reply = send!(app, get_with(&format!("/api/logs?{query}"), &auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!reply.detail().is_empty(), "{query}");
    }

    // 超管按关键词可见全部用户的日志。
    let (_admin, admin_token) = make_admin(&fixture, "logsadmin").await;
    let super_rows = send!(
        app,
        get_with(
            &format!("/api/logs?keyword={keyword}"),
            &cookies(&admin_token)
        )
    );
    let super_rows = assert_status!(super_rows, StatusCode::OK).json();
    assert_eq!(super_rows["total"], json!(5));

    // 详情：本人可读，他人 404。
    let detail_id = ids[7];
    let detail = send!(app, get_with(&format!("/api/logs/{detail_id}"), &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    assert_eq!(detail["id"], json!(detail_id));
    assert_eq!(detail["owner_email"], json!(owner.email));
    assert_eq!(
        detail["request_id"],
        json!(format!("{}-log-7", fixture.prefix))
    );

    let foreign = send!(
        app,
        get_with(&format!("/api/logs/{detail_id}"), &cookies(&other_token))
    );
    let foreign = assert_status!(foreign, StatusCode::NOT_FOUND);
    assert_eq!(foreign.detail(), "日志不存在");

    let ghost = send!(app, get_with("/api/logs/999999999", &auth));
    let ghost = assert_status!(ghost, StatusCode::NOT_FOUND);
    assert_eq!(ghost.detail(), "日志不存在");

    // 他人的日志不出现在自己的列表里。
    insert_push_log(
        &fixture,
        other.id,
        "feishu",
        "集成测试",
        "success",
        &format!("{}-other", fixture.prefix),
        &format!("{}-other-log", fixture.prefix),
        now,
    )
    .await;
    let own = send!(app, get_with("/api/logs", &auth));
    let own = assert_status!(own, StatusCode::OK).json();
    assert_eq!(own["total"], json!(25));
    let other_scope = send!(app, get_with("/api/logs", &cookies(&other_token)));
    let other_scope = assert_status!(other_scope, StatusCode::OK).json();
    assert_eq!(other_scope["total"], json!(1));
}

/// 历史日志关联为空，新链路日志可写入 delivery/leg/target/account 关联。
#[actix_web::test]
async fn push_logs_delivery_links_are_backward_compatible() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_user(&fixture, "loglinks").await;
    let auth = cookies(&owner_token);
    let now = Utc::now().naive_utc();

    let legacy_id = insert_push_log(
        &fixture,
        owner.id,
        "dingtalk",
        "历史",
        "success",
        "旧日志",
        &format!("{}-legacy", fixture.prefix),
        now,
    )
    .await;
    let legacy = send!(app, get_with(&format!("/api/logs/{legacy_id}"), &auth));
    let legacy = assert_status!(legacy, StatusCode::OK).json();
    assert_eq!(legacy["delivery_id"], Value::Null);
    assert_eq!(legacy["delivery_leg_id"], Value::Null);
    assert_eq!(legacy["delivery_leg_target_id"], Value::Null);
    assert_eq!(legacy["delivery_account_id"], Value::Null);

    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'qq', TRUE, ?, ?)",
    )
    .bind(owner.id)
    .bind(format!("{}-account", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入投递账号失败")
    .last_insert_id() as i64;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, created_at, updated_at) \
         VALUES (?, NULL, ?, 'single', 'dingtalk', '新链路', 'text', 3, 'delivered', ?, ?)",
    )
    .bind(owner.id)
    .bind(format!("{}-delivery", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'succeeded', 'queued', ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner.id)
    .bind(account_id)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery leg 失败")
    .last_insert_id() as i64;
    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '已脱敏', 'delivered', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("hash-{}", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery target 失败")
    .last_insert_id() as i64;

    let request_id = format!("{}-linked", fixture.prefix);
    let log_id = queries::push_logs::insert_with_delivery_links(
        &fixture.pool,
        &queries::push_logs::NewPushLog {
            owner_user_id: owner.id,
            channel_id: None,
            bot_profile_id: None,
            hook_type: "dingtalk",
            push_source: "新链路",
            source_msgtype: "text",
            target: "user:masked",
            qq_msg_type: Some(0),
            content_preview: "新日志",
            content_len: 3,
            status: "success",
            error_code: None,
            error_message: None,
            duration_ms: 1.0,
            request_id: &request_id,
            created_at: now,
        },
        &PushLogDeliveryLinksUpdate {
            delivery_id: Some(delivery_id),
            delivery_leg_id: Some(leg_id),
            delivery_leg_target_id: Some(target_id),
            delivery_account_id: Some(account_id),
        },
    )
    .await
    .expect("写入带关联的推送日志失败");

    let detail = send!(app, get_with(&format!("/api/logs/{log_id}"), &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    assert_eq!(detail["delivery_id"], json!(delivery_id));
    assert_eq!(detail["delivery_leg_id"], json!(leg_id));
    assert_eq!(detail["delivery_leg_target_id"], json!(target_id));
    assert_eq!(detail["delivery_account_id"], json!(account_id));

    // 列表同时返回历史日志与新日志，前端可据关联字段跳转 delivery 时间线。
    let list = send!(app, get_with("/api/logs?page=1&page_size=20", &auth));
    let list = assert_status!(list, StatusCode::OK).json();
    assert_eq!(list["total"], json!(2));
    let items = list["items"].as_array().expect("日志列表缺少 items");
    let legacy_item = items
        .iter()
        .find(|item| item["id"] == json!(legacy_id))
        .expect("列表缺少历史日志");
    assert_eq!(legacy_item["delivery_id"], Value::Null);
    assert_eq!(legacy_item["delivery_leg_id"], Value::Null);
    assert_eq!(legacy_item["delivery_leg_target_id"], Value::Null);
    assert_eq!(legacy_item["delivery_account_id"], Value::Null);
    let linked_item = items
        .iter()
        .find(|item| item["id"] == json!(log_id))
        .expect("列表缺少新链路日志");
    assert_eq!(linked_item["delivery_id"], json!(delivery_id));
    assert_eq!(linked_item["delivery_leg_id"], json!(leg_id));
    assert_eq!(linked_item["delivery_leg_target_id"], json!(target_id));
    assert_eq!(linked_item["delivery_account_id"], json!(account_id));
}

// ------------------------------------------------------------------------- 用户

#[actix_web::test]
async fn users_list_and_patch() {
    // 与 test_super_admin_cannot_change_own_role_or_status
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, admin_token) = make_admin(&fixture, "useradmin").await;
    let auth = cookies(&admin_token);
    let target = make_account(&fixture, "target", None, ROLE_USER, STATUS_ACTIVE).await;
    let duplicate = make_account(&fixture, "dup", None, ROLE_USER, STATUS_ACTIVE).await;

    let users = send!(app, get_with("/api/admin/users", &auth));
    let users = assert_status!(users, StatusCode::OK).json();
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(target.id))
        .expect("用户列表缺少目标账号");
    assert_eq!(row["email"], json!(target.email));
    assert_eq!(row["name"], json!(target.name));
    assert_eq!(row["role"], json!(ROLE_USER));
    assert_eq!(row["status"], json!(STATUS_ACTIVE));
    assert_eq!(row["last_login_at"], Value::Null);

    let renamed = format!("{}-renamed", fixture.prefix);
    let ok = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"name": renamed}),
            &auth
        )
    );
    let ok = assert_status!(ok, StatusCode::OK);
    assert_eq!(ok.json(), json!({"id": target.id}));

    let users = send!(app, get_with("/api/admin/users", &auth));
    let users = users.json();
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(target.id))
        .unwrap();
    assert_eq!(row["name"], json!(renamed));

    // 用户名忽略大小写唯一。
    let conflict = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", duplicate.id),
            &json!({"name": renamed.to_uppercase()}),
            &auth
        )
    );
    let conflict = assert_status!(conflict, StatusCode::CONFLICT);
    assert_eq!(conflict.detail(), "该用户名已被使用");

    // 不能修改自己的角色/状态。
    let self_role = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"role": ROLE_USER}),
            &auth
        )
    );
    let self_role = assert_status!(self_role, StatusCode::BAD_REQUEST);
    assert_eq!(self_role.detail(), "不能修改自己的角色");

    let self_status = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"status": STATUS_DISABLED}),
            &auth
        )
    );
    let self_status = assert_status!(self_status, StatusCode::BAD_REQUEST);
    assert_eq!(self_status.detail(), "不能修改自己的账号状态");

    // 非法角色/状态。
    let bad_role = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"role": "root"}),
            &auth
        )
    );
    let bad_role = assert_status!(bad_role, StatusCode::BAD_REQUEST);
    assert_eq!(bad_role.detail(), "角色非法");

    let bad_status = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"status": "gone"}),
            &auth
        )
    );
    let bad_status = assert_status!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_status.detail(), "状态非法");

    let missing = send!(
        app,
        patch_json_with("/api/admin/users/999999999", &json!({"name": "x"}), &auth)
    );
    let missing = assert_status!(missing, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "用户不存在");

    // 停用后该账号的既有会话立即失效。
    let target_token = token_for(&fixture, target.id).await;
    let disable = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"status": STATUS_DISABLED}),
            &auth
        )
    );
    assert_status!(disable, StatusCode::OK);
    let blocked = send!(app, get_with("/api/bot-profiles", &cookies(&target_token)));
    let blocked = assert_status!(blocked, StatusCode::FORBIDDEN);
    assert_eq!(blocked.detail(), "账号已停用");
}

// ----------------------------------------------------------------------- 邀请码

#[actix_web::test]
async fn invites_crud_and_validation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "inviteadmin").await;
    let auth = cookies(&admin_token);

    let created = send!(
        app,
        post_json_with(
            "/api/admin/invites",
            &json!({"max_uses": 2, "expires_in_days": 7, "email": "User@Example.com"}),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let invite_id = created["id"].as_i64().unwrap();
    let code = created["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 22);
    assert!(created["expires_at"].as_str().unwrap().ends_with("+00:00"));
    assert!(created.get("role").is_none());

    let list = send!(app, get_with("/api/admin/invites", &auth));
    let list = assert_status!(list, StatusCode::OK).json();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(invite_id))
        .expect("邀请码列表缺少刚创建的项");
    assert_eq!(row["code"], json!(code));
    assert_eq!(row["email"], json!("user@example.com"));
    assert_eq!(row["max_uses"], json!(2));
    assert_eq!(row["used_count"], json!(0));
    assert_eq!(row["revoked"], json!(false));
    assert!(row["created_at"].as_str().is_some());

    let revoked = send!(
        app,
        delete_with(&format!("/api/admin/invites/{invite_id}"), &auth)
    );
    let revoked = assert_status!(revoked, StatusCode::OK);
    assert_eq!(revoked.json(), json!({"ok": true}));

    let list = send!(app, get_with("/api/admin/invites", &auth));
    let list = list.json();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(invite_id))
        .unwrap();
    assert_eq!(row["revoked"], json!(true));

    let missing = send!(app, delete_with("/api/admin/invites/999999999", &auth));
    let missing = assert_status!(missing, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "邀请码不存在");

    for (body, fragment) in [
        (json!({"max_uses": 0}), "max_uses"),
        (json!({"max_uses": 101}), "max_uses"),
        (json!({"expires_in_days": 0}), "expires_in_days"),
        (json!({"expires_in_days": 366}), "expires_in_days"),
    ] {
        let reply = send!(app, post_json_with("/api/admin/invites", &body, &auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains(fragment),
            "{}：{}",
            body,
            reply.detail()
        );
    }
}

// ------------------------------------------------------------------ OAuth 提供方

#[actix_web::test]
async fn oauth_provider_crud_and_secret_masking() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "oauthadmin").await;
    let auth = cookies(&admin_token);

    let plaintext = "demo-client-secret-xyz";
    let key = format!("demo{}", fixture.prefix);
    let created = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": key,
                "display_name": "演示提供方",
                "client_id": "demo-client-id",
                "client_secret": plaintext,
                "authorization_url": "https://demo.example.com/authorize",
                "token_url": "https://demo.example.com/token",
                "userinfo_url": "https://demo.example.com/userinfo",
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let provider_id = created["id"].as_i64().unwrap();
    assert_eq!(created["key"], json!(key));
    assert!(created.get("client_secret").is_none());

    let list = send!(app, get_with("/api/admin/oauth-providers", &auth));
    let list = assert_status!(list, StatusCode::OK);
    let rows = list.json();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(provider_id))
        .expect("提供方列表缺少刚创建的项")
        .clone();
    assert_eq!(row["key"], json!(key));
    assert_eq!(row["display_name"], json!("演示提供方"));
    assert_eq!(row["client_id"], json!("demo-client-id"));
    assert_eq!(row["email_verified"], json!(false));
    assert_eq!(row["enabled"], json!(true));
    assert_eq!(row["email_field"], json!("email"));
    assert_eq!(row["id_field"], json!("id"));
    assert_eq!(row["name_field"], json!("name"));
    assert_eq!(row["scopes"], json!(""));
    assert!(!list.text().contains(plaintext), "列表不得回显明文密钥");

    let stored: String =
        sqlx::query_scalar("SELECT client_secret FROM oauth_providers WHERE id = ?")
            .bind(provider_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stored.starts_with("enc1:"), "{stored}");
    assert!(!stored.contains(plaintext));
    assert_eq!(row["client_secret_masked"], json!(mask_expected(&stored)));

    // 重复 key。
    let duplicate = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": key,
                "display_name": "x",
                "client_id": "x",
                "client_secret": "x",
                "authorization_url": "https://x.example/auth",
                "token_url": "https://x.example/token",
                "userinfo_url": "https://x.example/me",
            }),
            &auth
        )
    );
    let duplicate = assert_status!(duplicate, StatusCode::CONFLICT);
    assert_eq!(duplicate.detail(), "提供方已存在");

    // URL 必填且仅允许 https。
    let empty_url = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": "nourl",
                "display_name": "x",
                "client_id": "x",
                "client_secret": "x",
            }),
            &auth
        )
    );
    let empty_url = assert_status!(empty_url, StatusCode::BAD_REQUEST);
    assert_eq!(empty_url.detail(), "authorization_url 不能为空");

    let http_url = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": "httpurl",
                "display_name": "x",
                "client_id": "x",
                "client_secret": "x",
                "authorization_url": "http://evil.example/auth",
                "token_url": "https://x.example/token",
                "userinfo_url": "https://x.example/me",
            }),
            &auth
        )
    );
    let http_url = assert_status!(http_url, StatusCode::BAD_REQUEST);
    assert_eq!(
        http_url.detail(),
        "提供方 URL 必须为 https（本地开发可用 localhost）"
    );

    // localhost 前缀不能把任意域名带入 HTTP 白名单。
    let local_evil = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": format!("local{}", fixture.prefix),
                "display_name": "x",
                "client_id": "x",
                "client_secret": "x",
                "authorization_url": "http://localhost.evil.example/auth",
                "token_url": "https://x.example/token",
                "userinfo_url": "https://x.example/me",
            }),
            &auth
        )
    );
    let local_evil = assert_status!(local_evil, StatusCode::BAD_REQUEST);
    assert_eq!(
        local_evil.detail(),
        "提供方 URL 必须为 https（本地开发可用 localhost）"
    );

    // 修改：密钥重新加密，邮箱可信度可切换。
    let new_secret = "rotated-client-secret";
    let patched = send!(
        app,
        patch_json_with(
            &format!("/api/admin/oauth-providers/{provider_id}"),
            &json!({
                "display_name": "改名提供方",
                "client_secret": new_secret,
                "email_verified": true,
            }),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK);
    assert_eq!(patched.json(), json!({"id": provider_id}));

    let list = send!(app, get_with("/api/admin/oauth-providers", &auth));
    let rows = list.json();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(provider_id))
        .unwrap();
    assert_eq!(row["display_name"], json!("改名提供方"));
    assert_eq!(row["email_verified"], json!(true));
    let stored_after: String =
        sqlx::query_scalar("SELECT client_secret FROM oauth_providers WHERE id = ?")
            .bind(provider_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stored_after.starts_with("enc1:"));
    assert_ne!(stored_after, stored);
    assert!(!stored_after.contains(new_secret));
    assert_eq!(
        row["client_secret_masked"],
        json!(mask_expected(&stored_after))
    );

    let bad_patch = send!(
        app,
        patch_json_with(
            &format!("/api/admin/oauth-providers/{provider_id}"),
            &json!({"authorization_url": "http://evil.example/auth"}),
            &auth
        )
    );
    let bad_patch = assert_status!(bad_patch, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad_patch.detail(),
        "提供方 URL 必须为 https（本地开发可用 localhost）"
    );

    // PATCH 传空串同样是非法值，不得把已有 https URL 清空落库。
    let empty_patch = send!(
        app,
        patch_json_with(
            &format!("/api/admin/oauth-providers/{provider_id}"),
            &json!({"authorization_url": ""}),
            &auth
        )
    );
    let empty_patch = assert_status!(empty_patch, StatusCode::BAD_REQUEST);
    assert_eq!(empty_patch.detail(), "authorization_url 不能为空");

    let missing = send!(
        app,
        patch_json_with(
            "/api/admin/oauth-providers/999999999",
            &json!({"display_name": "x"}),
            &auth
        )
    );
    let missing = assert_status!(missing, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "提供方不存在");

    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/oauth-providers/{provider_id}"), &auth)
    );
    assert_eq!(
        assert_status!(deleted, StatusCode::OK).json(),
        json!({"ok": true})
    );
    let list = send!(app, get_with("/api/admin/oauth-providers", &auth));
    assert!(
        list.json()
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != json!(provider_id))
    );

    let missing_delete = send!(
        app,
        delete_with("/api/admin/oauth-providers/999999999", &auth)
    );
    let missing_delete = assert_status!(missing_delete, StatusCode::NOT_FOUND);
    assert_eq!(missing_delete.detail(), "提供方不存在");
}

#[actix_web::test]
async fn oauth_github_preset_defaults_unverified_email() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "ghadmin").await;
    let auth = cookies(&admin_token);
    let custom_key = format!("custom{}", fixture.prefix);
    // 预设要求 key 必须为 github；清理历史运行可能留下的同名提供方。
    sqlx::query("DELETE FROM oauth_providers WHERE `key` = 'github'")
        .execute(&fixture.pool)
        .await
        .expect("清理 GitHub 提供方失败");

    let custom = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": custom_key,
                "display_name": "自定义",
                "client_id": "custom-id",
                "client_secret": "custom-secret",
                "authorization_url": "https://custom.example/authorize",
                "token_url": "https://custom.example/token",
                "userinfo_url": "https://custom.example/userinfo",
            }),
            &auth
        )
    );
    assert_status!(custom, StatusCode::CREATED);

    let github = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": "github",
                "display_name": "GitHub",
                "client_id": "gh-client-id",
                "client_secret": "gh-client-secret",
                "use_github_preset": true,
            }),
            &auth
        )
    );
    let github = assert_status!(github, StatusCode::CREATED).json();
    let github_id = github["id"].as_i64().unwrap();

    let list = send!(app, get_with("/api/admin/oauth-providers", &auth));
    let rows = list.json();
    let github_row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == json!("github"))
        .unwrap();
    assert_eq!(github_row["email_verified"], json!(false));
    assert_eq!(
        github_row["authorization_url"],
        json!("https://github.com/login/oauth/authorize")
    );
    assert_eq!(
        github_row["token_url"],
        json!("https://github.com/login/oauth/access_token")
    );
    assert_eq!(
        github_row["userinfo_url"],
        json!("https://api.github.com/user")
    );
    assert_eq!(github_row["scopes"], json!("read:user user:email"));

    let custom_row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == json!(custom_key))
        .unwrap();
    assert_eq!(custom_row["email_verified"], json!(false));

    // 显式关闭时保留关闭。
    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/oauth-providers/{github_id}"), &auth)
    );
    assert_status!(deleted, StatusCode::OK);
    let github_off = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": "github",
                "display_name": "GitHub",
                "client_id": "gh-client-id-2",
                "client_secret": "gh-client-secret-2",
                "use_github_preset": true,
                "email_verified": false,
            }),
            &auth
        )
    );
    assert_status!(github_off, StatusCode::CREATED);
    let list = send!(app, get_with("/api/admin/oauth-providers", &auth));
    let rows = list.json();
    let github_row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == json!("github"))
        .unwrap();
    assert_eq!(github_row["email_verified"], json!(false));
}

// ------------------------------------------------------------------- 系统设置

#[actix_web::test]
async fn settings_catalog_patch_and_secret() {
    // 与 test_settings_patch_persists_and_returns、test_settings_reload_from_database
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "setadmin").await;
    let auth = cookies(&admin_token);

    let payload = send!(app, get_with("/api/admin/settings", &auth));
    let payload = assert_status!(payload, StatusCode::OK).json();
    let qps = find_setting(&payload, "qq_qps");
    assert_eq!(qps["kind"], json!("int"));
    assert_eq!(qps["value"], json!(5));
    assert_eq!(qps["source"], json!("default"));
    // 日志级别由启动时的 RUST_LOG 决定，设置目录里不再有这一项。
    assert!(
        payload["groups"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["items"].as_array().unwrap())
            .all(|item| item["key"] != json!("log_level"))
    );
    assert_eq!(
        find_setting(&payload, "smtp_password")["secret"],
        json!(true)
    );

    let plaintext = "smtp-secret-pass-123";
    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({
                "qq_qps": 9,
                "webhook_allow_query_token": true,
                "smtp_password": plaintext,
            }),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK);
    assert!(
        !patched.text().contains(plaintext),
        "设置响应不得回显明文密码"
    );
    let patched = patched.json();
    let qps = find_setting(&patched, "qq_qps");
    assert_eq!(qps["value"], json!(9));
    assert_eq!(qps["source"], json!("database"));
    assert_eq!(
        find_setting(&patched, "webhook_allow_query_token")["value"],
        json!(true)
    );
    let smtp = find_setting(&patched, "smtp_password");
    assert_eq!(smtp["value"], json!(""));
    assert_eq!(smtp["secret"], json!(true));
    assert_eq!(smtp["has_value"], json!(true));
    assert_eq!(smtp["source"], json!("database"));

    let stored_qps: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'qq_qps'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored_qps, "9");
    let stored_smtp: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'smtp_password'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stored_smtp.starts_with("enc1:"), "{stored_smtp}");
    assert!(!stored_smtp.contains(plaintext));

    // 新建一个 RuntimeSettings 从库中重新装载，取值应即时生效。
    let mut reloaded = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    reloaded
        .load(&fixture.pool)
        .await
        .expect("重新加载设置失败");
    assert_eq!(reloaded.get("qq_qps").unwrap().as_i64(), 9);
    assert_eq!(reloaded.get("smtp_password").unwrap().as_str(), plaintext);
    assert_eq!(reloaded.source_of("qq_qps").as_str(), "database");
}

#[actix_web::test]
async fn settings_env_seed_imports_non_default() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;

    sqlx::query("DELETE FROM system_settings WHERE `key` = 'public_base_url'")
        .execute(&fixture.pool)
        .await
        .expect("清理旧设置失败");
    // 测试串行执行（持有 TEST_LOCK），此处修改进程环境变量不会与其他用例并发。
    unsafe {
        std::env::set_var("PUBLIC_BASE_URL", "https://env-seed.example");
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime.load(&fixture.pool).await;
    unsafe {
        std::env::remove_var("PUBLIC_BASE_URL");
    }
    loaded.expect("环境变量导入设置失败");

    assert_eq!(runtime.public_base_url(), "https://env-seed.example");
    assert_eq!(runtime.source_of("public_base_url").as_str(), "environment");
    let stored: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'public_base_url'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored, "https://env-seed.example");
}

#[actix_web::test]
async fn settings_invalid_values_are_rejected() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "setbad").await;
    let auth = cookies(&admin_token);

    let cases = [
        json!({"qq_qps": 0}),
        json!({"smtp_security": "plain"}),
        json!({"session_ttl_hours": "abc"}),
        json!({"unknown_key": 1}),
        json!({"qq_min_interval": 61}),
        json!({"rp_name": "x".repeat(129)}),
        json!({"qq_host": "http://api.bot.qq.com"}),
        json!({"qq_host": "https://api.bot.qq.com:8443"}),
        json!({"qq_host": "https://api.bot.qq.com/path"}),
    ];
    for body in cases {
        let reply = send!(app, patch_json_with("/api/admin/settings", &body, &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(!reply.detail().is_empty(), "{body}");
        assert!(reply.json().get("detail").is_some());
    }

    let unknown = send!(
        app,
        patch_json_with("/api/admin/settings", &json!({"unknown_key": 1}), &auth)
    );
    let unknown = assert_status!(unknown, StatusCode::BAD_REQUEST);
    assert!(
        unknown.detail().contains("未知设置项"),
        "{}",
        unknown.detail()
    );
}

#[actix_web::test]
async fn settings_public_base_url_applies_immediately() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "baseadmin").await;
    let auth = cookies(&admin_token);

    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"public_base_url": "https://push.example.com/"}),
            &auth
        )
    );
    assert_status!(patched, StatusCode::OK);

    let (_user, user_token) = make_user(&fixture, "baseuser").await;
    // 切到 https 后会话 Cookie 名变为 __Host-sid；无前缀旧名不再被接受。
    let user_auth = vec![("__Host-sid", user_token.as_str())];
    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({"name": "x", "qq_appid": "1", "qq_app_secret": "s"}),
            &user_auth
        )
    );
    let bot_id = assert_status!(bot, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "dingtalk", "bot_profile_id": bot_id}),
            &user_auth
        )
    );
    assert_status!(channel, StatusCode::CREATED);
    let github = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "github", "bot_profile_id": bot_id}),
            &user_auth
        )
    );
    let github = assert_status!(github, StatusCode::CREATED).json();
    let github_token = github["webhook_token"].as_str().unwrap().to_string();

    let channels = send!(app, get_with("/api/channels", &user_auth));
    let channels = assert_status!(channels, StatusCode::OK).json();
    let rows = channels.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let dingtalk_row = rows
        .iter()
        .find(|row| row["hook_type"] == json!("dingtalk"))
        .unwrap();
    assert_eq!(
        dingtalk_row["webhook_url"],
        json!("https://push.example.com/webhook/dingtalk")
    );
    let github_row = rows
        .iter()
        .find(|row| row["hook_type"] == json!("github"))
        .unwrap();
    // GitHub 地址里的令牌位是占位符：明文只在创建/轮换时返回一次。
    assert_eq!(
        github_row["webhook_url"],
        json!("https://push.example.com/webhook/github/{token}")
    );
    assert!(
        !github_row["webhook_url"]
            .as_str()
            .unwrap()
            .contains(&github_token)
    );
}

#[actix_web::test]
async fn settings_login_limiter_applies_immediately() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "limitadmin").await;
    let auth = cookies(&admin_token);

    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"login_max_failures": 1, "login_window_seconds": 60}),
            &auth
        )
    );
    assert_status!(patched, StatusCode::OK);

    let account = make_account(
        &fixture,
        "limited",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_ACTIVE,
    )
    .await;
    let wrong = json!({"account": account.email, "password": "WrongPassw0rd!"});

    let first = send!(
        app,
        request(Method::POST, "/api/auth/login", Some(&wrong), &[])
    );
    let first = assert_status!(first, StatusCode::UNAUTHORIZED);
    assert_eq!(first.detail(), "用户名或密码错误");

    let second = send!(
        app,
        request(Method::POST, "/api/auth/login", Some(&wrong), &[])
    );
    let second = assert_status!(second, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        second.detail().contains("尝试过于频繁"),
        "{}",
        second.detail()
    );
    let retry_after = second
        .headers
        .get(header::RETRY_AFTER)
        .expect("429 必须带 Retry-After")
        .to_str()
        .unwrap()
        .parse::<u64>()
        .expect("Retry-After 必须是数字");
    assert!(retry_after > 0);
}

// ----------------------------------------------------------------------- 统计

#[actix_web::test]
async fn stats_today_follows_timezone_and_trend() {
    // `_local_midnight_utc` 是私有函数，改为通过 HTTP + UTC 时区验证边界行为。
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    fixture.apply_settings(json!({"timezone": "UTC"}));

    let (owner, owner_token) = make_user(&fixture, "stats").await;
    let auth = cookies(&owner_token);
    let (other, _other_token) = make_user(&fixture, "statsother").await;

    let today = Utc::now().date_naive();
    let midnight = today.and_hms_opt(0, 0, 0).expect("合法零点");
    let before = insert_push_log(
        &fixture,
        owner.id,
        "dingtalk",
        "订单系统",
        "success",
        "本地昨天",
        &format!("{}-before", fixture.prefix),
        midnight - ChronoDuration::seconds(1),
    )
    .await;
    let after_success = insert_push_log(
        &fixture,
        owner.id,
        "dingtalk",
        "订单系统",
        "success",
        "本地今天成功",
        &format!("{}-after-ok", fixture.prefix),
        midnight + ChronoDuration::seconds(1),
    )
    .await;
    let after_failed = insert_push_log(
        &fixture,
        owner.id,
        "wecom",
        "监控告警",
        "failed",
        "本地今天失败",
        &format!("{}-after-fail", fixture.prefix),
        midnight + ChronoDuration::seconds(2),
    )
    .await;
    // 其他用户今天的日志不应计入。
    insert_push_log(
        &fixture,
        other.id,
        "feishu",
        "订单系统",
        "success",
        "别人的今天",
        &format!("{}-other", fixture.prefix),
        midnight + ChronoDuration::seconds(3),
    )
    .await;

    let stats = send!(app, get_with("/api/stats", &auth));
    let stats = assert_status!(stats, StatusCode::OK).json();
    assert_eq!(stats["scope"], json!("mine"));
    assert_eq!(stats["today"]["total"], json!(2));
    assert_eq!(stats["today"]["success"], json!(1));
    assert_eq!(stats["success_rate"], json!(0.5));

    let sources = stats["by_source"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["source"].as_str().unwrap().to_string(),
                row["count"].as_i64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        sources.contains(&("订单系统".to_string(), 1)),
        "{sources:?}"
    );
    assert!(
        sources.contains(&("监控告警".to_string(), 1)),
        "{sources:?}"
    );
    assert_eq!(sources.len(), 2);

    let failures = stats["recent_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["id"], json!(after_failed));
    assert_eq!(failures[0]["hook_type"], json!("wecom"));
    assert_eq!(failures[0]["push_source"], json!("监控告警"));
    assert_eq!(failures[0]["error_code"], json!("50012"));
    assert_eq!(failures[0]["error_message"], json!("机器人已被移除"));

    let trend = stats["trend"].as_array().unwrap();
    assert_eq!(trend.len(), 7);
    let expected_dates = (0..7)
        .rev()
        .map(|offset| {
            (today - ChronoDuration::days(offset))
                .format("%Y-%m-%d")
                .to_string()
        })
        .collect::<Vec<_>>();
    let dates = trend
        .iter()
        .map(|row| row["date"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(dates, expected_dates);
    let counts = trend
        .iter()
        .map(|row| row["count"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(counts, vec![0, 0, 0, 0, 0, 1, 2]);

    // 未使用的日志 id 仅用于确保插入成功。
    assert!(before > 0 && after_success > 0);

    let (_admin, admin_token) = make_admin(&fixture, "statsadmin").await;
    let all = send!(app, get_with("/api/stats", &cookies(&admin_token)));
    let all = assert_status!(all, StatusCode::OK).json();
    assert_eq!(all["scope"], json!("all"));
    assert!(all["today"]["total"].as_i64().unwrap() >= 2);
}

// --------------------------------------------------------------------------- 超管保护

/// 两个超管并发互踢（A 降 B、B 降 A）时，事务先锁全部启用超管行再评估
/// 「除目标外还有超管」，两个事务在同行集上串行：先提交者胜出，后者基于
/// 已提交的新状态重新评估而拒绝，系统始终保留一个启用超管。
#[tokio::test]
async fn concurrent_super_admin_demotion_keeps_one_admin() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;

    // 清空残留超管构造封闭世界；本套件各测试均自建管理员，不受影响。
    sqlx::query("UPDATE users SET role = ? WHERE role = ?")
        .bind(ROLE_USER)
        .bind(ROLE_SUPER_ADMIN)
        .execute(&fixture.pool)
        .await
        .expect("清空残留超管失败");

    let account_a = make_account(
        &fixture,
        "kick-a",
        Some(PASSWORD),
        ROLE_SUPER_ADMIN,
        STATUS_ACTIVE,
    )
    .await;
    let account_b = make_account(
        &fixture,
        "kick-b",
        Some(PASSWORD),
        ROLE_SUPER_ADMIN,
        STATUS_ACTIVE,
    )
    .await;
    let admin_a = queries::users::find_by_id(&fixture.pool, account_a.id)
        .await
        .expect("查询超管 A 失败")
        .expect("超管 A 缺失");
    let admin_b = queries::users::find_by_id(&fixture.pool, account_b.id)
        .await
        .expect("查询超管 B 失败")
        .expect("超管 B 缺失");

    // A 降 B，B 降 A：审查发现的互踢并发。任一事务提交前，双方各自都能
    // 观察到「除目标外还有另一个超管」，无条件 UPDATE 将双双通过。
    let mut joins = Vec::new();
    for (actor, target_id) in [
        (admin_a.clone(), account_b.id),
        (admin_b.clone(), account_a.id),
    ] {
        let pool = fixture.pool.clone();
        joins.push(tokio::spawn(async move {
            qbotmessager::services::users::admin_update_user(
                &pool,
                &actor,
                target_id,
                qbotmessager::services::users::AdminUserPatch {
                    role: Some(ROLE_USER),
                    status: None,
                    name: None,
                },
                None,
            )
            .await
        }));
    }
    let mut succeeded = 0usize;
    for join in joins {
        if join.await.expect("降级任务 panic").is_ok() {
            succeeded += 1;
        }
    }

    let active_super: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM users WHERE role = ? AND status = ?")
            .bind(ROLE_SUPER_ADMIN)
            .bind(STATUS_ACTIVE)
            .fetch_all(&fixture.pool)
            .await
            .expect("查询超管失败");
    assert_eq!(active_super.len(), 1, "互踢后必须仍有一个启用超管");
    assert_eq!(succeeded, 1, "两个并发降级至多一个成功");
}

#[actix_web::test]
async fn audit_log_query_requires_super_admin_and_filters() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "auditadmin").await;
    let (_user, user_token) = make_user(&fixture, "audituser").await;
    let action = format!("test.audit.{}", fixture.prefix);
    sqlx::query(
        "INSERT INTO admin_audit_logs (action, target_type, target_id, detail, ip, created_at) \
         VALUES (?, 'test', 'one', JSON_OBJECT('k', 'v'), '127.0.0.1', ?)",
    )
    .bind(&action)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入审计记录失败");

    let forbidden = send!(
        app,
        get_with(
            &format!("/api/admin/audit?action={action}"),
            &[("sid", user_token.as_str())]
        )
    );
    assert_status!(forbidden, StatusCode::FORBIDDEN);

    let reply = send!(
        app,
        get_with(
            &format!("/api/admin/audit?action={action}"),
            &[("sid", admin_token.as_str())]
        )
    );
    let reply = assert_status!(reply, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["items"][0]["action"], json!(action));
    assert_eq!(body["items"][0]["target_id"], json!("one"));
    assert_eq!(body["items"][0]["detail"]["k"], json!("v"));

    let bad_time = send!(
        app,
        get_with(
            "/api/admin/audit?since=not-a-time",
            &[("sid", admin_token.as_str())]
        )
    );
    assert_status!(bad_time, StatusCode::UNPROCESSABLE_ENTITY);
}

#[actix_web::test]
async fn admin_input_limits_reject_oversize_fields() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, token) = make_admin(&fixture, "limits").await;
    let auth = [("sid", token.as_str())];

    let long_url = format!("https://example.com/{}", "a".repeat(520));
    let provider = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": format!("long-{}", fixture.prefix),
                "display_name": "Long",
                "client_id": "id",
                "client_secret": "secret",
                "authorization_url": long_url,
                "token_url": "https://example.com/token",
                "userinfo_url": "https://example.com/userinfo",
            }),
            &auth
        )
    );
    let provider = assert_status!(provider, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        provider.detail().contains("最长 512"),
        "{}",
        provider.detail()
    );

    let bot = send!(
        app,
        post_json_with(
            "/api/bot-profiles",
            &json!({
                "name": "Limit Bot",
                "qq_appid": format!("limit-{}", fixture.prefix),
                "qq_app_secret": "secret",
            }),
            &auth
        )
    );
    let bot = assert_status!(bot, StatusCode::CREATED);
    let bot_id = bot.json()["id"].as_i64().unwrap();

    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "github",
                "bot_profile_id": bot_id,
                "secret": "a".repeat(513),
            }),
            &auth
        )
    );
    let channel = assert_status!(channel, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        channel.detail().contains("最长 512"),
        "{}",
        channel.detail()
    );

    let empty_name = send!(
        app,
        patch_json_with(
            &format!("/api/bot-profiles/{bot_id}"),
            &json!({"name": ""}),
            &auth
        )
    );
    let empty_name = assert_status!(empty_name, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        empty_name.detail().contains("至少 1"),
        "{}",
        empty_name.detail()
    );
}

// --------------------------------------------------------------- 投递中心夹具

async fn create_delivery_account_row(
    fixture: &Fixture,
    owner_user_id: i64,
    name: &str,
    provider: &str,
    enabled: bool,
) -> i64 {
    let now = Utc::now().naive_utc();
    queries::delivery_accounts::insert(
        &fixture.pool,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id,
            name,
            provider,
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入投递账号失败")
}

async fn create_qq_account_row(
    fixture: &Fixture,
    owner_user_id: i64,
    name: &str,
    appid: &str,
    secret: &str,
) -> i64 {
    let account_id = create_delivery_account_row(fixture, owner_user_id, name, "qq", true).await;
    let now = Utc::now().naive_utc();
    queries::qq_accounts::insert(
        &fixture.pool,
        &queries::qq_accounts::NewQqAccount {
            delivery_account_id: account_id,
            qq_appid: appid,
            qq_app_secret: &encrypt_secret(secret, Some(&fixture.fernet_key)),
            qq_host: "https://api.bot.qq.com",
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入 QQ 账号失败");
    account_id
}

async fn create_wechat_account_row(
    fixture: &Fixture,
    owner_user_id: i64,
    name: &str,
    bot_id: &str,
    login_state: &str,
) -> i64 {
    let account_id =
        create_delivery_account_row(fixture, owner_user_id, name, "wechat_ilink", true).await;
    let now = Utc::now().naive_utc();
    queries::wechat_ilink_accounts::insert(
        &fixture.pool,
        &queries::wechat_ilink_accounts::NewWechatIlinkAccount {
            delivery_account_id: account_id,
            ilink_bot_id: bot_id,
            ilink_user_id: Some(&encrypt_secret("wechat-user", Some(&fixture.fernet_key))),
            bot_token: &encrypt_secret("wechat-token", Some(&fixture.fernet_key)),
            base_url: "https://ilinkai.weixin.qq.com",
            login_state,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入微信账号失败");
    account_id
}

async fn create_recipient_row(
    fixture: &Fixture,
    owner_user_id: i64,
    name: &str,
    enabled: bool,
) -> i64 {
    let now = Utc::now().naive_utc();
    queries::recipients::insert(
        &fixture.pool,
        &queries::recipients::NewRecipient {
            owner_user_id,
            name,
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入接收人失败")
}

async fn create_binding_row(
    fixture: &Fixture,
    recipient_id: i64,
    account_id: i64,
    provider: &str,
    identity: &str,
) -> i64 {
    let now = Utc::now().naive_utc();
    queries::recipient_bindings::insert(
        &fixture.pool,
        &queries::recipient_bindings::NewRecipientBinding {
            recipient_id,
            delivery_account_id: account_id,
            provider,
            platform_user_id: &encrypt_secret(identity, Some(&fixture.fernet_key)),
            platform_user_hash: &hash_token(identity),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入接收人绑定失败")
}

async fn create_channel_row(
    fixture: &Fixture,
    owner_user_id: i64,
    mode: &str,
    primary_provider: Option<&str>,
    destinations: &[(&str, i64)],
    targets: &[(&str, i64)],
) -> (i64, String) {
    let now = Utc::now().naive_utc();
    let token = format!("{}-{}", fixture.prefix, uuid::Uuid::new_v4().simple());
    let extra = json!({"auth_mode": "token"});
    let channel_id = queries::channels::insert(
        &fixture.pool,
        &queries::channels::NewChannel {
            owner_user_id,
            bot_profile_id: None,
            hook_type: "dingtalk",
            push_source: "投递中心测试",
            webhook_token_hash: &hash_token(&token),
            enabled: true,
            extra: Some(&extra),
            mode,
            primary_provider,
            wechat_pending_ttl_seconds: 3600,
            created_at: now,
        },
    )
    .await
    .expect("插入通道失败");
    for (provider, account_id) in destinations {
        queries::channel_destinations::insert(
            &fixture.pool,
            &queries::channel_destinations::NewChannelDestination {
                channel_id,
                provider,
                delivery_account_id: *account_id,
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .expect("插入通道 destination 失败");
    }
    for (provider, recipient_id) in targets {
        queries::channel_targets::insert(
            &fixture.pool,
            &queries::channel_targets::NewChannelTarget {
                channel_id,
                provider,
                target_kind: "recipient",
                recipient_id: Some(*recipient_id),
                qq_group_openid: None,
                created_at: now,
            },
        )
        .await
        .expect("插入通道目标失败");
    }
    (channel_id, token)
}

async fn create_delivery_row(
    fixture: &Fixture,
    owner_user_id: i64,
    channel_id: Option<i64>,
    status: &str,
    total_targets: i32,
) -> i64 {
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, ?, 'single', 'dingtalk', '投递中心测试', 'text', '测试正文', 4, ?, ?, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(channel_id)
    .bind(format!("msg-{}", uuid::Uuid::new_v4().simple()))
    .bind(status)
    .bind(total_targets)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery 失败")
    .last_insert_id() as i64
}

async fn create_leg_row(
    fixture: &Fixture,
    delivery_id: i64,
    owner_user_id: i64,
    account_id: i64,
    role: &str,
    status: &str,
    target_count: i32,
) -> i64 {
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          target_count, pending_targets, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, ?, ?, ?, 0, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner_user_id)
    .bind(account_id)
    .bind(role)
    .bind(status)
    .bind(target_count)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery leg 失败")
    .last_insert_id() as i64
}

async fn create_target_row(
    fixture: &Fixture,
    delivery_id: i64,
    leg_id: i64,
    status: &str,
    hash_seed: &str,
) -> i64 {
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'qq_group', ?, '测试群', ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(hash_token(hash_seed))
    .bind(status)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 delivery target 失败")
    .last_insert_id() as i64
}

#[actix_web::test]
async fn delivery_routes_enforce_auth_owner_scope_and_response_shape() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "delivery-scope").await;
    let (_other, other_token) = make_user(&fixture, "delivery-other").await;
    let (_admin, admin_token) = make_admin(&fixture, "delivery-admin").await;
    let auth = cookies(&token);
    let other_auth = cookies(&other_token);

    for uri in [
        "/api/delivery-accounts",
        "/api/recipients",
        "/api/deliveries",
        "/api/deliveries/999999",
        "/api/wechat-login-sessions/999999",
        "/api/admin/alerts",
    ] {
        let reply = send!(app, get_with(uri, &[]));
        let reply = assert_status!(reply, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.detail(), "未登录", "{uri}");
    }
    let create_without_login = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "未登录账号",
                "provider": "qq",
                "qq_appid": "unauthorized-app",
                "qq_app_secret": "unauthorized-secret",
            }),
            &[]
        )
    );
    assert_status!(create_without_login, StatusCode::UNAUTHORIZED);

    let created = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "范围测试账号",
                "provider": "qq",
                "qq_appid": format!("scope-{}", fixture.prefix),
                "qq_app_secret": "scope-secret",
                "qq_host": "https://api.bot.qq.com",
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let account_id = created["id"].as_i64().expect("账号响应缺少 id");
    assert_eq!(created["owner_user_id"], json!(user.id));
    assert_eq!(created["owner_email"], json!(user.email));
    assert_eq!(created["provider"], json!("qq"));
    assert_eq!(created["status"], json!("active"));
    assert_eq!(created["has_secret"], json!(true));
    assert_eq!(created["qq_app_secret_masked"], json!("********"));
    assert!(created.get("qq_app_secret").is_none());

    let own_list = send!(app, get_with("/api/delivery-accounts", &auth));
    let own_list = assert_status!(own_list, StatusCode::OK).json();
    assert_eq!(own_list.as_array().unwrap().len(), 1);
    assert_eq!(own_list[0]["id"], json!(account_id));
    let other_list = send!(app, get_with("/api/delivery-accounts", &other_auth));
    assert_eq!(assert_status!(other_list, StatusCode::OK).json(), json!([]));

    let forbidden_patch = send!(
        app,
        patch_json_with(
            &format!("/api/delivery-accounts/{account_id}"),
            &json!({"name": "越权修改"}),
            &other_auth
        )
    );
    assert_status!(forbidden_patch, StatusCode::NOT_FOUND);
    let forbidden_delete = send!(
        app,
        delete_with(&format!("/api/delivery-accounts/{account_id}"), &other_auth)
    );
    assert_status!(forbidden_delete, StatusCode::NOT_FOUND);

    let recipient = send!(
        app,
        post_json_with("/api/recipients", &json!({"name": "范围接收人"}), &auth)
    );
    let recipient = assert_status!(recipient, StatusCode::CREATED).json();
    assert_eq!(recipient["owner_user_id"], json!(user.id));
    assert_eq!(recipient["bindings"], json!([]));
    let recipient_id = recipient["id"].as_i64().expect("接收人响应缺少 id");
    let recipient_patch = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}"),
            &json!({"enabled": false}),
            &other_auth
        )
    );
    assert_status!(recipient_patch, StatusCode::NOT_FOUND);

    let wechat_account = create_wechat_account_row(
        &fixture,
        user.id,
        "登录会话账号",
        &format!("login-{}", fixture.prefix),
        "inactive",
    )
    .await;
    let now = Utc::now().naive_utc();
    let session_id = queries::wechat_login_sessions::insert(
        &fixture.pool,
        &queries::wechat_login_sessions::NewWechatLoginSession {
            owner_user_id: user.id,
            delivery_account_id: wechat_account,
            qrcode: "qr-test",
            qrcode_url: Some("https://example.invalid/qr"),
            status: "error",
            base_url: "https://ilinkai.weixin.qq.com",
            created_at: now,
            updated_at: now,
            expires_at: now + ChronoDuration::minutes(5),
        },
    )
    .await
    .expect("插入微信登录会话失败");
    let login_view = send!(
        app,
        get_with(&format!("/api/wechat-login-sessions/{session_id}"), &auth)
    );
    let login_view = assert_status!(login_view, StatusCode::OK).json();
    assert_eq!(login_view["id"], json!(session_id));
    assert_eq!(login_view["delivery_account_id"], json!(wechat_account));
    assert_eq!(login_view["status"], json!("error"));
    assert_eq!(login_view["qrcode"], json!("qr-test"));
    let other_login_view = send!(
        app,
        get_with(
            &format!("/api/wechat-login-sessions/{session_id}"),
            &other_auth
        )
    );
    assert_status!(other_login_view, StatusCode::NOT_FOUND);

    sqlx::query(
        "INSERT INTO system_alerts \
         (severity, alert_type, dedupe_key, status, title, body, first_seen_at, \
          last_seen_at, created_at, updated_at) \
         VALUES ('P1', 'alert-delivery-test', ?, 'firing', '测试告警', '告警正文', ?, ?, ?, ?)",
    )
    .bind(format!("alert-{}", fixture.prefix))
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入系统告警失败");

    let forbidden_alerts = send!(app, get_with("/api/admin/alerts", &auth));
    let forbidden_alerts = assert_status!(forbidden_alerts, StatusCode::FORBIDDEN);
    assert_eq!(forbidden_alerts.detail(), "仅超级管理员可操作");
    let alerts = send!(app, get_with("/api/admin/alerts", &cookies(&admin_token)));
    let alerts = assert_status!(alerts, StatusCode::OK).json();
    let alert = alerts
        .as_array()
        .unwrap()
        .iter()
        .find(|alert| alert["kind"] == json!("alert-delivery-test"))
        .expect("告警响应缺少测试告警");
    assert_eq!(alert["level"], json!("P1"));
    assert_eq!(alert["status"], json!("active"));
    assert_eq!(alert["count"], json!(1));
    assert!(alert.get("created_at").is_some());
    assert!(alert.get("updated_at").is_some());
    assert!(alert.get("recovered_at").is_some());

    let missing = send!(app, get_with("/api/deliveries/999999", &auth));
    assert_status!(missing, StatusCode::NOT_FOUND);
}

#[actix_web::test]
async fn delivery_account_validation_errors_do_not_echo_sensitive_inputs() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "account-error").await;
    let auth = cookies(&token);
    let marker = fixture.prefix.clone();
    let bot_token = format!("bot-token-error-{marker}");
    let user_id = format!("wx-user-error-{marker}");
    let context_token = format!("context-token-error-{marker}");
    let bind_code = format!("bind-code-error-{marker}");
    let long_name = format!("{bot_token}{user_id}{context_token}{bind_code}长账号");

    let reply = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": long_name,
                "provider": "qq",
                "qq_appid": user_id,
                "qq_app_secret": bot_token,
            }),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
    let body_text = reply.text();
    for sensitive in [
        bot_token.as_str(),
        user_id.as_str(),
        context_token.as_str(),
        bind_code.as_str(),
    ] {
        assert!(!body_text.contains(sensitive), "{body_text}");
    }
    let body = reply.json();
    assert_eq!(body["detail"], json!("账号名称最长为 128 个字符"));
}

#[actix_web::test]
async fn delivery_accounts_crud_masking_and_reference_protection() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "account-crud").await;
    let auth = cookies(&token);
    let appid = format!("account-{}", fixture.prefix);
    let secret = "account-secret".to_string();

    let created = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "主账号",
                "provider": "qq",
                "qq_appid": appid,
                "qq_app_secret": secret,
                "qq_host": "https://api.bot.qq.com",
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED);
    let created_body = created.text();
    assert!(!created_body.contains(&secret), "响应泄露了 AppSecret");
    let created = created.json();
    let account_id = created["id"].as_i64().expect("账号响应缺少 id");
    assert_eq!(created["qq_appid"], json!(appid));
    assert_eq!(created["qq_app_secret_masked"], json!("********"));
    assert_eq!(created["has_secret"], json!(true));

    let stored: String =
        sqlx::query_scalar("SELECT qq_app_secret FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 AppSecret 失败");
    assert!(stored.starts_with("enc1:"));
    assert_ne!(stored, secret);
    assert_eq!(
        decrypt_secret(&stored, Some(&fixture.fernet_key)).unwrap(),
        secret
    );

    let duplicate_name = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "主账号",
                "provider": "qq",
                "qq_appid": format!("other-{}", fixture.prefix),
                "qq_app_secret": "other-secret",
                "qq_host": "https://api.bot.qq.com",
            }),
            &auth
        )
    );
    let duplicate_name = assert_status!(duplicate_name, StatusCode::CONFLICT);
    assert!(duplicate_name.detail().contains("名称"));

    let duplicate_appid = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "另一方账号",
                "provider": "qq",
                "qq_appid": appid,
                "qq_app_secret": "other-secret",
                "qq_host": "https://api.bot.qq.com",
            }),
            &auth
        )
    );
    let duplicate_appid = assert_status!(duplicate_appid, StatusCode::CONFLICT);
    assert!(duplicate_appid.detail().contains("AppID"));

    let patched = send!(
        app,
        patch_json_with(
            &format!("/api/delivery-accounts/{account_id}"),
            &json!({
                "name": "改名账号",
                "qq_app_secret": "rotated-secret",
            }),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK).json();
    assert_eq!(patched["name"], json!("改名账号"));
    assert_eq!(patched["qq_app_secret_masked"], json!("********"));
    let rotated: String =
        sqlx::query_scalar("SELECT qq_app_secret FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询轮换后的 AppSecret 失败");
    assert_eq!(
        decrypt_secret(&rotated, Some(&fixture.fernet_key)).unwrap(),
        "rotated-secret"
    );

    let wechat = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({"name": "待登录微信", "provider": "wechat_ilink"}),
            &auth
        )
    );
    let wechat = assert_status!(wechat, StatusCode::CREATED).json();
    assert_eq!(wechat["provider"], json!("wechat_ilink"));
    assert_eq!(wechat["status"], json!("pending_login"));
    assert_eq!(wechat["login_status"], json!("inactive"));
    assert_eq!(wechat["has_secret"], json!(false));

    let recipient = send!(
        app,
        post_json_with("/api/recipients", &json!({"name": "引用接收人"}), &auth)
    );
    let recipient_id = assert_status!(recipient, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    create_binding_row(
        &fixture,
        recipient_id,
        account_id,
        "qq",
        &format!("openid-{}", fixture.prefix),
    )
    .await;
    let (channel_id, _) = create_channel_row(
        &fixture,
        user.id,
        "single",
        None,
        &[("qq", account_id)],
        &[("qq", recipient_id)],
    )
    .await;

    let referenced = send!(
        app,
        delete_with(&format!("/api/delivery-accounts/{account_id}"), &auth)
    );
    let referenced = assert_status!(referenced, StatusCode::CONFLICT);
    assert!(
        referenced.detail().contains("通道引用")
            && referenced.detail().contains(&format!("#{channel_id}")),
        "{}",
        referenced.detail()
    );

    let deleted_channel = send!(
        app,
        delete_with(&format!("/api/channels/{channel_id}"), &auth)
    );
    assert_status!(deleted_channel, StatusCode::OK);
    let now = Utc::now().naive_utc();
    let pending_session = queries::recipient_bind_sessions::insert(
        &fixture.pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &hash_token(&format!("pending-{}", fixture.prefix)),
            created_by: user.id,
            recipient_id,
            delivery_account_id: account_id,
            provider: "qq",
            created_at: now,
            updated_at: now,
            expires_at: now + ChronoDuration::minutes(5),
        },
    )
    .await
    .expect("插入待完成绑定会话失败");
    let deleted = send!(
        app,
        delete_with(&format!("/api/delivery-accounts/{account_id}"), &auth)
    );
    assert_status!(deleted, StatusCode::OK);
    let remaining: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts WHERE id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询账号删除结果失败");
    assert_eq!(remaining, 0);
    let remaining_bindings: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings WHERE delivery_account_id = ?",
    )
    .bind(account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定级联删除失败");
    assert_eq!(remaining_bindings, 0);
    let remaining_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions WHERE id = ?",
    )
    .bind(pending_session)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定会话级联删除失败");
    assert_eq!(remaining_sessions, 0);
    let recipient_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM recipients WHERE id = ?")
            .bind(recipient_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询接收人保留结果失败");
    assert_eq!(recipient_count, 1);

    let audit_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
         WHERE action = 'delivery_account.create' AND target_id = ?",
    )
    .bind(account_id.to_string())
    .fetch_one(&fixture.pool)
    .await
    .expect("查询账号审计失败");
    assert!(audit_count >= 1);
}

#[actix_web::test]
async fn recipient_bindings_owner_scope_and_delete_protection() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "recipient-crud").await;
    let (_other, other_token) = make_user(&fixture, "recipient-other").await;
    let auth = cookies(&token);
    let other_auth = cookies(&other_token);
    let qq_account = create_qq_account_row(
        &fixture,
        user.id,
        "接收人 QQ 账号",
        &format!("recipient-qq-{}", fixture.prefix),
        "recipient-qq-secret",
    )
    .await;
    let wechat_account = create_wechat_account_row(
        &fixture,
        user.id,
        "接收人微信账号",
        &format!("recipient-wechat-{}", fixture.prefix),
        "active",
    )
    .await;

    let created = send!(
        app,
        post_json_with("/api/recipients", &json!({"name": "主接收人"}), &auth)
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let recipient_id = created["id"].as_i64().expect("接收人响应缺少 id");
    assert_eq!(created["owner_email"], json!(user.email));
    assert_eq!(created["bindings"], json!([]));

    let duplicate = send!(
        app,
        post_json_with("/api/recipients", &json!({"name": "主接收人"}), &auth)
    );
    assert_status!(duplicate, StatusCode::CONFLICT);
    let list = send!(app, get_with("/api/recipients", &auth));
    let list = assert_status!(list, StatusCode::OK).json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(
        assert_status!(
            send!(app, get_with("/api/recipients", &other_auth)),
            StatusCode::OK
        )
        .json(),
        json!([])
    );
    let forbidden_patch = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}"),
            &json!({"enabled": false}),
            &other_auth
        )
    );
    assert_status!(forbidden_patch, StatusCode::NOT_FOUND);
    let forbidden_delete = send!(
        app,
        delete_with(&format!("/api/recipients/{recipient_id}"), &other_auth)
    );
    assert_status!(forbidden_delete, StatusCode::NOT_FOUND);

    let qq_identity = format!("qq-openid-{}", fixture.prefix);
    let wechat_identity = format!("wx-openid-{}", fixture.prefix);
    create_binding_row(&fixture, recipient_id, qq_account, "qq", &qq_identity).await;
    let wechat_binding = create_binding_row(
        &fixture,
        recipient_id,
        wechat_account,
        "wechat_ilink",
        &wechat_identity,
    )
    .await;
    let now = Utc::now().naive_utc();
    let context = encrypt_secret("context-token", Some(&fixture.fernet_key));
    sqlx::query(
        "UPDATE recipient_bindings SET context_token = ?, context_token_hash = ?, \
         context_token_captured_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&context)
    .bind(hash_token("context-token"))
    .bind(now)
    .bind(now)
    .bind(wechat_binding)
    .execute(&fixture.pool)
    .await
    .expect("写入微信上下文失败");

    let detail = send!(app, get_with("/api/recipients", &auth));
    let detail = assert_status!(detail, StatusCode::OK);
    let detail_text = detail.text();
    assert!(!detail_text.contains(&qq_identity), "响应泄露 QQ openid");
    assert!(
        !detail_text.contains(&wechat_identity),
        "响应泄露微信 user_id"
    );
    assert!(
        !detail_text.contains("context-token"),
        "响应泄露 context_token"
    );
    let detail = detail.json();
    let detail = detail
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(recipient_id))
        .expect("接收人列表缺少测试接收人");
    assert_eq!(detail["bindings"].as_array().unwrap().len(), 2);
    let wechat_view = detail["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|binding| binding["provider"] == json!("wechat"))
        .expect("缺少微信绑定");
    assert_eq!(wechat_view["token_state"], json!("active"));
    assert_eq!(wechat_view["status"], json!("active"));
    assert!(wechat_view["user_id_masked"].as_str().is_some());
    assert_eq!(wechat_view["keepalive_enabled"], json!(false));

    let forbidden_keepalive = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/wechat/{wechat_account}"),
            &json!({"keepalive_enabled": true}),
            &other_auth
        )
    );
    assert_status!(forbidden_keepalive, StatusCode::NOT_FOUND);
    let non_wechat_keepalive = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/qq/{qq_account}"),
            &json!({"keepalive_enabled": true}),
            &auth
        )
    );
    assert_status!(non_wechat_keepalive, StatusCode::BAD_REQUEST);
    let enabled = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/wechat/{wechat_account}"),
            &json!({"keepalive_enabled": true}),
            &auth
        )
    );
    let enabled = assert_status!(enabled, StatusCode::OK);
    assert_eq!(enabled.json()["keepalive_enabled"], json!(true));
    let detail = send!(app, get_with("/api/recipients", &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    let persisted = detail
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(recipient_id))
        .and_then(|item| item["bindings"].as_array())
        .unwrap()
        .iter()
        .find(|binding| binding["provider"] == json!("wechat"))
        .expect("缺少微信绑定");
    assert_eq!(persisted["keepalive_enabled"], json!(true));
    let disabled = send!(
        app,
        patch_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/wechat/{wechat_account}"),
            &json!({"keepalive_enabled": false}),
            &auth
        )
    );
    let disabled = assert_status!(disabled, StatusCode::OK);
    assert_eq!(disabled.json()["keepalive_enabled"], json!(false));
    let stored: bool =
        sqlx::query_scalar("SELECT keepalive_enabled FROM recipient_bindings WHERE id = ?")
            .bind(wechat_binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(!stored);

    let session = send!(
        app,
        post_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/wechat"),
            &json!({"delivery_account_id": wechat_account}),
            &auth
        )
    );
    let duplicate_session = assert_status!(session, StatusCode::CONFLICT);
    assert!(duplicate_session.detail().contains("已有绑定"));

    let mismatch = send!(
        app,
        post_json_with(
            &format!("/api/recipients/{recipient_id}/bindings/qq"),
            &json!({"delivery_account_id": wechat_account}),
            &auth
        )
    );
    assert_status!(mismatch, StatusCode::UNPROCESSABLE_ENTITY);

    let second = send!(
        app,
        post_json_with("/api/recipients", &json!({"name": "待绑定接收人"}), &auth)
    );
    let second_id = assert_status!(second, StatusCode::CREATED).json()["id"]
        .as_i64()
        .unwrap();
    let first_session = send!(
        app,
        post_json_with(
            &format!("/api/recipients/{second_id}/bindings/wechat"),
            &json!({"delivery_account_id": wechat_account}),
            &auth
        )
    );
    let first_session = assert_status!(first_session, StatusCode::CREATED).json();
    let session_id = first_session["id"].as_i64().expect("绑定会话缺少 id");
    let code = first_session["code"]
        .as_str()
        .expect("绑定会话缺少绑定码")
        .to_string();
    assert_eq!(code.chars().count(), 8);
    assert_eq!(first_session["status"], json!("pending"));
    assert!(first_session["url"].is_null());
    let stored_hash: String =
        sqlx::query_scalar("SELECT code_hash FROM recipient_bind_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询绑定码哈希失败");
    assert_eq!(stored_hash, hash_token(&code));
    assert_ne!(stored_hash, code);

    let session_view = send!(
        app,
        get_with(
            &format!("/api/recipients/{second_id}/binding-sessions/{session_id}"),
            &auth
        )
    );
    let session_view = assert_status!(session_view, StatusCode::OK).json();
    assert_eq!(session_view["status"], json!("pending"));
    assert!(session_view["code"].is_null());
    assert_eq!(session_view["recipient_id"], json!(second_id));
    let other_session_view = send!(
        app,
        get_with(
            &format!("/api/recipients/{second_id}/binding-sessions/{session_id}"),
            &other_auth
        )
    );
    assert_status!(other_session_view, StatusCode::NOT_FOUND);

    for _ in 0..4 {
        let created_session = send!(
            app,
            post_json_with(
                &format!("/api/recipients/{second_id}/bindings/wechat"),
                &json!({"delivery_account_id": wechat_account}),
                &auth
            )
        );
        assert_status!(created_session, StatusCode::CREATED);
    }
    let too_many = send!(
        app,
        post_json_with(
            &format!("/api/recipients/{second_id}/bindings/wechat"),
            &json!({"delivery_account_id": wechat_account}),
            &auth
        )
    );
    let too_many = assert_status!(too_many, StatusCode::CONFLICT);
    assert!(too_many.detail().contains("上限"));

    let unbound = send!(
        app,
        delete_with(
            &format!("/api/recipients/{recipient_id}/bindings/wechat/{wechat_account}"),
            &auth
        )
    );
    assert_status!(unbound, StatusCode::OK);
    let binding_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
         WHERE recipient_id = ? AND delivery_account_id = ? AND provider = 'wechat_ilink'",
    )
    .bind(recipient_id)
    .bind(wechat_account)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询解绑结果失败");
    assert_eq!(binding_count, 0);

    let deleted = send!(
        app,
        delete_with(&format!("/api/recipients/{recipient_id}"), &auth)
    );
    assert_status!(deleted, StatusCode::OK);

    let (channel_id, _) = create_channel_row(
        &fixture,
        user.id,
        "single",
        None,
        &[("wechat_ilink", wechat_account)],
        &[("wechat", second_id)],
    )
    .await;
    let referenced = send!(
        app,
        delete_with(&format!("/api/recipients/{second_id}"), &auth)
    );
    let referenced = assert_status!(referenced, StatusCode::CONFLICT);
    assert!(referenced.detail().contains("通道目标"));
    let deleted_channel = send!(
        app,
        delete_with(&format!("/api/channels/{channel_id}"), &auth)
    );
    assert_status!(deleted_channel, StatusCode::OK);
    let deleted = send!(
        app,
        delete_with(&format!("/api/recipients/{second_id}"), &auth)
    );
    assert_status!(deleted, StatusCode::OK);
}

#[actix_web::test]
async fn channel_modes_validate_accounts_targets_and_one_time_secrets() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "channel-modes").await;
    let (other, other_token) = make_user(&fixture, "channel-modes-other").await;
    let auth = cookies(&token);
    let other_auth = cookies(&other_token);
    let qq_account = create_qq_account_row(
        &fixture,
        user.id,
        "模式 QQ 账号",
        &format!("mode-qq-{}", fixture.prefix),
        "mode-qq-secret",
    )
    .await;
    let wechat_account = create_wechat_account_row(
        &fixture,
        user.id,
        "模式微信账号",
        &format!("mode-wechat-{}", fixture.prefix),
        "active",
    )
    .await;
    let dual = create_recipient_row(&fixture, user.id, "双边接收人", true).await;
    create_binding_row(
        &fixture,
        dual,
        qq_account,
        "qq",
        &format!("dual-qq-{}", fixture.prefix),
    )
    .await;
    create_binding_row(
        &fixture,
        dual,
        wechat_account,
        "wechat_ilink",
        &format!("dual-wechat-{}", fixture.prefix),
    )
    .await;
    let qq_only = create_recipient_row(&fixture, user.id, "单边接收人", true).await;
    create_binding_row(
        &fixture,
        qq_only,
        qq_account,
        "qq",
        &format!("single-qq-{}", fixture.prefix),
    )
    .await;
    let other_account = create_qq_account_row(
        &fixture,
        other.id,
        "他人 QQ 账号",
        &format!("mode-other-qq-{}", fixture.prefix),
        "other-qq-secret",
    )
    .await;

    let single = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "single",
                "destinations": [{"provider": "qq", "delivery_account_id": qq_account}],
                "targets": [{
                    "provider": "qq",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    let single = assert_status!(single, StatusCode::CREATED);
    let single_body = single.json();
    let single_id = single_body["id"].as_i64().unwrap();
    let single_token = single_body["webhook_token"]
        .as_str()
        .expect("创建通道缺少一次性 token")
        .to_string();
    assert!(single_body.get("secret").is_none());

    let channels = send!(app, get_with("/api/channels", &auth));
    let channels = assert_status!(channels, StatusCode::OK);
    let channels_text = channels.text();
    assert!(!channels_text.contains(&single_token));
    assert!(!channels_text.contains("mode-qq-secret"));
    let channels = channels.json();
    let single_view = channels
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["id"] == json!(single_id))
        .expect("通道列表缺少单通道");
    assert_eq!(single_view["mode"], json!("single"));
    assert_eq!(single_view["migration_required"], json!(false));
    assert!(single_view["primary_provider"].is_null());
    assert_eq!(single_view["destinations"].as_array().unwrap().len(), 1);
    assert_eq!(single_view["targets"].as_array().unwrap().len(), 1);
    assert_eq!(
        single_view["destinations"][0]["delivery_account_id"],
        json!(qq_account)
    );
    assert_eq!(single_view["targets"][0]["recipient_id"], json!(qq_only));
    assert!(single_view.get("webhook_token").is_none());
    assert!(single_view.get("secret").is_none());

    let failover = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "failover",
                "primary_provider": "wechat",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                    {"provider": "wechat_ilink", "delivery_account_id": wechat_account},
                ],
                "targets": [{
                    "provider": "both",
                    "target_kind": "recipient",
                    "recipient_id": dual,
                }],
            }),
            &auth
        )
    );
    let failover = assert_status!(failover, StatusCode::CREATED);
    let failover_id = failover.json()["id"].as_i64().unwrap();
    let channels = send!(app, get_with("/api/channels", &auth));
    let channels = assert_status!(channels, StatusCode::OK).json();
    let failover_view = channels
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["id"] == json!(failover_id))
        .expect("通道列表缺少主备通道");
    assert_eq!(failover_view["mode"], json!("failover"));
    assert_eq!(failover_view["migration_required"], json!(false));
    assert_eq!(failover_view["primary_provider"], json!("wechat"));
    assert_eq!(failover_view["wechat_pending_ttl_seconds"], json!(3600));
    assert_eq!(failover_view["destinations"].as_array().unwrap().len(), 2);

    let parallel = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "parallel",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                    {"provider": "wechat_ilink", "delivery_account_id": wechat_account},
                ],
                "targets": [{
                    "provider": "both",
                    "target_kind": "recipient",
                    "recipient_id": dual,
                }],
            }),
            &auth
        )
    );
    let parallel = assert_status!(parallel, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(parallel.detail().contains("并行模式已移除"));

    let (legacy_parallel_id, _) = create_channel_row(
        &fixture,
        user.id,
        "parallel",
        None,
        &[("qq", qq_account), ("wechat_ilink", wechat_account)],
        &[("both", dual)],
    )
    .await;
    let channels = send!(app, get_with("/api/channels", &auth));
    let channels = assert_status!(channels, StatusCode::OK).json();
    let parallel_view = channels
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["id"] == json!(legacy_parallel_id))
        .expect("通道列表缺少历史并行通道");
    assert_eq!(parallel_view["mode"], json!("parallel"));
    assert_eq!(parallel_view["migration_required"], json!(true));
    assert!(parallel_view["primary_provider"].is_null());

    let migrated = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{legacy_parallel_id}"),
            &json!({
                "mode": "single",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                ],
                "targets": [{
                    "provider": "qq",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    assert_status!(migrated, StatusCode::OK);
    let channels = send!(app, get_with("/api/channels", &auth));
    let channels = assert_status!(channels, StatusCode::OK).json();
    let migrated_view = channels
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["id"] == json!(legacy_parallel_id))
        .expect("通道列表缺少迁移后的通道");
    assert_eq!(migrated_view["mode"], json!("single"));
    assert_eq!(migrated_view["migration_required"], json!(false));

    let invalid_single = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "single",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                    {"provider": "wechat_ilink", "delivery_account_id": wechat_account},
                ],
                "targets": [{
                    "provider": "qq",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    assert_status!(invalid_single, StatusCode::UNPROCESSABLE_ENTITY);

    let failover_group = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "failover",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                    {"provider": "wechat_ilink", "delivery_account_id": wechat_account},
                ],
                "targets": [{
                    "provider": "qq",
                    "target_kind": "qq_group",
                    "group_openid": format!("group-{}", fixture.prefix),
                }],
            }),
            &auth
        )
    );
    let failover_group = assert_status!(failover_group, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(failover_group.detail().contains("主备"));

    let parallel_missing = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({
                "hook_type": "dingtalk",
                "mode": "parallel",
                "destinations": [
                    {"provider": "qq", "delivery_account_id": qq_account},
                    {"provider": "wechat_ilink", "delivery_account_id": wechat_account},
                ],
                "targets": [{
                    "provider": "both",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    let parallel_missing = assert_status!(parallel_missing, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(parallel_missing.detail().contains("并行模式已移除"));

    let foreign_account_patch = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{single_id}"),
            &json!({
                "destinations": [
                    {"provider": "qq", "delivery_account_id": other_account},
                ],
                "targets": [{
                    "provider": "qq",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    assert_status!(foreign_account_patch, StatusCode::NOT_FOUND);
    let foreign_patch_as_other = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{single_id}"),
            &json!({"enabled": false}),
            &other_auth
        )
    );
    assert_status!(foreign_patch_as_other, StatusCode::NOT_FOUND);
}

#[actix_web::test]
async fn delivery_list_detail_retry_and_stats_use_message_semantics() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "delivery-stats").await;
    let (other, other_token) = make_user(&fixture, "delivery-stats-other").await;
    let auth = cookies(&token);
    let other_auth = cookies(&other_token);
    let account = create_qq_account_row(
        &fixture,
        user.id,
        "统计账号",
        &format!("stats-{}", fixture.prefix),
        "stats-secret",
    )
    .await;

    let delivered = create_delivery_row(&fixture, user.id, None, "delivered", 1).await;
    let partial = create_delivery_row(&fixture, user.id, None, "partial", 3).await;
    let failed = create_delivery_row(&fixture, user.id, None, "failed", 1).await;
    let waiting = create_delivery_row(&fixture, user.id, None, "waiting_token", 1).await;
    let expired = create_delivery_row(&fixture, user.id, None, "expired", 1).await;
    let cancelled = create_delivery_row(&fixture, user.id, None, "cancelled", 1).await;
    let other_delivery = create_delivery_row(&fixture, other.id, None, "failed", 1).await;

    create_leg_row(
        &fixture,
        delivered,
        user.id,
        account,
        "fallback",
        "not_needed",
        0,
    )
    .await;
    let primary_leg = create_leg_row(
        &fixture,
        partial,
        user.id,
        account,
        "primary",
        "succeeded",
        3,
    )
    .await;
    create_leg_row(
        &fixture, partial, user.id, account, "fallback", "skipped", 0,
    )
    .await;
    create_target_row(
        &fixture,
        partial,
        primary_leg,
        "delivered_unconfirmed",
        "target-a",
    )
    .await;
    create_target_row(&fixture, partial, primary_leg, "failed", "target-b").await;
    create_target_row(&fixture, partial, primary_leg, "expired", "target-c").await;
    sqlx::query(
        "UPDATE deliveries SET delivered_targets = 0, unconfirmed_targets = 1, \
         failed_targets = 1, expired_targets = 1 WHERE id = ?",
    )
    .bind(partial)
    .execute(&fixture.pool)
    .await
    .expect("更新 delivery 汇总失败");

    let list = send!(
        app,
        get_with("/api/deliveries?status=partial&page=1&page_size=20", &auth)
    );
    let list = assert_status!(list, StatusCode::OK).json();
    assert_eq!(list["total"], json!(1));
    assert_eq!(list["page"], json!(1));
    assert_eq!(list["page_size"], json!(20));
    assert_eq!(list["items"][0]["id"], json!(partial));
    assert_eq!(list["items"][0]["status"], json!("partial"));
    assert_eq!(list["items"][0]["mode"], json!("single"));
    assert_eq!(list["items"][0]["targets_total"], json!(3));
    assert_eq!(list["items"][0]["delivered_count"], json!(0));
    assert_eq!(list["items"][0]["unconfirmed_count"], json!(1));
    assert_eq!(list["items"][0]["failed_count"], json!(1));
    assert_eq!(list["items"][0]["content_preview"], json!("测试正文"));

    let detail = send!(app, get_with(&format!("/api/deliveries/{partial}"), &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    assert_eq!(detail["id"], json!(partial));
    assert_eq!(detail["legs"].as_array().unwrap().len(), 2);
    assert_eq!(detail["targets"].as_array().unwrap().len(), 3);
    assert!(detail["created_at"].is_string());
    assert!(detail["content"].is_string());
    assert!(detail["targets"][0].get("pending_expires_at").is_some());
    let foreign_detail = send!(
        app,
        get_with(&format!("/api/deliveries/{partial}"), &other_auth)
    );
    assert_status!(foreign_detail, StatusCode::NOT_FOUND);
    let foreign_list = send!(app, get_with("/api/deliveries", &other_auth));
    let foreign_list = assert_status!(foreign_list, StatusCode::OK).json();
    assert_eq!(foreign_list["total"], json!(1));
    assert_eq!(foreign_list["items"][0]["id"], json!(other_delivery));

    let retry_body = json!({"retry_idempotency_key": "retry-once"});
    let retry = send!(
        app,
        post_json_with(
            &format!("/api/deliveries/{partial}/retry"),
            &retry_body,
            &auth
        )
    );
    let retry = assert_status!(retry, StatusCode::CREATED).json();
    let retry_id = retry["id"].as_i64().expect("重试响应缺少 id");
    assert_eq!(retry["retry_of_delivery_id"], json!(partial));
    assert_eq!(retry["idempotent"], json!(false));
    let retry_delivery: (i64, i32, i32) = sqlx::query_as(
        "SELECT total_targets, (SELECT COUNT(*) FROM delivery_leg_targets WHERE delivery_id = ?), \
         (SELECT COUNT(*) FROM delivery_legs WHERE delivery_id = ?) FROM deliveries WHERE id = ?",
    )
    .bind(retry_id)
    .bind(retry_id)
    .bind(retry_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询重试 delivery 失败");
    assert_eq!(retry_delivery, (2, 2, 1));
    let (leg_target_count, leg_pending_count): (i32, i32) = sqlx::query_as(
        "SELECT target_count, pending_targets FROM delivery_legs WHERE delivery_id = ?",
    )
    .bind(retry_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询重试 leg 失败");
    assert_eq!((leg_target_count, leg_pending_count), (2, 2));
    let retry_statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM delivery_leg_targets WHERE delivery_id = ? ORDER BY id",
    )
    .bind(retry_id)
    .fetch_all(&fixture.pool)
    .await
    .expect("查询重试 target 状态失败");
    assert_eq!(retry_statuses, vec!["pending", "pending"]);
    let repeated = send!(
        app,
        post_json_with(
            &format!("/api/deliveries/{partial}/retry"),
            &retry_body,
            &auth
        )
    );
    let repeated = assert_status!(repeated, StatusCode::OK).json();
    assert_eq!(repeated["id"], json!(retry_id));
    assert_eq!(repeated["idempotent"], json!(true));
    let retry_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE retry_of_delivery_id = ?",
    )
    .bind(partial)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询重试幂等结果失败");
    assert_eq!(retry_count, 1);

    let delivered_retry = send!(
        app,
        post_json_with(
            &format!("/api/deliveries/{delivered}/retry"),
            &json!({"retry_idempotency_key": "delivered-retry"}),
            &auth
        )
    );
    assert_status!(delivered_retry, StatusCode::CONFLICT);
    let foreign_retry = send!(
        app,
        post_json_with(
            &format!("/api/deliveries/{partial}/retry"),
            &json!({"retry_idempotency_key": "foreign"}),
            &other_auth
        )
    );
    assert_status!(foreign_retry, StatusCode::NOT_FOUND);

    let stats = send!(app, get_with("/api/stats", &auth));
    let stats = assert_status!(stats, StatusCode::OK).json();
    assert_eq!(stats["business"]["total"], json!(7));
    assert_eq!(stats["business"]["delivered"], json!(1));
    assert_eq!(stats["business"]["partial"], json!(1));
    assert_eq!(stats["business"]["failed"], json!(1));
    assert_eq!(stats["business"]["waiting_token"], json!(1));
    assert_eq!(stats["business"]["expired"], json!(1));
    assert_eq!(stats["business"]["cancelled"], json!(1));
    assert_eq!(stats["business"]["success_rate"], json!(0.25));
    assert_eq!(stats["operations"]["legs_total"], json!(3));
    assert_eq!(stats["operations"]["legs_succeeded"], json!(1));
    assert_eq!(stats["operations"]["legs_failed"], json!(0));
    assert_eq!(stats["operations"]["legs_skipped"], json!(2));
    assert_eq!(stats["operations"]["targets_total"], json!(5));
    assert_eq!(stats["operations"]["targets_delivered"], json!(0));
    assert_eq!(
        stats["operations"]["targets_delivered_unconfirmed"],
        json!(1)
    );
    assert_eq!(stats["operations"]["targets_failed"], json!(1));
    assert_eq!(stats["operations"]["targets_expired"], json!(1));
    assert_eq!(stats["operations"]["fallback_count"], json!(1));
    assert_eq!(stats["operations"]["fallback_rate"], json!(0.3333));
    assert_eq!(stats["operations"]["unconfirmed_count"], json!(1));
    assert_eq!(stats["operations"]["unconfirmed_rate"], json!(1.0));

    let _ = (delivered, failed, waiting, expired, cancelled);
}

#[actix_web::test]
async fn delivery_detail_exposes_takeover_reason_and_only_active_pending_expiry() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "delivery-takeover-detail").await;
    let auth = cookies(&token);
    let account = create_qq_account_row(
        &fixture,
        user.id,
        "接管展示账号",
        &format!("takeover-detail-{}", fixture.prefix),
        "takeover-secret",
    )
    .await;
    let delivery = create_delivery_row(&fixture, user.id, None, "delivered", 2).await;
    sqlx::query(
        "UPDATE deliveries SET mode = 'failover', primary_provider = 'wechat_ilink' WHERE id = ?",
    )
    .bind(delivery)
    .execute(&fixture.pool)
    .await
    .expect("更新 delivery 模式失败");
    let leg = create_leg_row(&fixture, delivery, user.id, account, "primary", "failed", 2).await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let cancelled =
        create_target_row(&fixture, delivery, leg, "cancelled", "takeover-cancelled").await;
    sqlx::query(
        "UPDATE delivery_leg_targets SET error_code = '-2', error_message = '微信上下文已失效', \
         cancel_reason = 'superseded_by_provider', completed_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(cancelled)
    .execute(&fixture.pool)
    .await
    .expect("更新接管 target 失败");
    let active = create_target_row(&fixture, delivery, leg, "pending", "takeover-active").await;
    sqlx::query(
        "UPDATE delivery_leg_targets SET error_code = '-2', error_message = '微信上下文已失效' \
         WHERE id = ?",
    )
    .bind(active)
    .execute(&fixture.pool)
    .await
    .expect("更新活跃 pending target 失败");
    let expires_at = now + chrono::Duration::hours(1);
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
          expires_at, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'enc1:test', ?, ?, 'pending', ?, ?)",
    )
    .bind(delivery)
    .bind(leg)
    .bind(active)
    .bind(now)
    .bind(expires_at)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入活跃待补发失败");

    let detail = send!(app, get_with(&format!("/api/deliveries/{delivery}"), &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    let targets = detail["targets"].as_array().unwrap();
    let cancelled_view = targets
        .iter()
        .find(|target| target["id"] == json!(cancelled))
        .expect("缺少已转投 target");
    assert_eq!(
        cancelled_view["cancel_reason"],
        json!("superseded_by_provider")
    );
    assert_eq!(cancelled_view["error_code"], json!("-2"));
    assert_eq!(cancelled_view["error_message"], json!("微信上下文已失效"));
    assert!(cancelled_view["pending_expires_at"].is_null());
    let active_view = targets
        .iter()
        .find(|target| target["id"] == json!(active))
        .expect("缺少活跃 pending target");
    assert!(active_view["cancel_reason"].is_null());
    let expires_label = if expires_at.and_utc().timestamp_subsec_micros() == 0 {
        expires_at.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        expires_at.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    };
    assert_eq!(active_view["pending_expires_at"], json!(expires_label));

    sqlx::query("UPDATE deliveries SET mode = 'parallel', primary_provider = NULL WHERE id = ?")
        .bind(delivery)
        .execute(&fixture.pool)
        .await
        .expect("切换历史并行展示失败");
    let detail = send!(app, get_with(&format!("/api/deliveries/{delivery}"), &auth));
    let detail = assert_status!(detail, StatusCode::OK).json();
    assert_eq!(detail["mode"], json!("parallel"));
    assert_eq!(detail["legs"][0]["role"], json!("parallel"));
}
