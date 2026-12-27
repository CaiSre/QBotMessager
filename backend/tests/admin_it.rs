//! 管理端集成测试。
//!
//! 覆盖范围：
//! - 统计接口（时区、钩子类型分布）
//! - 通道与机器人的 QQ 主机白名单、通道凭据轮换
//! - 系统设置目录导出、持久化、校验与即时生效
//! - 用户管理（角色与状态保护、邀请码）与资源隔离
//! - OAuth 提供方 CRUD、密钥回显掩码、GitHub 预设
//! - 统计接口（时区边界、target 聚合、来源与趋势）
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
use qbotmessager::config::{AppMode, Config};
use qbotmessager::crypto::{decrypt_secret, encrypt_secret, hash_token};
use qbotmessager::db::models::{ROLE_ADMIN, ROLE_OWNER, ROLE_USER, STATUS_ACTIVE, STATUS_DISABLED};
use qbotmessager::db::queries;
use qbotmessager::plugins::custom;
use qbotmessager::services::runtime_settings::{
    CATALOG, GROUP_ACCOUNT, GROUP_MAIL, GROUP_NETWORK, GROUP_QQ, GROUP_QUEUE, GROUP_RETENTION,
    GROUP_SITE, GROUP_WECHAT, RuntimeSettings, SECTION_EMAIL_CODES, SECTION_RETENTION_DAYS,
    SECTION_RETENTION_INTERVAL, SECTION_SMTP,
};
use qbotmessager::state::AppState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Connection as _;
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
        bootstrap_owner_email: String::new(),
        bootstrap_owner_password: String::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 10,
        db_max_overflow: 20,
        db_pool_timeout: 10,
        app_mode: Default::default(),
        worker_shards: 1,
        worker_shard_indices: vec![0],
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

fn single_qq_channel_body(
    hook_type: &str,
    push_source: &str,
    account_id: i64,
    recipient_id: i64,
) -> Value {
    let mut body = json!({
        "hook_type": hook_type,
        "mode": "single",
        "destinations": [{"provider": "qq", "delivery_account_id": account_id}],
        "targets": [{
            "provider": "qq",
            "target_kind": "recipient",
            "recipient_id": recipient_id,
        }],
    });
    if !push_source.is_empty() {
        body["push_source"] = json!(push_source);
    }
    body
}

fn single_qq_group_channel_body(hook_type: &str, account_id: i64, group_openid: &str) -> Value {
    json!({
        "hook_type": hook_type,
        "mode": "single",
        "destinations": [{"provider": "qq", "delivery_account_id": account_id}],
        "targets": [{
            "provider": "qq",
            "target_kind": "qq_group",
            "group_openid": group_openid,
        }],
    })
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

/// 创建管理员账号（管理员与所有者共用的管理能力）。
async fn make_admin(fixture: &Fixture, label: &str) -> (Account, String) {
    let account = make_account(fixture, label, Some(PASSWORD), ROLE_ADMIN, STATUS_ACTIVE).await;
    let token = token_for(fixture, account.id).await;
    (account, token)
}

/// 创建所有者账号；唯一约束要求先把既有所有者降为管理员。
async fn make_owner(fixture: &Fixture, label: &str) -> (Account, String) {
    sqlx::query("UPDATE users SET role = ? WHERE role = ?")
        .bind(ROLE_ADMIN)
        .bind(ROLE_OWNER)
        .execute(&fixture.pool)
        .await
        .expect("降级既有所有者失败");
    let account = make_account(fixture, label, Some(PASSWORD), ROLE_OWNER, STATUS_ACTIVE).await;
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

async fn system_setting_value(pool: &MySqlPool, key: &str) -> Option<String> {
    sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .expect("查询系统设置失败")
}

async fn restore_system_setting(pool: &MySqlPool, key: &str, previous: Option<&str>) {
    match previous {
        Some(value) => {
            let now = Utc::now().naive_utc();
            sqlx::query(
                "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
                 VALUES (?, ?, ?, ?) \
                 ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
            )
            .bind(key)
            .bind(value)
            .bind(now)
            .bind(now)
            .execute(pool)
            .await
            .expect("恢复系统设置失败");
        }
        None => {
            sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
                .bind(key)
                .execute(pool)
                .await
                .expect("清理系统设置失败");
        }
    }
}

/// 故障注入 SQL 的清理守卫：测试 panic 展开时无法 await，退化为独立连接同步执行清理。
struct SqlCleanupGuard {
    url: String,
    sql: &'static str,
    armed: bool,
}

impl SqlCleanupGuard {
    fn new(sql: &'static str) -> Self {
        Self {
            url: database_url(),
            sql,
            armed: true,
        }
    }

    async fn run(&mut self, pool: &MySqlPool) {
        sqlx::raw_sql(self.sql)
            .execute(pool)
            .await
            .expect("执行故障注入清理 SQL 失败");
        self.armed = false;
    }
}

impl Drop for SqlCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let url = self.url.clone();
        let sql = self.sql;
        let _ = std::thread::spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                runtime.block_on(async move {
                    if let Ok(mut conn) = sqlx::MySqlConnection::connect(&url).await {
                        let _ = sqlx::raw_sql(sql).execute(&mut conn).await;
                    }
                });
            }
        })
        .join();
    }
}

// --------------------------------------------------------------------------- 权限

#[actix_web::test]
async fn requires_login_returns_401() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());

    for uri in [
        "/api/channels",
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

    let reply = send!(app, get_with("/api/channels", &[("sid", "bad-token")]));
    let reply = assert_status!(reply, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.detail(), "未登录");
}

#[actix_web::test]
async fn legacy_bot_routes_return_generic_404() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(fixture.state.clone()))
            .configure(qbotmessager::api::configure)
            .configure(qbotmessager::web::configure),
    )
    .await;
    let (_user, token) = make_user(&fixture, "legacy404").await;
    let auth = cookies(&token);

    for (method, uri) in [
        (Method::GET, "/api/bot-profiles"),
        (Method::POST, "/api/bot-profiles"),
        (Method::PATCH, "/api/bot-profiles/1"),
        (Method::DELETE, "/api/bot-profiles/1"),
        (Method::POST, "/api/bot-profiles/1/bind-codes"),
        (Method::GET, "/api/bot-profiles/1/bind-codes/ABCD2345"),
    ] {
        let body = matches!(method.as_str(), "POST" | "PATCH").then(|| json!({}));
        let reply = send!(app, request(method, uri, body.as_ref(), &auth));
        let reply = assert_status!(reply, StatusCode::NOT_FOUND);
        assert_eq!(reply.detail(), "接口不存在", "{uri}");
    }

    let reply = send!(app, get_with("/api/bot-profiles", &[]));
    let reply = assert_status!(reply, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "接口不存在");
}

#[actix_web::test]
async fn removed_log_routes_return_generic_404() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(fixture.state.clone()))
            .configure(qbotmessager::api::configure)
            .configure(qbotmessager::web::configure),
    )
    .await;
    let (_user, token) = make_user(&fixture, "logs404").await;
    let auth = cookies(&token);

    for uri in ["/api/logs", "/api/logs/1"] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::NOT_FOUND);
        assert_eq!(reply.detail(), "接口不存在", "{uri}");
    }
}

#[actix_web::test]
async fn regular_user_is_scoped_and_forbidden() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "scope").await;
    let auth = cookies(&token);

    // 资源端点可用，但只见自己的数据。
    let channels = send!(app, get_with("/api/channels", &auth));
    let channels = assert_status!(channels, StatusCode::OK);
    assert_eq!(channels.json(), json!([]));

    // 管理员/所有者共用端点：普通用户 403「仅管理员可操作」。
    for uri in [
        "/api/admin/users",
        "/api/admin/invites",
        "/api/admin/alerts",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅管理员可操作", "{uri}");
    }

    // 所有者专属端点：普通用户 403「仅所有者可操作」。
    for uri in ["/api/admin/oauth-providers", "/api/admin/settings"] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅所有者可操作", "{uri}");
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
    assert_eq!(patch.detail(), "仅所有者可操作");

    let create_invite = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &auth)
    );
    let create_invite = assert_status!(create_invite, StatusCode::FORBIDDEN);
    assert_eq!(create_invite.detail(), "仅管理员可操作");

    let revoke = send!(app, delete_with("/api/admin/invites/1", &auth));
    let revoke = assert_status!(revoke, StatusCode::FORBIDDEN);
    assert_eq!(revoke.detail(), "仅管理员可操作");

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
    let create_provider = assert_status!(create_provider, StatusCode::FORBIDDEN);
    assert_eq!(create_provider.detail(), "仅所有者可操作");

    let transfer = send!(
        app,
        post_json_with("/api/admin/owner/transfer", &json!({"user_id": 1}), &auth)
    );
    let transfer = assert_status!(transfer, StatusCode::FORBIDDEN);
    assert_eq!(transfer.detail(), "仅所有者可操作");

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
    let reply = send!(app, get_with("/api/channels", &cookies(&disabled_token)));
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "账号已停用");
}

#[actix_web::test]
async fn disabled_account_cannot_access_admin_routes() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let disabled = make_account(
        &fixture,
        "disabled-admin",
        Some(PASSWORD),
        ROLE_ADMIN,
        STATUS_DISABLED,
    )
    .await;
    let token = token_for(&fixture, disabled.id).await;
    let auth = cookies(&token);
    for uri in [
        "/api/admin/users",
        "/api/admin/settings",
        "/api/admin/audit",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "账号已停用", "{uri}");
    }
    let patch = send!(
        app,
        patch_json_with("/api/admin/settings", &json!({"qq_qps": 5}), &auth)
    );
    let patch = assert_status!(patch, StatusCode::FORBIDDEN);
    assert_eq!(patch.detail(), "账号已停用");
}

#[actix_web::test]
async fn alerts_list_contract_and_shared_access() {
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
async fn admin_writes_require_recent_step_up() {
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

// ------------------------------------------------------------------------- 通道

#[actix_web::test]
async fn channel_crud_rotate_and_secret() {
    // 以及 test_admin_api.py 中的通道 CRUD 契约
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "channel").await;
    let auth = cookies(&token);
    let account_id = create_qq_account_row(
        &fixture,
        user.id,
        "通道 QQ 账号",
        &format!("channel-{}", fixture.prefix),
        "channel-secret",
    )
    .await;
    let recipient_id = create_recipient_row(&fixture, user.id, "通道接收人", true).await;
    create_binding_row(
        &fixture,
        recipient_id,
        account_id,
        "qq",
        &format!("channel-openid-{}", fixture.prefix),
    )
    .await;

    let legacy = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "dingtalk", "push_source": "订单系统", "bot_profile_id": 1}),
            &auth
        )
    );
    let legacy = assert_status!(legacy, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(legacy.detail().contains("投递账号"), "{}", legacy.detail());

    let dingtalk = send!(
        app,
        post_json_with(
            "/api/channels",
            &single_qq_channel_body("dingtalk", "订单系统", account_id, recipient_id),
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
    assert!(item.get("bot_profile_id").is_none());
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
            &single_qq_channel_body("github", "", account_id, recipient_id),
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
        post_json_with("/api/channels", &json!({"hook_type": "slack"}), &auth)
    );
    let bad_hook_type = assert_status!(bad_hook_type, StatusCode::BAD_REQUEST);
    assert_eq!(bad_hook_type.detail(), "钩子类型不受支持");

    let too_long_source = send!(
        app,
        post_json_with(
            "/api/channels",
            &single_qq_channel_body("dingtalk", &"x".repeat(65), account_id, recipient_id,),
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
            &single_qq_channel_body("dingtalk", "订单系统", account_id, recipient_id),
            &other_auth
        )
    );
    let foreign_create = assert_status!(foreign_create, StatusCode::NOT_FOUND);
    assert_eq!(foreign_create.detail(), "投递账号不属于通道所有者");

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
async fn plugin_metadata_is_user_readable_and_toggle_admin_only() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, user_token) = make_user(&fixture, "pluguser").await;
    let (_admin, admin_token) = make_admin(&fixture, "plugadmin").await;
    sqlx::query("UPDATE plugins SET enabled = TRUE")
        .execute(&fixture.pool)
        .await
        .expect("重置插件状态失败");

    // /api/admin/* 要求管理员或所有者；普通用户从 /api/plugins 读取元数据。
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

    let blocked = send!(
        app,
        post_json_with(
            "/api/channels",
            &json!({"hook_type": "feishu"}),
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
    let (admin, admin_token) = make_admin(&fixture, "customadmin").await;
    let (_user, user_token) = make_user(&fixture, "customuser").await;
    let auth = cookies(&admin_token);

    // 仅管理员与所有者可管理自定义插件。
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
        StatusCode::BAD_REQUEST
    );

    // 名称、说明、字段映射路径、请求头数量与请求体上限在创建时校验。
    let over_headers: Vec<String> = (0..17).map(|index| format!("X-Rule-{index}")).collect();
    for invalid in [
        json!({"slug": format!("{suffix}-empty-name"), "name": "   "}),
        json!({
            "slug": format!("{suffix}-long-desc"),
            "name": "超长说明",
            "description": "a".repeat(513),
        }),
        json!({
            "slug": format!("{suffix}-bad-path"),
            "name": "非法路径",
            "message_rules": {"title": "$.a..b"},
        }),
        json!({
            "slug": format!("{suffix}-blank-path"),
            "name": "空白路径",
            "message_rules": {"title": "   "},
        }),
        json!({
            "slug": format!("{suffix}-many-headers"),
            "name": "过多请求头",
            "delivery_headers": over_headers,
        }),
        json!({
            "slug": format!("{suffix}-small-limit"),
            "name": "过小上限",
            "body_limit": 500,
        }),
    ] {
        let reply = send!(
            app,
            post_json_with("/api/admin/custom-plugins", &invalid, &auth)
        );
        assert_status!(reply, StatusCode::BAD_REQUEST);
    }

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

    // body_limit 更新生效；写入 0 清除覆盖并回落到全局上限，非法值拒绝。
    let patched_limit = send!(
        app,
        patch_json_with(
            &format!("/api/admin/custom-plugins/{slug}"),
            &json!({"body_limit": 2048}),
            &auth
        )
    );
    let patched_limit = assert_status!(patched_limit, StatusCode::OK).json();
    assert_eq!(patched_limit["body_limit"], json!(2048));
    let cleared_limit = send!(
        app,
        patch_json_with(
            &format!("/api/admin/custom-plugins/{slug}"),
            &json!({"body_limit": 0}),
            &auth
        )
    );
    let cleared_limit = assert_status!(cleared_limit, StatusCode::OK).json();
    assert!(cleared_limit["body_limit"].is_null());
    let stored_limit: Option<i32> =
        sqlx::query_scalar("SELECT body_limit FROM custom_plugins WHERE slug = ?")
            .bind(&slug)
            .fetch_one(&fixture.pool)
            .await
            .expect("读取自定义插件请求体上限失败");
    assert_eq!(stored_limit, None);
    assert_status!(
        send!(
            app,
            patch_json_with(
                &format!("/api/admin/custom-plugins/{slug}"),
                &json!({"body_limit": 500}),
                &auth
            )
        ),
        StatusCode::BAD_REQUEST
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

    // 创建投递通道：Webhook 地址必须包含本次下发的 token。
    let qq_account = create_qq_account_row(
        &fixture,
        admin.id,
        "自定义插件 QQ 账号",
        &format!("custom-qq-{}", fixture.prefix),
        "custom-qq-secret",
    )
    .await;
    let mut channel_body = single_qq_group_channel_body(
        &plugin_id,
        qq_account,
        &format!("custom-group-{}", fixture.prefix),
    );
    channel_body["auth_mode"] = json!("signature");
    let channel = send!(app, post_json_with("/api/channels", &channel_body, &auth));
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
    let valid = assert_status!(valid, StatusCode::SERVICE_UNAVAILABLE);
    assert!(valid.text().contains("推送队列繁忙"));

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

    // 创建时 body_limit=0 同样表示不覆盖。
    let zero_slug = format!("{suffix}-zero-limit");
    let zero_created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": zero_slug, "name": "无覆盖", "body_limit": 0}),
            &auth
        )
    );
    let zero_created = assert_status!(zero_created, StatusCode::CREATED).json();
    assert!(zero_created["body_limit"].is_null());
    assert_status!(
        send!(
            app,
            delete_with(&format!("/api/admin/custom-plugins/{zero_slug}"), &auth)
        ),
        StatusCode::OK
    );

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
        StatusCode::BAD_REQUEST
    );
}

#[actix_web::test]
async fn custom_plugin_token_only_channel_lifecycle() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, admin_token) = make_admin(&fixture, "tokenonlyadmin").await;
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

    let qq_account = create_qq_account_row(
        &fixture,
        admin.id,
        "Token-only QQ 账号",
        &format!("tokenonly-qq-{}", fixture.prefix),
        "tokenonly-secret",
    )
    .await;
    let group_openid = format!("tokenonly-group-{}", fixture.prefix);

    // 未传 auth_mode 时自定义插件默认按 token-only 创建。
    let channel_body = single_qq_group_channel_body(&plugin_id, qq_account, &group_openid);
    let channel = send!(app, post_json_with("/api/channels", &channel_body, &auth));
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
    let no_delivery = TestRequest::default()
        .method(Method::POST)
        .uri(&uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token.as_str()))
        .set_payload(serde_json::to_vec(&body).expect("序列化自定义 Webhook 失败"));
    let no_delivery = send!(app, no_delivery);
    let no_delivery = assert_status!(no_delivery, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        no_delivery.text().contains("推送队列繁忙"),
        "token-only 请求缺少投递 ID 时也应通过鉴权并进入投递"
    );

    let request = TestRequest::default()
        .method(Method::POST)
        .uri(&uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token.as_str()))
        .insert_header((custom::NONCE_HEADER, "nonce-token-only-0123456789abcdef"))
        .set_payload(serde_json::to_vec(&body).expect("序列化自定义 Webhook 失败"));
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        reply.text().contains("推送队列繁忙"),
        "token-only 请求应通过鉴权并进入投递"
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

    // 未传 auth_mode 但提交非空 secret 时按签名模式创建。
    let mut secret_body = channel_body.clone();
    let plain_secret = "custom-inferred-secret-0123456789";
    secret_body["secret"] = json!(plain_secret);
    let inferred = send!(app, post_json_with("/api/channels", &secret_body, &auth));
    let inferred = assert_status!(inferred, StatusCode::CREATED).json();
    assert_eq!(inferred["auth_mode"], json!("signature"));
    assert_eq!(inferred["secret"], json!(plain_secret));

    let mut github_body = single_qq_group_channel_body("github", qq_account, &group_openid);
    github_body["auth_mode"] = json!("token");
    let github = send!(app, post_json_with("/api/channels", &github_body, &auth));
    assert_status!(github, StatusCode::UNPROCESSABLE_ENTITY);

    let mut invalid_body = single_qq_group_channel_body(&plugin_id, qq_account, &group_openid);
    invalid_body["auth_mode"] = json!("invalid");
    let invalid = send!(app, post_json_with("/api/channels", &invalid_body, &auth));
    assert_status!(invalid, StatusCode::UNPROCESSABLE_ENTITY);
}

// ------------------------------------------------------------------------- 用户

#[actix_web::test]
async fn users_list_and_patch() {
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

    // 提交与自身相同的角色/状态同样视为尝试修改，返回 400。
    let self_same_role = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"role": ROLE_ADMIN}),
            &auth
        )
    );
    let self_same_role = assert_status!(self_same_role, StatusCode::BAD_REQUEST);
    assert_eq!(self_same_role.detail(), "不能修改自己的角色");
    let self_same_status = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"status": STATUS_ACTIVE}),
            &auth
        )
    );
    let self_same_status = assert_status!(self_same_status, StatusCode::BAD_REQUEST);
    assert_eq!(self_same_status.detail(), "不能修改自己的账号状态");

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
    let blocked = send!(app, get_with("/api/channels", &cookies(&target_token)));
    let blocked = assert_status!(blocked, StatusCode::FORBIDDEN);
    assert_eq!(blocked.detail(), "账号已停用");
}

#[actix_web::test]
async fn users_list_pagination_and_legacy_array_contract() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "userpages").await;
    let auth = cookies(&admin_token);
    for label in ["userpages-a", "userpages-b", "userpages-c"] {
        make_account(&fixture, label, None, ROLE_USER, STATUS_ACTIVE).await;
    }

    let legacy = send!(app, get_with("/api/admin/users", &auth));
    let legacy = assert_status!(legacy, StatusCode::OK).json();
    assert!(legacy.is_array(), "无参用户列表必须保持数组兼容");

    let total: i64 = sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM users")
        .fetch_one(&fixture.pool)
        .await
        .expect("统计用户失败");
    let expected_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM users ORDER BY id LIMIT ? OFFSET ?")
            .bind(2_i64)
            .bind(2_i64)
            .fetch_all(&fixture.pool)
            .await
            .expect("查询第二页用户失败");
    assert_eq!(expected_ids.len(), 2, "测试夹具至少需要 4 个账号");

    let page = send!(app, get_with("/api/admin/users?page=2&page_size=2", &auth));
    let page = assert_status!(page, StatusCode::OK).json();
    assert_eq!(page["total"], json!(total));
    assert_eq!(page["page"], json!(2));
    assert_eq!(page["page_size"], json!(2));
    let ids: Vec<i64> = page["items"]
        .as_array()
        .expect("分页 items 必须是数组")
        .iter()
        .map(|row| row["id"].as_i64().expect("用户 id 必须是整数"))
        .collect();
    assert_eq!(ids, expected_ids);

    let clamped = send!(
        app,
        get_with("/api/admin/users?page=1&page_size=1000", &auth)
    );
    let clamped = assert_status!(clamped, StatusCode::OK).json();
    assert_eq!(clamped["page_size"], json!(200));

    let defaults = send!(app, get_with("/api/admin/users?page=0&page_size=0", &auth));
    let defaults = assert_status!(defaults, StatusCode::OK).json();
    assert_eq!(defaults["page"], json!(1));
    assert_eq!(defaults["page_size"], json!(20));

    let capped = send!(
        app,
        get_with("/api/admin/users?page=10001&page_size=20", &auth)
    );
    let capped = assert_status!(capped, StatusCode::OK).json();
    assert_eq!(capped["page"], json!(10000));

    for uri in [
        "/api/admin/users?page=abc",
        "/api/admin/users?page_size=1.5",
        "/api/admin/users?page=99999999999999999999999",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains("必须为整数"),
            "{uri}：{}",
            reply.detail()
        );
    }
}

#[actix_web::test]
async fn admin_role_and_privilege_boundaries() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, _owner_token) = make_owner(&fixture, "bound-owner").await;
    let (admin, admin_token) = make_admin(&fixture, "bound-admin").await;
    let (other_admin, _other_admin_token) = make_admin(&fixture, "bound-admin2").await;
    let (normal, _normal_token) = make_user(&fixture, "bound-user").await;
    let auth = cookies(&admin_token);

    // 管理员可访问全部管理员/所有者共用接口（GET 不要求 step-up）。
    for uri in [
        "/api/admin/users",
        "/api/admin/plugins",
        "/api/admin/custom-plugins",
        "/api/admin/audit",
        "/api/admin/invites",
        "/api/admin/alerts",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        assert_status!(reply, StatusCode::OK);
    }

    // 管理员可修改普通用户的名称与状态。
    let renamed = format!("{}-renamed", fixture.prefix);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", normal.id),
            &json!({"name": renamed}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", normal.id),
            &json!({"status": STATUS_DISABLED}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", normal.id),
            &json!({"status": STATUS_ACTIVE}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);

    // 管理员提交角色字段（即使值相同）一律 403；role=owner 为 400。
    for role in [ROLE_USER, ROLE_ADMIN] {
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/admin/users/{}", normal.id),
                &json!({"role": role}),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅所有者可任免管理员");
    }
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", normal.id),
            &json!({"role": ROLE_OWNER}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "所有者只能通过转让产生");

    // 管理员不能修改其他管理员或所有者的名称、状态或角色。
    for target in [&other_admin, &owner] {
        for body in [
            json!({"status": STATUS_DISABLED}),
            json!({"name": format!("blocked-{}", fixture.prefix)}),
        ] {
            let reply = send!(
                app,
                patch_json_with(&format!("/api/admin/users/{}", target.id), &body, &auth)
            );
            let reply = assert_status!(reply, StatusCode::FORBIDDEN);
            assert_eq!(reply.detail(), "仅所有者可修改管理员账号");
        }
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/admin/users/{}", target.id),
                &json!({"role": ROLE_USER}),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅所有者可任免管理员");
    }

    // 管理员可修改自己的名称，但不能修改自己的角色/状态。
    let self_name = format!("{}-self", fixture.prefix);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"name": self_name}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"role": ROLE_ADMIN}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "不能修改自己的角色");
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"status": STATUS_ACTIVE}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "不能修改自己的账号状态");

    // 管理员访问所有者专属接口一律 403「仅所有者可操作」。
    for uri in ["/api/admin/settings", "/api/admin/oauth-providers"] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅所有者可操作", "{uri}");
    }
    let reply = send!(
        app,
        patch_json_with("/api/admin/settings", &json!({"qq_qps": 10}), &auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可操作");
    let reply = send!(
        app,
        post_json_with("/api/admin/oauth-providers", &json!({}), &auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可操作");
    let reply = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": other_admin.id}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可操作");

    // 管理员仍可执行共用写操作。
    let created = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &auth)
    );
    assert_status!(created, StatusCode::CREATED);
}

#[actix_web::test]
async fn owner_manages_users_and_protects_self() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_owner(&fixture, "manage-owner").await;
    let (admin, _admin_token) = make_admin(&fixture, "manage-admin").await;
    let (target, _target_token) = make_user(&fixture, "manage-user").await;
    let auth = cookies(&owner_token);

    // 所有者可修改管理员的角色、状态与名称。
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", admin.id),
            &json!({"name": format!("{}-admin-renamed", fixture.prefix)}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);
    for status in [STATUS_DISABLED, STATUS_ACTIVE] {
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/admin/users/{}", admin.id),
                &json!({"status": status}),
                &auth
            )
        );
        assert_status!(reply, StatusCode::OK);
    }
    for role in [ROLE_USER, ROLE_ADMIN] {
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/admin/users/{}", admin.id),
                &json!({"role": role}),
                &auth
            )
        );
        assert_status!(reply, StatusCode::OK);
    }

    // 所有者可修改普通用户的角色、状态与名称。
    for role in [ROLE_ADMIN, ROLE_USER] {
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/admin/users/{}", target.id),
                &json!({"role": role}),
                &auth
            )
        );
        assert_status!(reply, StatusCode::OK);
    }

    // 非法取值与直接授予所有者。
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"role": "root"}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "角色非法");
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"status": "gone"}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "状态非法");
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"role": ROLE_OWNER}),
            &auth
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "所有者只能通过转让产生");
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"name": format!("{}-renamed", fixture.prefix)}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);

    // 所有者不能通过编辑接口修改自己的角色/状态，包括提交相同值。
    for body in [
        json!({"role": ROLE_OWNER}),
        json!({"role": ROLE_ADMIN}),
        json!({"role": "root"}),
    ] {
        let reply = send!(
            app,
            patch_json_with(&format!("/api/admin/users/{}", owner.id), &body, &auth)
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), "不能修改自己的角色");
    }
    for body in [
        json!({"status": STATUS_ACTIVE}),
        json!({"status": STATUS_DISABLED}),
    ] {
        let reply = send!(
            app,
            patch_json_with(&format!("/api/admin/users/{}", owner.id), &body, &auth)
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), "不能修改自己的账号状态");
    }
    let self_name = format!("{}-owner-self", fixture.prefix);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", owner.id),
            &json!({"name": self_name}),
            &auth
        )
    );
    assert_status!(reply, StatusCode::OK);

    let stored = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .expect("查询所有者失败")
        .expect("所有者丢失");
    assert_eq!(stored.role, ROLE_OWNER);
    assert_eq!(stored.status, STATUS_ACTIVE);
    assert_eq!(stored.name, self_name);
}

#[actix_web::test]
async fn owner_transfer_success_and_immediate_role_switch() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_owner(&fixture, "transfer-owner").await;
    let (admin, admin_token) = make_admin(&fixture, "transfer-admin").await;
    let (other_admin, other_admin_token) = make_admin(&fixture, "transfer-admin2").await;
    let (normal, normal_token) = make_user(&fixture, "transfer-user").await;
    let disabled_admin = make_account(
        &fixture,
        "transfer-disabled",
        Some(PASSWORD),
        ROLE_ADMIN,
        STATUS_DISABLED,
    )
    .await;
    let owner_auth = cookies(&owner_token);

    // 非所有者调用：管理员与普通用户均 403「仅所有者可操作」。
    for token in [&other_admin_token, &normal_token] {
        let reply = send!(
            app,
            post_json_with(
                "/api/admin/owner/transfer",
                &json!({"user_id": admin.id}),
                &cookies(token)
            )
        );
        let reply = assert_status!(reply, StatusCode::FORBIDDEN);
        assert_eq!(reply.detail(), "仅所有者可操作");
    }

    // 目标不存在 404；普通用户、停用管理员与所有者自己均 400。
    let reply = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": 999_999_999_i64}),
            &owner_auth
        )
    );
    let reply = assert_status!(reply, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "用户不存在");
    for target_id in [normal.id, disabled_admin.id, owner.id] {
        let reply = send!(
            app,
            post_json_with(
                "/api/admin/owner/transfer",
                &json!({"user_id": target_id}),
                &owner_auth
            )
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), "所有权只能转让给启用的管理员");
    }
    let unchanged_owner = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged_owner.role, ROLE_OWNER);
    let unchanged_target = queries::users::find_by_id(&fixture.pool, admin.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged_target.role, ROLE_ADMIN);

    // 转让给活跃管理员成功。
    let reply = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": admin.id}),
            &owner_auth
        )
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json()["ok"], json!(true));
    assert_eq!(reply.json()["id"], json!(admin.id));

    let old_owner = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_owner.role, ROLE_ADMIN);
    assert_eq!(old_owner.status, STATUS_ACTIVE);
    let new_owner = queries::users::find_by_id(&fixture.pool, admin.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(new_owner.role, ROLE_OWNER);
    assert_eq!(new_owner.status, STATUS_ACTIVE);
    let owner_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM users WHERE role = 'owner'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(owner_count, 1);
    let other_still_admin = queries::users::find_by_id(&fixture.pool, other_admin.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other_still_admin.role, ROLE_ADMIN);

    // 角色下一请求立即生效：原所有者降为管理员，新所有者获得专属权限。
    let old_auth = cookies(&owner_token);
    let reply = send!(app, get_with("/api/admin/settings", &old_auth));
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可操作");
    let reply = send!(app, get_with("/api/admin/users", &old_auth));
    assert_status!(reply, StatusCode::OK);
    let reply = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", normal.id),
            &json!({"role": ROLE_ADMIN}),
            &old_auth
        )
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可任免管理员");

    let new_auth = cookies(&admin_token);
    let reply = send!(app, get_with("/api/admin/settings", &new_auth));
    assert_status!(reply, StatusCode::OK);
    let reply = send!(app, get_with("/api/admin/oauth-providers", &new_auth));
    assert_status!(reply, StatusCode::OK);

    // 审计记录包含双方账号 ID。
    let (actor_user_id, target_id, detail): (Option<i64>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT actor_user_id, target_id, CAST(detail AS CHAR) FROM admin_audit_logs \
             WHERE action = 'owner.transfer' AND target_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(admin.id.to_string())
        .fetch_one(&fixture.pool)
        .await
        .expect("缺少 owner.transfer 审计记录");
    assert_eq!(actor_user_id, Some(owner.id));
    assert_eq!(target_id, Some(admin.id.to_string()));
    let detail = detail.expect("缺少审计详情");
    let parsed: Value = serde_json::from_str(&detail).expect("审计详情不是合法 JSON");
    assert_eq!(parsed["from_user_id"], json!(owner.id));
    assert_eq!(parsed["to_user_id"], json!(admin.id));
}

#[actix_web::test]
async fn owner_transfer_requires_recent_step_up() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_owner(&fixture, "stepup-owner").await;
    let (admin, _admin_token) = make_admin(&fixture, "stepup-admin").await;
    let auth = cookies(&owner_token);

    sqlx::query("UPDATE sessions SET verified_at = ? WHERE token_hash = ?")
        .bind(Utc::now().naive_utc() - ChronoDuration::minutes(11))
        .bind(sessions::hash_token(&owner_token))
        .execute(&fixture.pool)
        .await
        .expect("过期 step-up 失败");
    let stale = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": admin.id}),
            &auth
        )
    );
    let stale = assert_status!(stale, StatusCode::FORBIDDEN);
    assert_eq!(stale.detail(), "请重新验证身份后再操作");
    let unchanged = queries::users::find_by_id(&fixture.pool, admin.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.role, ROLE_ADMIN);

    let verified = send!(
        app,
        post_json_with("/api/auth/me/verify", &json!({"password": PASSWORD}), &auth)
    );
    assert_status!(verified, StatusCode::OK);
    let fresh = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": admin.id}),
            &auth
        )
    );
    assert_status!(fresh, StatusCode::OK);
    let new_owner = queries::users::find_by_id(&fixture.pool, admin.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(new_owner.role, ROLE_OWNER);
    let old_owner = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_owner.role, ROLE_ADMIN);
}

// ----------------------------------------------------------------------- 删除用户

#[actix_web::test]
async fn delete_user_permissions_protections_and_audit() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_owner(&fixture, "del-owner").await;
    let (admin, admin_token) = make_admin(&fixture, "del-admin").await;
    let (other_admin, _) = make_admin(&fixture, "del-admin2").await;
    let (_user, user_token) = make_user(&fixture, "del-user").await;
    let target = make_account(
        &fixture,
        "del-target",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_ACTIVE,
    )
    .await;
    let disabled_target = make_account(
        &fixture,
        "del-disabled",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_DISABLED,
    )
    .await;
    let owner_target = make_account(
        &fixture,
        "del-owner-target",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_ACTIVE,
    )
    .await;
    let owner_auth = cookies(&owner_token);
    let admin_auth = cookies(&admin_token);
    let user_auth = cookies(&user_token);

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &[])
    );
    let reply = assert_status!(reply, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.detail(), "未登录");

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &user_auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅管理员可操作");

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", admin.id), &admin_auth)
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "不能删除自己的账号");

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", owner.id), &owner_auth)
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "不能删除自己的账号");

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", other_admin.id), &admin_auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可删除管理员账号");
    assert!(
        queries::users::find_by_id(&fixture.pool, other_admin.id)
            .await
            .unwrap()
            .is_some()
    );

    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", owner.id), &admin_auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "仅所有者可删除管理员账号");
    assert!(
        queries::users::find_by_id(&fixture.pool, owner.id)
            .await
            .unwrap()
            .is_some()
    );

    let reply = send!(app, delete_with("/api/admin/users/999999999", &admin_auth));
    let reply = assert_status!(reply, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "用户不存在");

    // step-up 过期：返回 403，目标未被删除。
    sqlx::query("UPDATE sessions SET verified_at = ? WHERE token_hash = ?")
        .bind(Utc::now().naive_utc() - ChronoDuration::minutes(11))
        .bind(sessions::hash_token(&admin_token))
        .execute(&fixture.pool)
        .await
        .expect("过期 step-up 失败");
    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &admin_auth)
    );
    let reply = assert_status!(reply, StatusCode::FORBIDDEN);
    assert_eq!(reply.detail(), "请重新验证身份后再操作");
    assert!(
        queries::users::find_by_id(&fixture.pool, target.id)
            .await
            .unwrap()
            .is_some()
    );
    let verified = send!(
        app,
        post_json_with(
            "/api/auth/me/verify",
            &json!({"password": PASSWORD}),
            &admin_auth
        )
    );
    assert_status!(verified, StatusCode::OK);

    // 管理员可删除启用与停用的普通用户。
    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &admin_auth)
    );
    let deleted = assert_status!(deleted, StatusCode::OK);
    assert_eq!(deleted.json(), json!({"ok": true}));
    assert!(
        queries::users::find_by_id(&fixture.pool, target.id)
            .await
            .unwrap()
            .is_none()
    );

    let deleted_disabled = send!(
        app,
        delete_with(
            &format!("/api/admin/users/{}", disabled_target.id),
            &admin_auth
        )
    );
    assert_status!(deleted_disabled, StatusCode::OK);
    assert!(
        queries::users::find_by_id(&fixture.pool, disabled_target.id)
            .await
            .unwrap()
            .is_none()
    );

    let users = send!(app, get_with("/api/admin/users", &admin_auth));
    let users = assert_status!(users, StatusCode::OK).json();
    assert!(
        !users
            .as_array()
            .expect("用户列表必须是数组")
            .iter()
            .any(|row| row["id"] == json!(target.id)),
        "被删除的用户不应再出现在列表中"
    );

    // 提交后的审计快照：记录操作者与被删账号的关键信息。
    let (actor_user_id, target_type, detail): (Option<i64>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT actor_user_id, target_type, CAST(detail AS CHAR) FROM admin_audit_logs \
             WHERE action = 'user.delete' AND target_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(target.id.to_string())
        .fetch_one(&fixture.pool)
        .await
        .expect("缺少 user.delete 审计记录");
    assert_eq!(actor_user_id, Some(admin.id));
    assert_eq!(target_type.as_deref(), Some("user"));
    let detail: Value = serde_json::from_str(&detail.expect("缺少 user.delete 审计详情"))
        .expect("审计详情不是合法 JSON");
    assert_eq!(detail["email"], json!(target.email));
    assert_eq!(detail["name"], json!(target.name));
    assert_eq!(detail["role"], json!(ROLE_USER));
    assert_eq!(detail["status"], json!(STATUS_ACTIVE));

    // 所有者可删除普通用户与其他管理员。
    let reply = send!(
        app,
        delete_with(
            &format!("/api/admin/users/{}", owner_target.id),
            &owner_auth
        )
    );
    assert_status!(reply, StatusCode::OK);
    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", other_admin.id), &owner_auth)
    );
    assert_status!(reply, StatusCode::OK);
    assert!(
        queries::users::find_by_id(&fixture.pool, other_admin.id)
            .await
            .unwrap()
            .is_none()
    );

    // 转让所有权后，新所有者可删除已降为管理员的原所有者。
    let transfer = send!(
        app,
        post_json_with(
            "/api/admin/owner/transfer",
            &json!({"user_id": admin.id}),
            &owner_auth
        )
    );
    assert_status!(transfer, StatusCode::OK);
    let reply = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", owner.id), &admin_auth)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"ok": true}));
    assert!(
        queries::users::find_by_id(&fixture.pool, owner.id)
            .await
            .unwrap()
            .is_none()
    );
}

#[actix_web::test]
async fn delete_user_blocked_until_active_resources_cleared() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin_account, admin_token) = make_admin(&fixture, "block-admin").await;
    let (target, target_token) = make_user(&fixture, "block-target").await;
    let admin_auth = cookies(&admin_token);
    let target_auth = cookies(&target_token);
    let now = Utc::now().naive_utc();

    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'qq', TRUE, ?, ?)",
    )
    .bind(target.id)
    .bind(format!("{}-block-account", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入阻塞投递账号失败")
    .last_insert_id() as i64;
    let recipient_id = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(target.id)
    .bind(format!("{}-block-recipient", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入阻塞接收人失败")
    .last_insert_id() as i64;
    let (channel_id, _) = create_channel_row(
        &fixture,
        target.id,
        "single",
        Some("qq"),
        &[("qq", account_id)],
        &[("qq", recipient_id)],
    )
    .await;
    let delivery_id = create_delivery_row(&fixture, target.id, None, "delivered", 1).await;
    sqlx::query(
        "INSERT INTO admin_audit_logs (actor_user_id, action, target_type, target_id, detail, ip, created_at) \
         VALUES (?, 'auth.login', 'user', ?, NULL, '127.0.0.1', ?)",
    )
    .bind(target.id)
    .bind(target.id.to_string())
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入目标用户审计失败");

    let blocked = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &admin_auth)
    );
    let blocked = assert_status!(blocked, StatusCode::CONFLICT);
    assert_eq!(
        blocked.detail(),
        "该用户名下仍有资源：1 个通道、1 个投递账号、1 个接收人。请先清理或改用停用"
    );
    assert!(
        queries::users::find_by_id(&fixture.pool, target.id)
            .await
            .unwrap()
            .is_some()
    );
    let channel_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM channels WHERE id = ?")
            .bind(channel_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(channel_count, 1);
    let delivery_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(delivery_count, 1);
    let target_audit_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs WHERE actor_user_id = ?",
    )
    .bind(target.id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(target_audit_count, 1);

    // 管理员代为清理全部活跃资源后即可删除，历史投递与审计随删除一并清理。
    for uri in [
        format!("/api/channels/{channel_id}"),
        format!("/api/delivery-accounts/{account_id}"),
        format!("/api/recipients/{recipient_id}"),
    ] {
        let reply = send!(app, delete_with(&uri, &admin_auth));
        assert_status!(reply, StatusCode::OK);
    }
    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &admin_auth)
    );
    let deleted = assert_status!(deleted, StatusCode::OK);
    assert_eq!(deleted.json(), json!({"ok": true}));
    assert!(
        queries::users::find_by_id(&fixture.pool, target.id)
            .await
            .unwrap()
            .is_none()
    );
    let delivery_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(delivery_count, 0);
    let target_audit_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs WHERE actor_user_id = ?",
    )
    .bind(target.id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(target_audit_count, 0);
    let old_session = send!(app, get_with("/api/channels", &target_auth));
    let old_session = assert_status!(old_session, StatusCode::UNAUTHORIZED);
    assert_eq!(old_session.detail(), "未登录");
}

#[actix_web::test]
async fn delete_user_purges_history_jobs_and_metadata_references() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (owner, owner_token) = make_owner(&fixture, "purge-owner").await;
    let (target, target_token) = make_admin(&fixture, "purge-target").await;
    let (survivor, _survivor_token) = make_user(&fixture, "purge-survivor").await;
    let owner_auth = cookies(&owner_token);
    let target_auth = cookies(&target_token);
    let now = Utc::now().naive_utc();

    // 夹具库默认没有 apalis 的 jobs 表；先验证无 jobs 表时删除仍可完成。
    sqlx::raw_sql("DROP TABLE IF EXISTS jobs")
        .execute(&fixture.pool)
        .await
        .expect("移除旧 jobs 表失败");

    // 目标管理员创建邀请码与自定义插件，并留有一条由其他操作者发起的更新审计。
    let invite = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &target_auth)
    );
    let invite = assert_status!(invite, StatusCode::CREATED).json();
    let invite_id = invite["id"].as_i64().expect("邀请码响应缺少 id");
    let slug = format!("{}-purge", fixture.prefix);
    let plugin = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": slug, "name": "待删除插件"}),
            &target_auth
        )
    );
    assert_status!(plugin, StatusCode::CREATED);
    let renamed = format!("{}-renamed", target.name);
    let patch = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"name": renamed}),
            &owner_auth
        )
    );
    assert_status!(patch, StatusCode::OK);
    sqlx::query(
        "INSERT INTO admin_audit_logs (actor_user_id, action, target_type, target_id, detail, ip, created_at) \
         VALUES (?, 'auth.login', 'user', ?, NULL, '127.0.0.1', ?)",
    )
    .bind(target.id)
    .bind(target.id.to_string())
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入目标用户审计失败");

    let delivery_id = create_delivery_row(&fixture, target.id, None, "delivered", 1).await;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          target_count, pending_targets, created_at, updated_at) \
         VALUES (?, ?, 'qq', NULL, 'primary', 'succeeded', 1, 0, ?, ?)",
    )
    .bind(delivery_id)
    .bind(target.id)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入目标 leg 失败")
    .last_insert_id() as i64;
    let target_row_id = create_target_row(
        &fixture,
        delivery_id,
        leg_id,
        "delivered",
        &format!("purge-target-{}", fixture.prefix),
    )
    .await;
    for (label, linked) in [("linked", Some(delivery_id)), ("pure", None)] {
        sqlx::query(
            "INSERT INTO delivery_notices \
             (owner_user_id, delivery_id, notice_type, dedupe_key, status, title, created_at, updated_at) \
             VALUES (?, ?, 'keepalive', ?, 'sent', '待删除提醒', ?, ?)",
        )
        .bind(target.id)
        .bind(linked)
        .bind(format!("{label}-{}", fixture.prefix))
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("插入目标 notice 失败");
    }
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, \
          original_created_at, expires_at, created_at, updated_at) \
         VALUES (?, ?, ?, '待补发正文', ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(target_row_id)
    .bind(now)
    .bind(now + ChronoDuration::days(1))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入待补发记录失败");

    let survivor_delivery = create_delivery_row(&fixture, survivor.id, None, "delivered", 1).await;
    let survivor_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          target_count, pending_targets, created_at, updated_at) \
         VALUES (?, ?, 'qq', NULL, 'primary', 'succeeded', 1, 0, ?, ?)",
    )
    .bind(survivor_delivery)
    .bind(survivor.id)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入保留 leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_notices \
         (owner_user_id, delivery_id, notice_type, dedupe_key, status, title, created_at, updated_at) \
         VALUES (?, ?, 'keepalive', ?, 'sent', '保留提醒', ?, ?)",
    )
    .bind(survivor.id)
    .bind(survivor_delivery)
    .bind(format!("survivor-{}", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入保留 notice 失败");

    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &owner_auth)
    );
    let deleted = assert_status!(deleted, StatusCode::OK);
    assert_eq!(deleted.json(), json!({"ok": true}));
    assert!(
        queries::users::find_by_id(&fixture.pool, target.id)
            .await
            .unwrap()
            .is_none()
    );

    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "目标用户的投递应被删除");
    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs WHERE id = ?")
            .bind(leg_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "目标用户的 leg 应被删除");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_row_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "目标用户的 target 应被删除");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices WHERE owner_user_id = ?",
    )
    .bind(target.id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "目标用户的提醒（含纯提醒）应被删除");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox WHERE delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "目标用户的待补发记录应被删除");

    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE id = ?")
            .bind(survivor_delivery)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "其他用户的投递必须保留");
    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs WHERE id = ?")
            .bind(survivor_leg)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "其他用户的 leg 必须保留");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices WHERE owner_user_id = ?",
    )
    .bind(survivor.id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1, "其他用户的提醒必须保留");

    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs WHERE actor_user_id = ?",
    )
    .bind(target.id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 0, "被删用户作为操作者的审计应删除");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
         WHERE action = 'user.update' AND actor_user_id = ? AND target_id = ?",
    )
    .bind(owner.id)
    .bind(target.id.to_string())
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1, "其他操作者对目标用户的审计必须保留");
    let (actor_user_id, detail): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT actor_user_id, CAST(detail AS CHAR) FROM admin_audit_logs \
         WHERE action = 'user.delete' AND target_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(target.id.to_string())
    .fetch_one(&fixture.pool)
    .await
    .expect("缺少 user.delete 审计记录");
    assert_eq!(actor_user_id, Some(owner.id));
    let detail: Value = serde_json::from_str(&detail.expect("缺少 user.delete 审计详情"))
        .expect("审计详情不是合法 JSON");
    assert_eq!(detail["name"], json!(renamed));
    assert_eq!(detail["role"], json!(ROLE_ADMIN));

    let created_by: Option<i64> =
        sqlx::query_scalar("SELECT created_by FROM invite_codes WHERE id = ?")
            .bind(invite_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询邀请码创建者失败");
    assert_eq!(created_by, None, "邀请码应保留并置空创建者");
    let invites = send!(app, get_with("/api/admin/invites", &owner_auth));
    let invites = assert_status!(invites, StatusCode::OK).json();
    assert!(
        invites
            .as_array()
            .expect("邀请码列表必须是数组")
            .iter()
            .any(|row| row["id"] == json!(invite_id)),
        "邀请码仍应可管理"
    );
    let revoke = send!(
        app,
        delete_with(&format!("/api/admin/invites/{invite_id}"), &owner_auth)
    );
    assert_status!(revoke, StatusCode::OK);

    let plugin_owner: Option<i64> =
        sqlx::query_scalar("SELECT created_by FROM custom_plugins WHERE slug = ?")
            .bind(&slug)
            .fetch_optional(&fixture.pool)
            .await
            .expect("查询自定义插件创建者失败");
    assert_eq!(
        plugin_owner,
        Some(owner.id),
        "自定义插件应改归执行删除的操作者"
    );

    // 存在 apalis jobs 表时：清理目标用户非运行中队列任务，保留 Running 与他人任务。
    // 测试库可能留有 apalis 迁移记录而 jobs 表已被移除，需先清记录让其重新建表。
    sqlx::raw_sql("DROP TABLE IF EXISTS _sqlx_migrations")
        .execute(&fixture.pool)
        .await
        .expect("移除旧 apalis 迁移记录失败");
    sqlx::raw_sql("DROP TABLE IF EXISTS workers")
        .execute(&fixture.pool)
        .await
        .expect("移除旧 workers 表失败");
    apalis_mysql::MySqlStorage::<()>::setup(&fixture.pool)
        .await
        .expect("初始化 jobs 表失败");
    let (jobs_target, _jobs_target_token) = make_user(&fixture, "purge-jobs-target").await;
    let jobs_delivery = create_delivery_row(&fixture, jobs_target.id, None, "delivered", 0).await;
    let statuses = ["Pending", "Queued", "Done", "Failed", "Killed", "Running"];
    let mut target_job_ids = Vec::new();
    for (index, status) in statuses.iter().enumerate() {
        let job_id = format!("purge-{}-{index}", &fixture.prefix[..16]);
        let job_type = if index == 0 { "push" } else { "push-4-1" };
        let payload = serde_json::to_vec(&json!({
            "delivery_id": jobs_delivery,
            "job_version": 1,
        }))
        .expect("序列化 jobs 负载失败");
        sqlx::query(
            "INSERT INTO jobs \
             (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
             VALUES (?, ?, ?, ?, 0, 1, NOW(), ?)",
        )
        .bind(&payload)
        .bind(&job_id)
        .bind(job_type)
        .bind(*status)
        .bind(&job_id)
        .execute(&fixture.pool)
        .await
        .expect("插入待删除 jobs 行失败");
        target_job_ids.push(job_id);
    }
    let survivor_job_id = format!("purge-s-{}", &fixture.prefix[..16]);
    let survivor_payload = serde_json::to_vec(&json!({
        "delivery_id": survivor_delivery,
        "job_version": 1,
    }))
    .expect("序列化保留 jobs 负载失败");
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (?, ?, 'push', 'Pending', 0, 1, NOW(), ?)",
    )
    .bind(&survivor_payload)
    .bind(&survivor_job_id)
    .bind(&survivor_job_id)
    .execute(&fixture.pool)
    .await
    .expect("插入保留 jobs 行失败");

    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", jobs_target.id), &owner_auth)
    );
    assert_status!(deleted, StatusCode::OK);
    assert!(
        queries::users::find_by_id(&fixture.pool, jobs_target.id)
            .await
            .unwrap()
            .is_none()
    );

    let remaining: Vec<(String, String)> =
        sqlx::query_as("SELECT id, status FROM jobs WHERE job_type LIKE 'push%' ORDER BY id")
            .fetch_all(&fixture.pool)
            .await
            .expect("查询清理后的 jobs 失败");
    assert_eq!(
        remaining,
        vec![
            (target_job_ids[5].clone(), "Running".to_string()),
            (survivor_job_id, "Pending".to_string()),
        ],
        "只应清理目标投递的非运行中任务"
    );
    for job_id in [
        &target_job_ids[5],
        &format!("purge-s-{}", &fixture.prefix[..16]),
    ] {
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(job_id)
            .execute(&fixture.pool)
            .await
            .expect("清理测试 jobs 行失败");
    }
    // 保留已恢复的 jobs 表与 apalis 迁移记录，供后续 readyz/worker 用例复用。
}

#[actix_web::test]
async fn delete_user_clears_credentials_and_frees_email_for_registration() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_owner, owner_token) = make_owner(&fixture, "cred-owner").await;
    let (target, target_token) = make_user(&fixture, "cred-target").await;
    let (survivor, _survivor_token) = make_user(&fixture, "cred-survivor").await;
    let owner_auth = cookies(&owner_token);
    let target_auth = cookies(&target_token);
    let now = Utc::now().naive_utc();

    let survivor_account = sqlx::query(
        "INSERT INTO delivery_accounts (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'qq', TRUE, ?, ?)",
    )
    .bind(survivor.id)
    .bind(format!("{}-surv-account", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入保留投递账号失败")
    .last_insert_id() as i64;
    let survivor_recipient = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(survivor.id)
    .bind(format!("{}-surv-recipient", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入保留接收人失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO auth_identities (user_id, provider, provider_user_id, provider_login, created_at) \
         VALUES (?, 'github', ?, 'cred-target', ?)",
    )
    .bind(target.id)
    .bind(format!("gh-{}", fixture.prefix))
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入 OAuth 身份失败");
    let credential_id = format!("cred-{}", fixture.prefix).into_bytes();
    let public_key = b"public-key".to_vec();
    sqlx::query(
        "INSERT INTO webauthn_credentials \
         (user_id, credential_id, public_key, label, created_at) \
         VALUES (?, ?, ?, '删除测试', ?)",
    )
    .bind(target.id)
    .bind(&credential_id)
    .bind(&public_key)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入通行密钥失败");
    sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, qrcode, status, refresh_count, created_at, updated_at, expires_at) \
         VALUES (?, ?, 'pending', 0, ?, ?, ?)",
    )
    .bind(target.id)
    .bind(format!("{}-qrcode", fixture.prefix))
    .bind(now)
    .bind(now)
    .bind(now + ChronoDuration::hours(1))
    .execute(&fixture.pool)
    .await
    .expect("插入微信登录会话失败");
    sqlx::query(
        "INSERT INTO recipient_bind_sessions \
         (code_hash, created_by, recipient_id, delivery_account_id, provider, status, \
          attempts, created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, ?, 'qq', 'pending', 0, ?, ?, ?)",
    )
    .bind(format!("bind-{}", fixture.prefix))
    .bind(target.id)
    .bind(survivor_recipient)
    .bind(survivor_account)
    .bind(now)
    .bind(now)
    .bind(now + ChronoDuration::hours(1))
    .execute(&fixture.pool)
    .await
    .expect("插入绑定会话失败");

    let deleted = send!(
        app,
        delete_with(&format!("/api/admin/users/{}", target.id), &owner_auth)
    );
    assert_status!(deleted, StatusCode::OK);

    let old_session = send!(app, get_with("/api/channels", &target_auth));
    let old_session = assert_status!(old_session, StatusCode::UNAUTHORIZED);
    assert_eq!(old_session.detail(), "未登录");

    for (label, sql) in [
        (
            "sessions",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM sessions WHERE user_id = ?",
        ),
        (
            "auth_identities",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM auth_identities WHERE user_id = ?",
        ),
        (
            "webauthn_credentials",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM webauthn_credentials WHERE user_id = ?",
        ),
        (
            "wechat_login_sessions",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_login_sessions WHERE owner_user_id = ?",
        ),
        (
            "recipient_bind_sessions",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions WHERE created_by = ?",
        ),
    ] {
        let count: i64 = sqlx::query_scalar(sql)
            .bind(target.id)
            .fetch_one(&fixture.pool)
            .await
            .expect("统计用户凭据与会话失败");
        assert_eq!(count, 0, "{label} 未清理完整");
    }
    let survivor_account_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts WHERE id = ?")
            .bind(survivor_account)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(survivor_account_count, 1, "其他用户的投递账号必须保留");
    let survivor_recipient_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM recipients WHERE id = ?")
            .bind(survivor_recipient)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(survivor_recipient_count, 1, "其他用户的接收人必须保留");

    // 硬删除释放邮箱与用户名，可通过邀请码重新注册。
    let previous_register = system_setting_value(&fixture.pool, "register_enabled").await;
    let enable = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"register_enabled": true}),
            &owner_auth
        )
    );
    assert_status!(enable, StatusCode::OK);
    let invite = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &owner_auth)
    );
    let invite = assert_status!(invite, StatusCode::CREATED).json();
    let code = invite["code"]
        .as_str()
        .expect("邀请码响应缺少 code")
        .to_string();
    let register = send!(
        app,
        post_json_with(
            "/api/auth/register",
            &json!({
                "invite_code": code,
                "email": target.email,
                "password": PASSWORD,
                "name": target.name,
            }),
            &[]
        )
    );
    let register = assert_status!(register, StatusCode::OK);
    let body = register.json();
    assert_eq!(body["email"], json!(target.email));
    assert_eq!(body["name"], json!(target.name));
    assert_eq!(body["role"], json!(ROLE_USER));
    let new_id: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(&target.email)
        .fetch_optional(&fixture.pool)
        .await
        .expect("查询新注册用户失败");
    assert!(
        new_id.is_some_and(|id| id != target.id),
        "重新注册应创建新账号"
    );
    restore_system_setting(
        &fixture.pool,
        "register_enabled",
        previous_register.as_deref(),
    )
    .await;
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

    // 重复撤销：返回 already_revoked，保留原始撤销时间，也不再新增审计。
    let fixed_revoked_at =
        NaiveDateTime::parse_from_str("2025-01-02 03:04:05", "%Y-%m-%d %H:%M:%S").unwrap();
    sqlx::query("UPDATE invite_codes SET revoked_at = ? WHERE id = ?")
        .bind(fixed_revoked_at)
        .bind(invite_id)
        .execute(&fixture.pool)
        .await
        .expect("写入固定撤销时间失败");
    let inviter_id = invite_id.to_string();
    let audit_count_before: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
         WHERE action = 'invite.revoke' AND target_id = ?",
    )
    .bind(&inviter_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("统计邀请码撤销审计失败");
    let again = send!(
        app,
        delete_with(&format!("/api/admin/invites/{invite_id}"), &auth)
    );
    let again = assert_status!(again, StatusCode::OK);
    assert_eq!(again.json(), json!({"ok": true, "already_revoked": true}));
    let stored_revoked_at: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM invite_codes WHERE id = ?")
            .bind(invite_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询撤销时间失败");
    assert_eq!(stored_revoked_at, Some(fixed_revoked_at));
    let audit_count_after: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
         WHERE action = 'invite.revoke' AND target_id = ?",
    )
    .bind(&inviter_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("统计邀请码撤销审计失败");
    assert_eq!(audit_count_after, audit_count_before);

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

#[actix_web::test]
async fn invites_list_orders_same_created_at_by_id_desc() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "invitesort").await;
    let auth = cookies(&admin_token);
    let same_time =
        NaiveDateTime::parse_from_str("2035-01-02 03:04:05", "%Y-%m-%d %H:%M:%S").unwrap();
    let code_a = format!("sort-a-{}", fixture.prefix);
    let code_b = format!("sort-b-{}", fixture.prefix);
    let id_a = sqlx::query(
        "INSERT INTO invite_codes (code, max_uses, used_count, created_at) VALUES (?, 1, 0, ?)",
    )
    .bind(&code_a)
    .bind(same_time)
    .execute(&fixture.pool)
    .await
    .expect("插入排序测试邀请码 A 失败")
    .last_insert_id() as i64;
    let id_b = sqlx::query(
        "INSERT INTO invite_codes (code, max_uses, used_count, created_at) VALUES (?, 1, 0, ?)",
    )
    .bind(&code_b)
    .bind(same_time)
    .execute(&fixture.pool)
    .await
    .expect("插入排序测试邀请码 B 失败")
    .last_insert_id() as i64;
    assert!(id_b > id_a);

    let list = send!(app, get_with("/api/admin/invites", &auth));
    let list = assert_status!(list, StatusCode::OK).json();
    let rows = list.as_array().expect("邀请码列表必须是数组");
    let position = |id: i64| {
        rows.iter()
            .position(|row| row["id"] == json!(id))
            .unwrap_or_else(|| panic!("邀请码列表缺少 {id}"))
    };
    let pos_a = position(id_a);
    let pos_b = position(id_b);
    assert!(pos_b < pos_a, "created_at 相同时 id 更大的邀请码应排在前面");
    assert_eq!(rows[pos_a]["created_at"], rows[pos_b]["created_at"]);

    let total: i64 = sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM invite_codes")
        .fetch_one(&fixture.pool)
        .await
        .expect("统计邀请码失败");
    let page_one = send!(
        app,
        get_with("/api/admin/invites?page=1&page_size=1", &auth)
    );
    let page_one = assert_status!(page_one, StatusCode::OK).json();
    assert_eq!(page_one["total"], json!(total));
    assert_eq!(page_one["page"], json!(1));
    assert_eq!(page_one["page_size"], json!(1));
    let page_one_items = page_one["items"].as_array().expect("分页 items 必须是数组");
    assert_eq!(page_one_items.len(), 1);
    assert_eq!(page_one_items[0]["id"], json!(id_b));

    let page_two = send!(
        app,
        get_with("/api/admin/invites?page=2&page_size=1", &auth)
    );
    let page_two = assert_status!(page_two, StatusCode::OK).json();
    let page_two_items = page_two["items"].as_array().expect("分页 items 必须是数组");
    assert_eq!(page_two_items.len(), 1);
    assert_eq!(page_two_items[0]["id"], json!(id_a));

    let clamped = send!(
        app,
        get_with("/api/admin/invites?page=1&page_size=1000", &auth)
    );
    let clamped = assert_status!(clamped, StatusCode::OK).json();
    assert_eq!(clamped["page_size"], json!(200));

    for uri in [
        "/api/admin/invites?page=abc",
        "/api/admin/invites?page_size=1.5",
    ] {
        let reply = send!(app, get_with(uri, &auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains("必须为整数"),
            "{uri}：{}",
            reply.detail()
        );
    }

    sqlx::query("DELETE FROM invite_codes WHERE id IN (?, ?)")
        .bind(id_a)
        .bind(id_b)
        .execute(&fixture.pool)
        .await
        .expect("清理排序测试邀请码失败");
}

// ------------------------------------------------------------------ OAuth 提供方

#[actix_web::test]
async fn oauth_provider_crud_and_secret_masking() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "oauthadmin").await;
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
    let (_admin, admin_token) = make_owner(&fixture, "ghadmin").await;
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
    let (_admin, admin_token) = make_owner(&fixture, "setadmin").await;
    let auth = cookies(&admin_token);

    let payload = send!(app, get_with("/api/admin/settings", &auth));
    let payload = assert_status!(payload, StatusCode::OK).json();
    let groups = payload["groups"].as_array().expect("设置响应缺少 groups");
    let group_names: Vec<&str> = groups
        .iter()
        .map(|group| group["name"].as_str().expect("分组缺少 name"))
        .collect();
    assert_eq!(
        group_names,
        vec![
            GROUP_SITE,
            GROUP_NETWORK,
            GROUP_ACCOUNT,
            GROUP_MAIL,
            GROUP_QQ,
            GROUP_WECHAT,
            GROUP_QUEUE,
            GROUP_RETENTION
        ]
    );
    let items: Vec<&Value> = groups
        .iter()
        .flat_map(|group| group["items"].as_array().expect("分组缺少 items"))
        .collect();
    assert_eq!(items.len(), 50);
    let expected_keys: std::collections::BTreeSet<&str> =
        CATALOG.iter().map(|item| item.key).collect();
    let actual_keys: std::collections::BTreeSet<&str> = items
        .iter()
        .map(|item| item["key"].as_str().expect("设置项缺少 key"))
        .collect();
    assert_eq!(actual_keys, expected_keys);
    assert_eq!(actual_keys.len(), 50);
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
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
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
    let loaded = runtime
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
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
async fn settings_readonly_load_never_imports_env_or_writes_db() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;

    sqlx::query("DELETE FROM system_settings WHERE `key` = 'public_base_url'")
        .execute(&fixture.pool)
        .await
        .expect("清理旧设置失败");
    // 持 TEST_LOCK 串行执行，避免与其它环境变量用例并发。
    unsafe {
        std::env::set_var(
            "PUBLIC_BASE_URL",
            "https://readonly-should-not-import.example",
        );
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime
        .load_readonly(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
    unsafe {
        std::env::remove_var("PUBLIC_BASE_URL");
    }
    loaded.expect("只读加载设置失败");

    assert_ne!(
        runtime.public_base_url(),
        "https://readonly-should-not-import.example"
    );
    assert_ne!(runtime.source_of("public_base_url").as_str(), "environment");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE `key` = 'public_base_url'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "worker 只读加载不得导入环境默认值写库");
}

#[actix_web::test]
async fn worker_settings_refresh_loads_db_without_importing_env() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let snapshot = snapshot_settings(
        &fixture.pool,
        &[
            "public_base_url",
            "retention_audit_days",
            "retention_interval_hours",
        ],
    )
    .await;
    let now = Utc::now().naive_utc();
    for (key, value) in [
        ("public_base_url", "https://db-worker-refresh.example"),
        ("retention_audit_days", "90"),
    ] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入数据库设置失败");
    }
    // 持 TEST_LOCK 串行执行，避免与其他环境变量用例并发。
    unsafe {
        std::env::set_var(
            "PUBLIC_BASE_URL",
            "https://env-worker-refresh-should-not-import.example",
        );
        std::env::set_var("RETENTION_INTERVAL_HOURS", "3");
    }
    let refreshed = qbotmessager::worker::refresh_runtime_settings(apalis::prelude::Data(
        fixture.state.clone(),
    ))
    .await;
    unsafe {
        std::env::remove_var("PUBLIC_BASE_URL");
        std::env::remove_var("RETENTION_INTERVAL_HOURS");
    }
    refreshed.expect("worker 刷新运行期设置失败");

    {
        let runtime = fixture.state.settings();
        assert_eq!(
            runtime.public_base_url(),
            "https://db-worker-refresh.example"
        );
        assert_eq!(runtime.source_of("public_base_url").as_str(), "database");
        assert_eq!(runtime.retention_policy().audit_days, 90);
        assert_eq!(
            runtime.source_of("retention_audit_days").as_str(),
            "database"
        );
        assert_eq!(runtime.retention_policy().interval_hours, 24);
        assert_eq!(
            runtime.source_of("retention_interval_hours").as_str(),
            "default",
            "worker 只读重载不得导入迁入环境变量"
        );
    }
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM system_settings WHERE `key` = 'public_base_url'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1, "worker 刷新设置不得导入环境变量写库");
    let stored: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'public_base_url'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored, "https://db-worker-refresh.example");
    assert_eq!(
        system_setting_value(&fixture.pool, "retention_interval_hours").await,
        None,
        "worker 不得导入 RETENTION_INTERVAL_HOURS"
    );

    restore_settings(&fixture.pool, &snapshot).await;
}

#[actix_web::test]
async fn settings_invalid_values_are_rejected() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setbad").await;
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

/// 保存并清理一组设置行，供测试结束后恢复数据库全局状态。
async fn snapshot_settings(
    pool: &MySqlPool,
    keys: &[&'static str],
) -> Vec<(&'static str, Option<String>)> {
    let mut snapshot = Vec::with_capacity(keys.len());
    for &key in keys {
        snapshot.push((key, system_setting_value(pool, key).await));
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(pool)
            .await
            .expect("清理系统设置失败");
    }
    snapshot
}

async fn restore_settings(pool: &MySqlPool, snapshot: &[(&'static str, Option<String>)]) {
    for (key, value) in snapshot {
        restore_system_setting(pool, key, value.as_deref()).await;
    }
}

#[actix_web::test]
async fn settings_env_import_migrated_keys_and_db_precedence() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let migrated_keys = [
        "app_name",
        "cookie_name",
        "trust_proxy",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "retention_sessions_days",
        "retention_email_codes_days",
        "retention_email_guards_days",
        "retention_audit_days",
        "retention_push_logs_days",
        "retention_push_preview_days",
        "retention_delivery_notice_days",
        "retention_system_alert_days",
        "retention_wechat_pending_days",
        "retention_interval_hours",
    ];
    let snapshot = snapshot_settings(&fixture.pool, &migrated_keys).await;

    let envs = [
        ("APP_NAME", "  我的推送台  "),
        ("COOKIE_NAME", "qbot_sid"),
        ("TRUST_PROXY", "false"),
        ("TRUSTED_PROXIES", " 127.0.0.1 , 10.0.0.0/8 "),
        ("PUSH_QUEUE_MAX", "50"),
        ("PUSH_QUEUE_MAX_PER_USER", "5"),
        ("RETENTION_AUDIT_DAYS", "90"),
        ("RETENTION_INTERVAL_HOURS", "8"),
        ("RETENTION_SESSIONS_DAYS", "45"),
        ("RETENTION_EMAIL_CODES_DAYS", "7"),
        // 环境变量专属项即便存在也不得进入 system_settings。
        ("QQ_ALLOWED_HOSTS", "api.bot.qq.com"),
        ("DB_POOL_SIZE", "12"),
    ];
    for (key, value) in envs {
        unsafe {
            std::env::set_var(key, value);
        }
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
    for (key, _) in envs {
        unsafe {
            std::env::remove_var(key);
        }
    }
    loaded.expect("环境变量导入迁入设置失败");

    assert_eq!(runtime.app_name(), "我的推送台");
    assert_eq!(runtime.cookie_name(), "qbot_sid");
    assert!(!runtime.trust_proxy());
    assert_eq!(runtime.trusted_proxies(), "127.0.0.1,10.0.0.0/8");
    assert!(
        runtime.trusted_proxy_cidrs().is_empty(),
        "关闭代理信任时保留列表不得生效"
    );
    assert_eq!(runtime.push_queue_max(), 50);
    assert_eq!(runtime.push_queue_max_per_user(), 5);
    let policy = runtime.retention_policy();
    assert_eq!(policy.sessions_days, 45);
    assert_eq!(policy.audit_days, 90);
    assert_eq!(policy.interval_hours, 8);
    assert_eq!(policy.email_codes_days, 7, "默认值不入库但有效值仍为默认");

    for key in [
        "app_name",
        "cookie_name",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "retention_sessions_days",
        "retention_audit_days",
        "retention_interval_hours",
    ] {
        assert_eq!(
            runtime.source_of(key).as_str(),
            "environment",
            "{key} 来源应为 environment"
        );
    }
    assert_eq!(runtime.source_of("trust_proxy").as_str(), "default");
    assert_eq!(
        runtime.source_of("retention_email_codes_days").as_str(),
        "default"
    );

    for (key, expected) in [
        ("app_name", "我的推送台"),
        ("cookie_name", "qbot_sid"),
        ("trusted_proxies", "127.0.0.1,10.0.0.0/8"),
        ("push_queue_max", "50"),
        ("push_queue_max_per_user", "5"),
        ("retention_sessions_days", "45"),
        ("retention_audit_days", "90"),
        ("retention_interval_hours", "8"),
    ] {
        assert_eq!(
            system_setting_value(&fixture.pool, key).await.as_deref(),
            Some(expected),
            "{key} 未按预期写入数据库"
        );
    }
    assert_eq!(
        system_setting_value(&fixture.pool, "trust_proxy").await,
        None,
        "等于默认值的布尔项不入库"
    );
    assert_eq!(
        system_setting_value(&fixture.pool, "retention_email_codes_days").await,
        None,
        "等于默认值的整数项不入库"
    );
    for key in ["qq_allowed_hosts", "db_pool_size"] {
        assert_eq!(
            system_setting_value(&fixture.pool, key).await,
            None,
            "环境变量专属项不得写入 system_settings：{key}"
        );
    }

    // 数据库已有值后，环境变量不再覆盖。
    unsafe {
        std::env::set_var("APP_NAME", "不应覆盖数据库");
    }
    let mut reloaded = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let result = reloaded
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
    unsafe {
        std::env::remove_var("APP_NAME");
    }
    result.expect("重新加载设置失败");
    assert_eq!(reloaded.app_name(), "我的推送台");
    assert_eq!(reloaded.source_of("app_name").as_str(), "database");

    restore_settings(&fixture.pool, &snapshot).await;
}

#[actix_web::test]
async fn settings_env_import_ignores_invalid_migrated_values() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let migrated_keys = [
        "app_name",
        "cookie_name",
        "trust_proxy",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "wechat_context_token_send_limit",
        "wechat_context_token_reminder_at",
        "retention_audit_days",
        "retention_interval_hours",
    ];
    let snapshot = snapshot_settings(&fixture.pool, &migrated_keys).await;

    let envs = [
        ("APP_NAME", "   "),
        ("COOKIE_NAME", "bad name"),
        ("TRUST_PROXY", "false"),
        ("TRUSTED_PROXIES", "not-a-cidr"),
        ("PUSH_QUEUE_MAX", "10"),
        ("PUSH_QUEUE_MAX_PER_USER", "20"),
        ("WECHAT_CONTEXT_TOKEN_SEND_LIMIT", "5"),
        ("WECHAT_CONTEXT_TOKEN_REMINDER_AT", "9"),
        ("RETENTION_AUDIT_DAYS", "36501"),
        ("RETENTION_INTERVAL_HOURS", "0"),
    ];
    for (key, value) in envs {
        unsafe {
            std::env::set_var(key, value);
        }
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
    for (key, _) in envs {
        unsafe {
            std::env::remove_var(key);
        }
    }
    loaded.expect("非法迁入环境变量不得阻止启动");

    assert_eq!(runtime.app_name(), "QBotMessager");
    assert_eq!(runtime.cookie_name(), "sid");
    assert!(!runtime.trust_proxy());
    assert_eq!(runtime.trusted_proxies(), "");
    assert_eq!(runtime.push_queue_max(), 200);
    assert_eq!(runtime.push_queue_max_per_user(), 20);
    assert_eq!(runtime.wechat_context_token_send_limit(), 10);
    assert_eq!(runtime.wechat_context_token_reminder_at(), 9);
    assert_eq!(runtime.retention_policy().audit_days, 180);
    assert_eq!(runtime.retention_policy().interval_hours, 24);
    for key in [
        "app_name",
        "cookie_name",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "wechat_context_token_send_limit",
        "wechat_context_token_reminder_at",
        "retention_audit_days",
        "retention_interval_hours",
    ] {
        assert_eq!(
            runtime.source_of(key).as_str(),
            "default",
            "{key} 非法环境变量不得导入"
        );
        assert_eq!(
            system_setting_value(&fixture.pool, key).await,
            None,
            "{key} 非法环境变量不得写入数据库"
        );
    }

    restore_settings(&fixture.pool, &snapshot).await;
}

#[actix_web::test]
async fn settings_db_invalid_migrated_values_and_queue_pair_fallback() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let keys = [
        "app_name",
        "cookie_name",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "wechat_context_token_send_limit",
        "wechat_context_token_reminder_at",
        "retention_audit_days",
    ];
    let snapshot = snapshot_settings(&fixture.pool, &keys).await;
    let now = Utc::now().naive_utc();
    for (key, value) in [
        ("app_name", "   "),
        ("cookie_name", "bad name"),
        ("trusted_proxies", "nope"),
        ("push_queue_max", "5"),
        ("push_queue_max_per_user", "20"),
        ("wechat_context_token_send_limit", "5"),
        ("wechat_context_token_reminder_at", "9"),
        ("retention_audit_days", "-1"),
    ] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at)              VALUES (?, ?, ?, ?)",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入非法设置行失败");
    }

    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    runtime
        .load_readonly(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await
        .expect("库中非法迁入值不得阻止加载");

    assert_eq!(runtime.app_name(), "QBotMessager");
    assert_eq!(runtime.cookie_name(), "sid");
    assert_eq!(runtime.trusted_proxies(), "");
    assert_eq!(runtime.push_queue_max(), 200);
    assert_eq!(runtime.push_queue_max_per_user(), 20);
    assert_eq!(runtime.wechat_context_token_send_limit(), 5);
    assert_eq!(runtime.wechat_context_token_reminder_at(), 4);
    assert_eq!(
        system_setting_value(&fixture.pool, "wechat_context_token_reminder_at")
            .await
            .as_deref(),
        Some("9"),
        "只读重载不得改写旧库设置"
    );
    assert_eq!(runtime.retention_policy().audit_days, 180);
    for key in keys {
        assert_eq!(
            runtime.source_of(key).as_str(),
            "database",
            "{key} 来源应保持 database"
        );
    }

    // 修改单个字段时一并持久化校正值，防止下次 worker 重载又按旧提醒值重新计算。
    let changes = json!({"wechat_context_token_send_limit": 8});
    let values = runtime.validate(changes.as_object().unwrap()).unwrap();
    runtime.persist(&fixture.pool, &values).await.unwrap();
    runtime.apply(&values);
    assert_eq!(runtime.wechat_context_token_reminder_at(), 4);
    runtime
        .load_readonly(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await
        .unwrap();
    assert_eq!(runtime.wechat_context_token_send_limit(), 8);
    assert_eq!(runtime.wechat_context_token_reminder_at(), 4);

    restore_settings(&fixture.pool, &snapshot).await;
}

#[actix_web::test]
async fn settings_response_exposes_sections_and_readonly_deployment() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setdeploy").await;
    let auth = cookies(&admin_token);

    let reply = send!(app, get_with("/api/admin/settings", &auth));
    let payload = assert_status!(reply, StatusCode::OK).json();

    assert_eq!(
        find_setting(&payload, "smtp_host")["section"],
        json!(SECTION_SMTP)
    );
    assert_eq!(
        find_setting(&payload, "smtp_password")["section"],
        json!(SECTION_SMTP)
    );
    assert_eq!(
        find_setting(&payload, "email_code_ttl_minutes")["section"],
        json!(SECTION_EMAIL_CODES)
    );
    assert_eq!(
        find_setting(&payload, "retention_interval_hours")["section"],
        json!(SECTION_RETENTION_INTERVAL)
    );
    assert_eq!(
        find_setting(&payload, "retention_audit_days")["section"],
        json!(SECTION_RETENTION_DAYS)
    );
    assert_eq!(find_setting(&payload, "app_name")["section"], json!(""));

    let deployment = &payload["deployment"];
    assert_eq!(deployment["app_mode"], json!("all"));
    assert_eq!(deployment["worker_shards"], json!(1));
    assert_eq!(deployment["worker_shard_indices"], json!([0]));
    assert_eq!(deployment["http_port"], json!(3000));
    assert_eq!(deployment["worker_health_bind"], Value::Null);
    assert_eq!(deployment["actix_workers"], json!(2));
    assert_eq!(deployment["static_dir"], json!("./web/out"));
    assert_eq!(deployment["db_pool_size"], json!(10));
    assert_eq!(deployment["db_max_overflow"], json!(20));
    assert_eq!(deployment["db_pool_timeout"], json!(10));
    assert_eq!(deployment["qq_allowed_hosts"], json!(["api.bot.qq.com"]));
    assert_eq!(deployment["mysql_configured"], json!(true));
    assert_eq!(deployment["app_secret_key_configured"], json!(true));
    assert_eq!(deployment["plaintext_secrets"], json!(false));
    assert_eq!(deployment["bootstrap_owner_configured"], json!(false));

    let text = payload.to_string();
    assert!(!text.contains(&database_url()), "响应不得包含数据库连接串");
    assert!(!text.contains(&fixture.fernet_key), "响应不得包含主密钥");
    assert!(deployment.get("mysql_url").is_none());
    assert!(deployment.get("app_secret_key").is_none());
    assert!(deployment.get("bootstrap_owner_email").is_none());
    assert!(deployment.get("bootstrap_owner_password").is_none());

    // PATCH 只接受目录 key，deployment 与环境变量专属项都按未知 key 拒绝。
    for body in [
        json!({"deployment": {}}),
        json!({"app_mode": "web"}),
        json!({"worker_shards": 2}),
        json!({"db_pool_size": 20}),
        json!({"qq_allowed_hosts": ["evil.example"]}),
    ] {
        let reply = send!(app, patch_json_with("/api/admin/settings", &body, &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(reply.detail().contains("未知设置项"), "{body}");
    }

    // 使用带引导管理员与无主密钥的配置时只暴露布尔状态，不泄露原文。
    let mut config = (*fixture.state.config).clone();
    config.app_secret_key = None;
    config.mysql_url =
        "mysql://privacy_user:{{PASSWORD_8qtm9yve}}@127.0.0.1:3306/secret_db".to_string();
    config.bootstrap_owner_email = "bootstrap-owner@example.com".to_string();
    config.bootstrap_owner_password = "bootstrap-secret-pw".to_string();
    config.app_mode = AppMode::Worker;
    config.worker_shards = 4;
    config.worker_shard_indices = vec![1, 3];
    config.worker_health_addr = Some("127.0.0.1:9090".parse().unwrap());
    config.static_dir = PathBuf::from("/srv/static");
    let privacy_state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(None),
        reqwest::Client::new(),
        None,
    ));
    let privacy_app = app!(privacy_state);
    let reply = send!(privacy_app, get_with("/api/admin/settings", &auth));
    let payload = assert_status!(reply, StatusCode::OK).json();
    let deployment = &payload["deployment"];
    assert_eq!(deployment["app_mode"], json!("worker"));
    assert_eq!(deployment["worker_shards"], json!(4));
    assert_eq!(deployment["worker_shard_indices"], json!([1, 3]));
    assert_eq!(deployment["worker_health_bind"], json!("127.0.0.1:9090"));
    assert_eq!(deployment["static_dir"], json!("/srv/static"));
    assert_eq!(deployment["mysql_configured"], json!(true));
    assert_eq!(deployment["app_secret_key_configured"], json!(false));
    assert_eq!(deployment["plaintext_secrets"], json!(true));
    assert_eq!(deployment["bootstrap_owner_configured"], json!(true));
    let text = payload.to_string();
    for secret in [
        "privacy_user",
        "{{PASSWORD_8qtm9yve}}",
        "secret_db",
        "bootstrap-owner@example.com",
        "bootstrap-secret-pw",
        "mysql://",
    ] {
        assert!(!text.contains(secret), "只读启动信息泄露：{secret}");
    }
}

#[actix_web::test]
async fn settings_migrated_patch_validates_and_applies_to_runtime() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setmigrate").await;
    let auth = cookies(&admin_token);
    let keys = [
        "app_name",
        "cookie_name",
        "trust_proxy",
        "trusted_proxies",
        "push_queue_max",
        "push_queue_max_per_user",
        "retention_audit_days",
        "retention_interval_hours",
    ];
    let snapshot = snapshot_settings(&fixture.pool, &keys).await;

    for body in [
        json!({"trusted_proxies": "127.0.0.1,,10.0.0.0/8"}),
        json!({"trusted_proxies": "127.0.0.1/33"}),
        json!({"push_queue_max_per_user": 201}),
        json!({"push_queue_max_per_user": 0}),
        json!({"push_queue_max": 10}),
        json!({"push_queue_max": 1_000_001}),
        json!({"retention_audit_days": -1}),
        json!({"retention_audit_days": 36_501}),
        json!({"retention_interval_hours": 0}),
        json!({"retention_interval_hours": 8_761}),
        json!({"cookie_name": "__Host-sid"}),
        json!({"app_name": "   "}),
    ] {
        let reply = send!(app, patch_json_with("/api/admin/settings", &body, &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(!reply.detail().is_empty(), "{body}");
    }

    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({
                "app_name": "  运营推送台  ",
                "cookie_name": "qbot_sid",
                "trust_proxy": true,
                "trusted_proxies": " 127.0.0.1 , 10.0.0.0/8 ",
                "push_queue_max": 50,
                "push_queue_max_per_user": 5,
                "retention_audit_days": 90,
                "retention_interval_hours": 8,
            }),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK);
    let patched = patched.json();
    assert_eq!(
        find_setting(&patched, "app_name")["value"],
        json!("运营推送台")
    );
    assert_eq!(
        find_setting(&patched, "trusted_proxies")["value"],
        json!("127.0.0.1,10.0.0.0/8")
    );
    {
        let runtime = fixture.state.settings();
        assert_eq!(runtime.app_name(), "运营推送台");
        assert_eq!(runtime.cookie_name(), "qbot_sid");
        assert!(runtime.trust_proxy());
        assert_eq!(runtime.trusted_proxy_cidrs().len(), 2);
        assert_eq!(runtime.push_queue_max(), 50);
        assert_eq!(runtime.push_queue_max_per_user(), 5);
        let policy = runtime.retention_policy();
        assert_eq!(policy.audit_days, 90);
        assert_eq!(policy.interval_hours, 8);
    }

    // 关闭信任后列表保留但不再生效；Cookie 名已切换为新名称。
    let auth = vec![("qbot_sid", admin_token.as_str())];
    let patched = send!(
        app,
        patch_json_with("/api/admin/settings", &json!({"trust_proxy": false}), &auth)
    );
    let patched = assert_status!(patched, StatusCode::OK).json();
    assert_eq!(
        find_setting(&patched, "trusted_proxies")["value"],
        json!("127.0.0.1,10.0.0.0/8")
    );
    {
        let runtime = fixture.state.settings();
        assert!(!runtime.trust_proxy());
        assert!(runtime.trusted_proxy_cidrs().is_empty());
    }

    restore_settings(&fixture.pool, &snapshot).await;
}

#[actix_web::test]
async fn settings_public_base_url_applies_immediately() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "baseadmin").await;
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

    let (user, user_token) = make_user(&fixture, "baseuser").await;
    // 切到 https 后会话 Cookie 名变为 __Host-sid；无前缀旧名不再被接受。
    let user_auth = vec![("__Host-sid", user_token.as_str())];
    let account_id = create_qq_account_row(
        &fixture,
        user.id,
        "公开地址 QQ 账号",
        &format!("base-{}", fixture.prefix),
        "base-secret",
    )
    .await;
    let recipient_id = create_recipient_row(&fixture, user.id, "公开地址接收人", true).await;
    create_binding_row(
        &fixture,
        recipient_id,
        account_id,
        "qq",
        &format!("base-openid-{}", fixture.prefix),
    )
    .await;
    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &single_qq_channel_body("dingtalk", "", account_id, recipient_id),
            &user_auth
        )
    );
    assert_status!(channel, StatusCode::CREATED);
    let github = send!(
        app,
        post_json_with(
            "/api/channels",
            &single_qq_channel_body("github", "", account_id, recipient_id),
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
    let (_admin, admin_token) = make_owner(&fixture, "limitadmin").await;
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

struct StatsTargetSeed<'a> {
    owner_id: i64,
    hook_type: &'a str,
    push_source: &'a str,
    status: &'a str,
    target_label: &'a str,
    attempts: i32,
    created_at: NaiveDateTime,
    completed_at: Option<NaiveDateTime>,
    updated_at: NaiveDateTime,
}

/// 插入 delivery/leg/target 夹具并返回 target 主键。
async fn insert_stats_target(
    fixture: &Fixture,
    request_id: &str,
    seed: StatsTargetSeed<'_>,
) -> i64 {
    let delivery_status = if seed.status == "failed" {
        "failed"
    } else {
        "delivered"
    };
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, NULL, ?, 'single', ?, ?, 'text', 0, ?, 1, ?, ?)",
    )
    .bind(seed.owner_id)
    .bind(request_id)
    .bind(seed.hook_type)
    .bind(seed.push_source)
    .bind(delivery_status)
    .bind(seed.created_at)
    .bind(seed.updated_at)
    .execute(&fixture.pool)
    .await
    .expect("插入统计 delivery 失败")
    .last_insert_id() as i64;
    let leg_status = if seed.status == "failed" {
        "failed"
    } else {
        "succeeded"
    };
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          target_count, pending_targets, created_at, updated_at) \
         VALUES (?, ?, 'qq', NULL, 'primary', ?, 1, 0, ?, ?)",
    )
    .bind(delivery_id)
    .bind(seed.owner_id)
    .bind(leg_status)
    .bind(seed.created_at)
    .bind(seed.updated_at)
    .execute(&fixture.pool)
    .await
    .expect("插入统计 leg 失败")
    .last_insert_id() as i64;
    let (error_code, error_message) = if seed.status == "failed" {
        (Some("50012"), Some("机器人已被移除"))
    } else {
        (None, None)
    };
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          attempts, error_code, error_message, duration_ms, completed_at, created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, ?, ?, ?, ?, ?, 12.5, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(hash_token(request_id))
    .bind(seed.target_label)
    .bind(seed.status)
    .bind(seed.attempts)
    .bind(error_code)
    .bind(error_message)
    .bind(seed.completed_at)
    .bind(seed.created_at)
    .bind(seed.updated_at)
    .execute(&fixture.pool)
    .await
    .expect("插入统计 target 失败")
    .last_insert_id() as i64
}

#[actix_web::test]
async fn stats_today_follows_timezone_and_trend() {
    // `services::timezone::local_midnight_utc` 是 crate 内私有函数，改为通过 HTTP + UTC 时区验证边界行为。
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    fixture.apply_settings(json!({"timezone": "UTC"}));

    let (owner, owner_token) = make_user(&fixture, "stats").await;
    let auth = cookies(&owner_token);
    let (other, _other_token) = make_user(&fixture, "statsother").await;

    let today = Utc::now().date_naive();
    let midnight = today.and_hms_opt(0, 0, 0).expect("合法零点");
    let before_request = format!("{}-before", fixture.prefix);
    let before = insert_stats_target(
        &fixture,
        &before_request,
        StatsTargetSeed {
            owner_id: owner.id,
            hook_type: "dingtalk",
            push_source: "订单系统",
            status: "delivered",
            target_label: &format!("user:{before_request}"),
            attempts: 1,
            created_at: midnight - ChronoDuration::seconds(1),
            completed_at: Some(midnight - ChronoDuration::seconds(1)),
            updated_at: midnight - ChronoDuration::seconds(1),
        },
    )
    .await;
    let success_request = format!("{}-after-ok", fixture.prefix);
    let after_success = insert_stats_target(
        &fixture,
        &success_request,
        StatsTargetSeed {
            owner_id: owner.id,
            hook_type: "dingtalk",
            push_source: "订单系统",
            status: "delivered",
            target_label: &format!("user:{success_request}"),
            attempts: 1,
            created_at: midnight + ChronoDuration::seconds(1),
            completed_at: Some(midnight + ChronoDuration::seconds(1)),
            updated_at: midnight + ChronoDuration::seconds(1),
        },
    )
    .await;
    // 完成时间为空时窗口回退到 updated_at，失败时间回退到创建时间。
    let failed_request = format!("{}-after-fail", fixture.prefix);
    let after_failed = insert_stats_target(
        &fixture,
        &failed_request,
        StatsTargetSeed {
            owner_id: owner.id,
            hook_type: "wecom",
            push_source: "监控告警",
            status: "failed",
            target_label: &format!("user:{failed_request}"),
            attempts: 1,
            created_at: midnight + ChronoDuration::seconds(2),
            completed_at: None,
            updated_at: midnight + ChronoDuration::seconds(2),
        },
    )
    .await;
    // 未确认送达同样计为成功；窗口按 updated_at 纳入今天。
    let unconfirmed_request = format!("{}-unconfirmed", fixture.prefix);
    insert_stats_target(
        &fixture,
        &unconfirmed_request,
        StatsTargetSeed {
            owner_id: owner.id,
            hook_type: "dingtalk",
            push_source: "订单系统",
            status: "delivered_unconfirmed",
            target_label: &format!("user:{unconfirmed_request}"),
            attempts: 1,
            created_at: midnight - ChronoDuration::days(10),
            completed_at: None,
            updated_at: midnight + ChronoDuration::seconds(3),
        },
    )
    .await;
    // 没有任何尝试的 target 不计入统计。
    let unattempted_request = format!("{}-unattempted", fixture.prefix);
    insert_stats_target(
        &fixture,
        &unattempted_request,
        StatsTargetSeed {
            owner_id: owner.id,
            hook_type: "dingtalk",
            push_source: "订单系统",
            status: "delivered",
            target_label: &format!("user:{unattempted_request}"),
            attempts: 0,
            created_at: midnight + ChronoDuration::seconds(4),
            completed_at: Some(midnight + ChronoDuration::seconds(4)),
            updated_at: midnight + ChronoDuration::seconds(4),
        },
    )
    .await;
    // 其他用户今天的投递不应计入普通用户统计。
    let other_request = format!("{}-other", fixture.prefix);
    insert_stats_target(
        &fixture,
        &other_request,
        StatsTargetSeed {
            owner_id: other.id,
            hook_type: "feishu",
            push_source: "订单系统",
            status: "delivered",
            target_label: &format!("user:{other_request}"),
            attempts: 1,
            created_at: midnight + ChronoDuration::seconds(5),
            completed_at: Some(midnight + ChronoDuration::seconds(5)),
            updated_at: midnight + ChronoDuration::seconds(5),
        },
    )
    .await;

    let stats = send!(app, get_with("/api/stats", &auth));
    let stats = assert_status!(stats, StatusCode::OK).json();
    assert_eq!(stats["scope"], json!("mine"));
    assert_eq!(stats["today"]["total"], json!(3));
    assert_eq!(stats["today"]["success"], json!(2));
    assert_eq!(stats["success_rate"], json!(0.6667));
    assert_eq!(stats["operations"]["legs_total"], json!(3));
    assert_eq!(stats["operations"]["legs_succeeded"], json!(2));
    assert_eq!(stats["operations"]["legs_success_rate"], json!(0.6667));
    assert_eq!(stats["operations"]["targets_total"], json!(3));
    assert_eq!(stats["operations"]["targets_success_rate"], json!(0.6667));
    assert_eq!(stats["operations"]["fallback_succeeded"], json!(0));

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
        sources.contains(&("订单系统".to_string(), 2)),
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
    assert_eq!(
        failures[0]["target"],
        json!(format!("user:{failed_request}"))
    );
    assert_eq!(failures[0]["error_code"], json!("50012"));
    assert_eq!(failures[0]["error_message"], json!("机器人已被移除"));
    assert_eq!(
        failures[0]["created_at"],
        json!(format!("{}T00:00:02", today.format("%Y-%m-%d")))
    );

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
    assert_eq!(counts, vec![0, 0, 0, 0, 0, 1, 3]);

    assert!(before > 0 && after_success > 0);

    let (_admin, admin_token) = make_admin(&fixture, "statsadmin").await;
    let all = send!(app, get_with("/api/stats", &cookies(&admin_token)));
    let all = assert_status!(all, StatusCode::OK).json();
    assert_eq!(all["scope"], json!("all"));
    assert!(all["today"]["total"].as_i64().unwrap() >= 4);
}

#[actix_web::test]
async fn stats_report_explicit_operation_rates_and_fallback_success() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user, token) = make_user(&fixture, "stats-fallback-success").await;
    let auth = cookies(&token);
    let account = create_qq_account_row(
        &fixture,
        user.id,
        "备用成功统计账号",
        &format!("stats-fallback-{}", fixture.prefix),
        "stats-fallback-secret",
    )
    .await;
    let delivery = create_delivery_row(&fixture, user.id, None, "delivered", 2).await;
    let primary_leg = create_leg_row(
        &fixture,
        delivery,
        user.id,
        account,
        "primary",
        "succeeded",
        1,
    )
    .await;
    let fallback_leg = create_leg_row(
        &fixture,
        delivery,
        user.id,
        account,
        "fallback",
        "succeeded",
        1,
    )
    .await;
    create_target_row(&fixture, delivery, primary_leg, "delivered", "primary-ok").await;
    create_target_row(&fixture, delivery, fallback_leg, "delivered", "fallback-ok").await;

    let stats = send!(app, get_with("/api/stats", &auth));
    let stats = assert_status!(stats, StatusCode::OK).json();
    assert_eq!(stats["today"]["total"], json!(1));
    assert_eq!(stats["today"]["success"], json!(1));
    assert_eq!(stats["success_rate"], json!(1.0));
    assert_eq!(stats["operations"]["legs_total"], json!(2));
    assert_eq!(stats["operations"]["legs_succeeded"], json!(2));
    assert_eq!(stats["operations"]["legs_success_rate"], json!(1.0));
    assert_eq!(stats["operations"]["targets_total"], json!(2));
    assert_eq!(stats["operations"]["targets_success_rate"], json!(1.0));
    assert_eq!(stats["operations"]["fallback_count"], json!(1));
    assert_eq!(stats["operations"]["fallback_succeeded"], json!(1));
    assert_eq!(stats["operations"]["fallback_rate"], json!(0.5));
}

// --------------------------------------------------------------------------- 所有者保护

/// 固定并发顺序：用户管理请求已鉴权，等取得写锁时所有权转让已经提交。
#[tokio::test]
async fn stale_owner_cannot_change_new_owner_or_delete_admin() {
    use qbotmessager::services::users::{self, AdminUserPatch};

    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let pool = &fixture.pool;
    let (next, _) = make_admin(&fixture, "next-owner").await;
    let (owner, _) = make_owner(&fixture, "previous-owner").await;
    let (admin, _) = make_admin(&fixture, "protected-admin").await;
    let stale = queries::users::find_by_id(pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    users::transfer_ownership(pool, &stale, next.id, None)
        .await
        .unwrap();

    for (patch, message) in [
        (
            AdminUserPatch {
                role: Some(ROLE_USER),
                ..Default::default()
            },
            "仅所有者可任免管理员",
        ),
        (
            AdminUserPatch {
                status: Some(STATUS_DISABLED),
                ..Default::default()
            },
            "仅所有者可修改管理员账号",
        ),
    ] {
        let error = users::admin_update_user(pool, &stale, next.id, patch, None)
            .await
            .unwrap_err();
        assert_eq!(error.detail(), message);
    }
    let error = users::admin_delete_user(pool, &stale, admin.id, None)
        .await
        .unwrap_err();
    assert_eq!(error.detail(), "仅所有者可删除管理员账号");
    assert_eq!(
        queries::users::find_active_owner(pool)
            .await
            .unwrap()
            .unwrap()
            .id,
        next.id
    );
    assert!(
        queries::users::find_by_id(pool, admin.id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn concurrent_transfer_and_disable_preserve_active_owner() {
    use qbotmessager::services::users::{self, AdminUserPatch};

    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let pool = &fixture.pool;
    let (owner, _) = make_owner(&fixture, "transfer-disable-owner").await;
    let (target, _) = make_admin(&fixture, "transfer-disable-target").await;
    let actor = queries::users::find_by_id(pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    let patch = AdminUserPatch {
        status: Some(STATUS_DISABLED),
        ..Default::default()
    };
    let (transfer, disable) = tokio::join!(
        users::transfer_ownership(pool, &actor, target.id, None),
        users::admin_update_user(pool, &actor, target.id, patch, None)
    );
    let expected_owner = match (transfer, disable) {
        (Ok(_), Err(error)) => {
            assert_eq!(error.detail(), "仅所有者可修改管理员账号");
            target.id
        }
        (Err(error), Ok(_)) => {
            assert_eq!(error.detail(), "所有权只能转让给启用的管理员");
            owner.id
        }
        _ => panic!("转让与停用必须恰有一个成功"),
    };
    assert_eq!(
        queries::users::find_active_owner(pool)
            .await
            .unwrap()
            .unwrap()
            .id,
        expected_owner
    );
}

/// 两个并发转让事务（同一所有者分别转让给 A、B）在所有者行上串行，
/// 先提交者胜出；后到者基于已提交的新所有者重新评估而拒绝，系统始终只有一位所有者。
#[tokio::test]
async fn concurrent_owner_transfer_keeps_single_owner() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let (owner, _) = make_owner(&fixture, "race-owner").await;
    let (admin_a, _) = make_admin(&fixture, "race-a").await;
    let (admin_b, _) = make_admin(&fixture, "race-b").await;
    let owner_user = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .expect("查询所有者失败")
        .expect("所有者缺失");

    let mut joins = Vec::new();
    for target_id in [admin_a.id, admin_b.id] {
        let pool = fixture.pool.clone();
        let actor = owner_user.clone();
        joins.push(tokio::spawn(async move {
            qbotmessager::services::users::transfer_ownership(&pool, &actor, target_id, None).await
        }));
    }
    let mut succeeded = 0usize;
    for join in joins {
        if join.await.expect("转让任务 panic").is_ok() {
            succeeded += 1;
        }
    }
    assert_eq!(succeeded, 1, "两个并发转让至多一个成功");

    let owners: Vec<i64> = sqlx::query_scalar("SELECT id FROM users WHERE role = ? ORDER BY id")
        .bind(ROLE_OWNER)
        .fetch_all(&fixture.pool)
        .await
        .expect("查询所有者失败");
    assert_eq!(owners.len(), 1, "系统必须始终只有一位所有者");
    assert!(
        owners[0] == admin_a.id || owners[0] == admin_b.id,
        "所有者应为两个目标管理员之一"
    );
    let old_owner = queries::users::find_by_id(&fixture.pool, owner.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_owner.role, ROLE_ADMIN);
}

#[actix_web::test]
async fn audit_log_query_requires_admin_and_filters() {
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
async fn audit_log_query_filters_actor_and_time_bounds() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, admin_token) = make_admin(&fixture, "auditbounds").await;
    let (user, _user_token) = make_user(&fixture, "auditbounds-user").await;
    let auth = cookies(&admin_token);
    let target = format!("{}-bounds", fixture.prefix);
    let base = Utc::now().naive_utc().with_nanosecond(0).unwrap() - ChronoDuration::seconds(60);
    let t0 = base;
    let t1 = base + ChronoDuration::seconds(1);
    let t2 = base + ChronoDuration::seconds(2);
    for (action, actor, created_at) in [
        ("test.bound.a", admin.id, t0),
        ("test.bound.b", user.id, t1),
        ("test.bound.c", admin.id, t2),
    ] {
        sqlx::query(
            "INSERT INTO admin_audit_logs \
             (actor_user_id, action, target_type, target_id, created_at) \
             VALUES (?, ?, 'test', ?, ?)",
        )
        .bind(actor)
        .bind(action)
        .bind(&target)
        .bind(created_at)
        .execute(&fixture.pool)
        .await
        .expect("插入审计过滤测试记录失败");
    }
    let format_time = |value: NaiveDateTime| value.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let t1_text = format_time(t1);
    let t2_text = format_time(t2);
    let base_uri = format!("/api/admin/audit?target_id={target}");

    let by_admin = send!(
        app,
        get_with(&format!("{base_uri}&actor_user_id={}", admin.id), &auth)
    );
    let by_admin = assert_status!(by_admin, StatusCode::OK).json();
    assert_eq!(by_admin["total"], json!(2));
    assert_eq!(by_admin["items"][0]["action"], json!("test.bound.c"));
    assert_eq!(by_admin["items"][1]["action"], json!("test.bound.a"));
    assert_eq!(by_admin["items"][0]["actor_name"], json!(admin.name));

    let by_user = send!(
        app,
        get_with(&format!("{base_uri}&actor_user_id={}", user.id), &auth)
    );
    let by_user = assert_status!(by_user, StatusCode::OK).json();
    assert_eq!(by_user["total"], json!(1));
    assert_eq!(by_user["items"][0]["action"], json!("test.bound.b"));

    let bad_actor = send!(
        app,
        get_with(&format!("{base_uri}&actor_user_id=abc"), &auth)
    );
    let bad_actor = assert_status!(bad_actor, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        bad_actor.detail().contains("actor_user_id 必须为整数"),
        "{}",
        bad_actor.detail()
    );

    // since 含边界、until 不含边界：t1 命中，t2 被排除，t0 不在范围内。
    let interval = send!(
        app,
        get_with(
            &format!("{base_uri}&since={t1_text}&until={t2_text}"),
            &auth
        )
    );
    let interval = assert_status!(interval, StatusCode::OK).json();
    assert_eq!(interval["total"], json!(1));
    assert_eq!(interval["items"][0]["action"], json!("test.bound.b"));

    let until_exact = send!(app, get_with(&format!("{base_uri}&until={t1_text}"), &auth));
    let until_exact = assert_status!(until_exact, StatusCode::OK).json();
    assert_eq!(until_exact["total"], json!(1));
    assert_eq!(until_exact["items"][0]["action"], json!("test.bound.a"));

    let since_exact = send!(app, get_with(&format!("{base_uri}&since={t1_text}"), &auth));
    let since_exact = assert_status!(since_exact, StatusCode::OK).json();
    assert_eq!(since_exact["total"], json!(2));
    assert_eq!(since_exact["items"][0]["action"], json!("test.bound.c"));
    assert_eq!(since_exact["items"][1]["action"], json!("test.bound.b"));

    let equal_range = send!(
        app,
        get_with(
            &format!("{base_uri}&since={t1_text}&until={t1_text}"),
            &auth
        )
    );
    let equal_range = assert_status!(equal_range, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(equal_range.detail().contains("since"));

    sqlx::query("DELETE FROM admin_audit_logs WHERE target_id = ?")
        .bind(&target)
        .execute(&fixture.pool)
        .await
        .expect("清理审计过滤测试记录失败");
}

#[actix_web::test]
async fn admin_input_limits_reject_oversize_fields() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, token) = make_owner(&fixture, "limits").await;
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

    let account_id = create_qq_account_row(
        &fixture,
        admin.id,
        "限额 QQ 账号",
        &format!("limit-{}", fixture.prefix),
        "limit-secret",
    )
    .await;
    let recipient_id = create_recipient_row(&fixture, admin.id, "限额接收人", true).await;
    create_binding_row(
        &fixture,
        recipient_id,
        account_id,
        "qq",
        &format!("limit-openid-{}", fixture.prefix),
    )
    .await;
    let mut channel_body = single_qq_channel_body("github", "", account_id, recipient_id);
    channel_body["secret"] = json!("a".repeat(513));
    let channel = send!(app, post_json_with("/api/channels", &channel_body, &auth));
    let channel = assert_status!(channel, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        channel.detail().contains("最长 512"),
        "{}",
        channel.detail()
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
    assert_eq!(forbidden_alerts.detail(), "仅管理员可操作");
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

    let recipient_referenced = send!(
        app,
        delete_with(&format!("/api/recipients/{recipient_id}"), &auth)
    );
    let recipient_referenced = assert_status!(recipient_referenced, StatusCode::CONFLICT);
    assert!(
        recipient_referenced.detail().contains("接收人仍被通道引用")
            && recipient_referenced
                .detail()
                .contains(&format!("#{channel_id} dingtalk（投递中心测试）")),
        "{}",
        recipient_referenced.detail()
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

    for (captured, pending, expected) in [
        (now - ChronoDuration::days(2), false, "estimated_expired"),
        (now - ChronoDuration::days(2), true, "recovery_pending"),
        (now, true, "recovery_pending"),
        (now, false, "active"),
    ] {
        sqlx::query(
            "UPDATE recipient_bindings SET context_token_captured_at = ?, \
             context_recovery_pending = ? WHERE id = ?",
        )
        .bind(captured)
        .bind(pending)
        .bind(wechat_binding)
        .execute(&fixture.pool)
        .await
        .expect("更新微信上下文恢复状态失败");
        let response = send!(app, get_with("/api/recipients", &auth));
        let rows = assert_status!(response, StatusCode::OK).json();
        let view = rows[0]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|binding| binding["id"] == wechat_binding)
            .expect("缺少微信绑定");
        assert_eq!(view["token_state"], expected);
        assert_eq!(view["status"], expected);
    }

    sqlx::query("UPDATE recipient_bindings SET context_token_stale_at = ? WHERE id = ?")
        .bind(now)
        .bind(wechat_binding)
        .execute(&fixture.pool)
        .await
        .expect("标记微信上下文失效失败");
    let stale_detail = send!(app, get_with("/api/recipients", &auth));
    let stale_detail = assert_status!(stale_detail, StatusCode::OK).json();
    let stale_view = stale_detail
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(recipient_id))
        .and_then(|item| item["bindings"].as_array())
        .unwrap()
        .iter()
        .find(|binding| binding["provider"] == json!("wechat"))
        .expect("缺少微信绑定");
    assert_eq!(stale_view["token_state"], json!("stale"));
    assert_eq!(stale_view["status"], json!("stale"));

    sqlx::query(
        "UPDATE recipient_bindings SET context_token = NULL, context_token_hash = NULL \
         WHERE id = ?",
    )
    .bind(wechat_binding)
    .execute(&fixture.pool)
    .await
    .expect("清空微信上下文失败");
    let cleared_detail = send!(app, get_with("/api/recipients", &auth));
    let cleared_detail = assert_status!(cleared_detail, StatusCode::OK).json();
    let cleared_view = cleared_detail
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == json!(recipient_id))
        .and_then(|item| item["bindings"].as_array())
        .unwrap()
        .iter()
        .find(|binding| binding["provider"] == json!("wechat"))
        .expect("缺少微信绑定");
    assert_eq!(cleared_view["token_state"], json!("missing"));
    assert_eq!(cleared_view["status"], json!("missing"));
    sqlx::query(
        "UPDATE recipient_bindings SET context_token = ?, context_token_hash = ?, \
         context_token_stale_at = NULL WHERE id = ?",
    )
    .bind(&context)
    .bind(hash_token("context-token"))
    .bind(wechat_binding)
    .execute(&fixture.pool)
    .await
    .expect("恢复微信上下文失败");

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
    assert!(
        referenced.detail().contains("接收人仍被通道引用")
            && referenced
                .detail()
                .contains(&format!("#{channel_id} dingtalk（投递中心测试）")),
        "{}",
        referenced.detail()
    );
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

    for invalid_group in ["bad/group", "bad?group", "g".repeat(129).as_str()] {
        let invalid_group_reply = send!(
            app,
            post_json_with(
                "/api/channels",
                &json!({
                    "hook_type": "dingtalk",
                    "mode": "single",
                    "destinations": [{"provider": "qq", "delivery_account_id": qq_account}],
                    "targets": [{
                        "provider": "qq",
                        "target_kind": "qq_group",
                        "group_openid": invalid_group,
                    }],
                }),
                &auth
            )
        );
        let invalid_group_reply =
            assert_status!(invalid_group_reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            invalid_group_reply
                .detail()
                .contains("QQ 群 group_openid 只能包含字母、数字、下划线与连字符")
        );
    }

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

    // 仅切换 enabled 不重校验既有配置；修改配置字段时才重新校验。
    sqlx::query("UPDATE recipients SET enabled = FALSE WHERE id = ?")
        .bind(qq_only)
        .execute(&fixture.pool)
        .await
        .expect("停用接收人失败");
    let disabled = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{single_id}"),
            &json!({"enabled": false}),
            &auth
        )
    );
    let disabled = assert_status!(disabled, StatusCode::OK).json();
    assert_eq!(disabled["enabled"], json!(false));
    let invalid_config_patch = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{single_id}"),
            &json!({
                "targets": [{
                    "provider": "qq",
                    "target_kind": "recipient",
                    "recipient_id": qq_only,
                }],
            }),
            &auth
        )
    );
    assert_status!(invalid_config_patch, StatusCode::UNPROCESSABLE_ENTITY);
    sqlx::query("UPDATE recipients SET enabled = TRUE WHERE id = ?")
        .bind(qq_only)
        .execute(&fixture.pool)
        .await
        .expect("恢复接收人启用失败");
    let reenabled = send!(
        app,
        patch_json_with(
            &format!("/api/channels/{single_id}"),
            &json!({"enabled": true}),
            &auth
        )
    );
    assert_status!(reenabled, StatusCode::OK);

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
    assert_eq!(stats["operations"]["legs_success_rate"], json!(0.3333));
    assert_eq!(stats["operations"]["targets_success_rate"], json!(0.2));
    assert_eq!(stats["operations"]["fallback_count"], json!(1));
    assert_eq!(stats["operations"]["fallback_succeeded"], json!(0));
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
    let expired_pending =
        create_target_row(&fixture, delivery, leg, "pending", "takeover-expired").await;
    sqlx::query(
        "UPDATE delivery_leg_targets SET error_code = '-2', error_message = '微信上下文已失效' \
         WHERE id = ?",
    )
    .bind(expired_pending)
    .execute(&fixture.pool)
    .await
    .expect("更新已过期待补发 target 失败");
    let past = now - chrono::Duration::hours(1);
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
          expires_at, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'enc1:test', ?, ?, 'pending', ?, ?)",
    )
    .bind(delivery)
    .bind(leg)
    .bind(expired_pending)
    .bind(now)
    .bind(past)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入已过期待补发失败");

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
    let expired_view = targets
        .iter()
        .find(|target| target["id"] == json!(expired_pending))
        .expect("缺少已过期待补发 target");
    assert!(expired_view["pending_expires_at"].is_null());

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

// ------------------------------------------------------------------- 健康探针

async fn insert_worker_heartbeat(pool: &MySqlPool, worker: &str, fresh: bool) {
    sqlx::query("DELETE FROM workers WHERE id = ?")
        .bind(worker)
        .execute(pool)
        .await
        .expect("清理 worker 心跳行失败");
    let sql = if fresh {
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES (?, 'push', 'push', '', NOW(), NOW() - INTERVAL 10 MINUTE)"
    } else {
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES (?, 'push', 'push', '', NOW() - INTERVAL 10 MINUTE, NOW() - INTERVAL 10 MINUTE)"
    };
    sqlx::query(sql)
        .bind(worker)
        .execute(pool)
        .await
        .expect("写入 worker 心跳行失败");
}

#[actix_web::test]
async fn health_readyz_reports_database_failure_in_chinese() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let broken_pool = MySqlPoolOptions::new()
        .acquire_timeout(StdDuration::from_millis(50))
        .connect_lazy(&database_url())
        .expect("构造无效连接池失败");
    broken_pool.close().await;
    let state = Arc::new(AppState::new(
        broken_pool,
        fixture.state.config.clone(),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let reply = send!(app, get_with("/readyz", &[]));
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["detail"], json!("数据库不可用"));
}

#[actix_web::test]
async fn health_readyz_requires_every_shard_heartbeat_fresh() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let _queue = qbotmessager::services::queue::PushQueue::connect(fixture.pool.clone(), 1)
        .await
        .expect("初始化队列 workers 表失败");
    let names = qbotmessager::services::queue::all_worker_names(2);
    assert_eq!(names, vec!["push-worker-2-0", "push-worker-2-1"]);
    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
    let mut config = fixture.state.config.as_ref().clone();
    config.worker_shards = 2;
    config.worker_shard_indices = vec![0];
    let state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;

    insert_worker_heartbeat(&fixture.pool, &names[0], false).await;
    let expired = send!(app, get_with("/readyz", &[]));
    let expired = assert_status!(expired, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        expired.json()["detail"],
        json!("推送 worker 不可用或心跳已过期")
    );

    sqlx::query("UPDATE workers SET last_seen = NOW() WHERE id = ?")
        .bind(&names[0])
        .execute(&fixture.pool)
        .await
        .expect("刷新 worker 心跳失败");
    let missing = send!(app, get_with("/readyz", &[]));
    assert_status!(missing, StatusCode::SERVICE_UNAVAILABLE);

    insert_worker_heartbeat(&fixture.pool, &names[1], true).await;
    let ready = send!(app, get_with("/readyz", &[]));
    let ready = assert_status!(ready, StatusCode::OK);
    assert_eq!(ready.json()["status"], json!("ok"));

    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
}

#[actix_web::test]
async fn worker_readyz_only_checks_own_shards() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let _queue = qbotmessager::services::queue::PushQueue::connect(fixture.pool.clone(), 1)
        .await
        .expect("初始化队列 workers 表失败");
    let names = qbotmessager::services::queue::all_worker_names(2);
    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
    let mut config = fixture.state.config.as_ref().clone();
    config.worker_shards = 2;
    config.worker_shard_indices = vec![1];
    let state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .route(
                "/readyz",
                actix_web::web::get().to(qbotmessager::api::health::worker_readyz),
            ),
    )
    .await;

    // 本进程只负责分片 1，另一分片缺失不影响 worker-only 就绪。
    insert_worker_heartbeat(&fixture.pool, &names[1], true).await;
    let ready = send!(app, get_with("/readyz", &[]));
    assert_status!(ready, StatusCode::OK);

    sqlx::query("UPDATE workers SET last_seen = NOW() - INTERVAL 10 MINUTE WHERE id = ?")
        .bind(&names[1])
        .execute(&fixture.pool)
        .await
        .expect("使本分片心跳过期失败");
    let expired = send!(app, get_with("/readyz", &[]));
    assert_status!(expired, StatusCode::SERVICE_UNAVAILABLE);

    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
}

#[actix_web::test]
async fn healthz_succeeds_without_database_dependency() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let broken_pool = MySqlPoolOptions::new()
        .acquire_timeout(StdDuration::from_millis(50))
        .connect_lazy(&database_url())
        .expect("构造无效连接池失败");
    broken_pool.close().await;
    let state = Arc::new(AppState::new(
        broken_pool,
        fixture.state.config.clone(),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let reply = send!(app, get_with("/healthz", &[]));
    let reply = assert_status!(reply, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["status"], json!("ok"));
    assert_eq!(body["version"], json!(env!("CARGO_PKG_VERSION")));
}

#[actix_web::test]
async fn worker_readyz_reports_database_failure_in_chinese() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let broken_pool = MySqlPoolOptions::new()
        .acquire_timeout(StdDuration::from_millis(50))
        .connect_lazy(&database_url())
        .expect("构造无效连接池失败");
    broken_pool.close().await;
    let state = Arc::new(AppState::new(
        broken_pool,
        fixture.state.config.clone(),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .route(
                "/readyz",
                actix_web::web::get().to(qbotmessager::api::health::worker_readyz),
            ),
    )
    .await;
    let reply = send!(app, get_with("/readyz", &[]));
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["detail"], json!("数据库不可用"));
}

#[actix_web::test]
async fn worker_readyz_reports_heartbeat_query_failure_in_chinese() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    // SELECT 1 可执行，但当前库没有 workers 表：用于区分心跳查询失败与心跳过期。
    let info_url = common::with_database(&database_url(), "information_schema");
    let info_pool = MySqlPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(StdDuration::from_secs(5))
        .connect(&info_url)
        .await
        .expect("连接 information_schema 失败");
    let state = Arc::new(AppState::new(
        info_pool,
        fixture.state.config.clone(),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .route(
                "/readyz",
                actix_web::web::get().to(qbotmessager::api::health::worker_readyz),
            ),
    )
    .await;
    let reply = send!(app, get_with("/readyz", &[]));
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["detail"], json!("worker 心跳查询失败"));
}

#[actix_web::test]
async fn worker_readyz_checks_all_owned_shards() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let _queue = qbotmessager::services::queue::PushQueue::connect(fixture.pool.clone(), 1)
        .await
        .expect("初始化队列 workers 表失败");
    let names = qbotmessager::services::queue::all_worker_names(3);
    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
    let mut config = fixture.state.config.as_ref().clone();
    config.worker_shards = 3;
    config.worker_shard_indices = vec![0, 2];
    let state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .route(
                "/readyz",
                actix_web::web::get().to(qbotmessager::api::health::worker_readyz),
            ),
    )
    .await;

    // 本进程负责分片 0 与 2：两个都新鲜才就绪，分片 1 缺失不影响。
    insert_worker_heartbeat(&fixture.pool, &names[0], true).await;
    insert_worker_heartbeat(&fixture.pool, &names[2], true).await;
    let ready = send!(app, get_with("/readyz", &[]));
    let ready = assert_status!(ready, StatusCode::OK);
    assert_eq!(ready.json()["status"], json!("ok"));

    sqlx::query("UPDATE workers SET last_seen = NOW() - INTERVAL 10 MINUTE WHERE id = ?")
        .bind(&names[2])
        .execute(&fixture.pool)
        .await
        .expect("使分片 2 心跳过期失败");
    let expired = send!(app, get_with("/readyz", &[]));
    let expired = assert_status!(expired, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        expired.json()["detail"],
        json!("推送 worker 不可用或心跳已过期")
    );

    insert_worker_heartbeat(&fixture.pool, &names[2], true).await;
    sqlx::query("DELETE FROM workers WHERE id = ?")
        .bind(&names[0])
        .execute(&fixture.pool)
        .await
        .expect("删除分片 0 心跳失败");
    let missing = send!(app, get_with("/readyz", &[]));
    let missing = assert_status!(missing, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        missing.json()["detail"],
        json!("推送 worker 不可用或心跳已过期")
    );

    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
}

#[actix_web::test]
async fn health_readyz_heartbeat_window_boundary() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let _queue = qbotmessager::services::queue::PushQueue::connect(fixture.pool.clone(), 1)
        .await
        .expect("初始化队列 workers 表失败");
    let names = qbotmessager::services::queue::all_worker_names(1);
    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
    sqlx::query(
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES (?, 'push', 'push', '', NOW() - INTERVAL 59 SECOND, NOW() - INTERVAL 10 MINUTE)",
    )
    .bind(&names[0])
    .execute(&fixture.pool)
    .await
    .expect("写入 59 秒前心跳失败");

    let app = app!(fixture.state.clone());
    let ready = send!(app, get_with("/readyz", &[]));
    let ready = assert_status!(ready, StatusCode::OK);
    assert_eq!(ready.json()["status"], json!("ok"));

    sqlx::query("UPDATE workers SET last_seen = NOW() - INTERVAL 61 SECOND WHERE id = ?")
        .bind(&names[0])
        .execute(&fixture.pool)
        .await
        .expect("写入 61 秒前心跳失败");
    let expired = send!(app, get_with("/readyz", &[]));
    let expired = assert_status!(expired, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        expired.json()["detail"],
        json!("推送 worker 不可用或心跳已过期")
    );

    for name in &names {
        sqlx::query("DELETE FROM workers WHERE id = ?")
            .bind(name)
            .execute(&fixture.pool)
            .await
            .expect("清理 worker 行失败");
    }
}

// ------------------------------------------------------------------- P1 回归

#[actix_web::test]
async fn settings_patch_rejects_malformed_and_non_object_bodies() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setjson").await;
    let auth = cookies(&admin_token);
    let cookie = format!("sid={admin_token}");
    let before = send!(app, get_with("/api/admin/settings", &auth));
    let before = assert_status!(before, StatusCode::OK).json();

    for payload in ["{broken", "[1,2]", "null", "\"text\"", "123", "true", ""] {
        let request = TestRequest::patch()
            .uri("/api/admin/settings")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header((header::COOKIE, cookie.clone()))
            .set_payload(payload)
            .to_request();
        let reply = call(&app, request).await;
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), "请求体必须是 JSON 对象", "{payload}");
    }

    let wrong_type = TestRequest::patch()
        .uri("/api/admin/settings")
        .insert_header((header::CONTENT_TYPE, "text/plain"))
        .insert_header((header::COOKIE, cookie.clone()))
        .set_payload("{}")
        .to_request();
    let reply = call(&app, wrong_type).await;
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "请求体必须是 JSON 对象");

    let missing_type = TestRequest::patch()
        .uri("/api/admin/settings")
        .insert_header((header::COOKIE, cookie))
        .set_payload("{}")
        .to_request();
    let reply = call(&app, missing_type).await;
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), "请求体必须是 JSON 对象");

    let after = send!(app, get_with("/api/admin/settings", &auth));
    assert_eq!(assert_status!(after, StatusCode::OK).json(), before);
}

#[actix_web::test]
async fn settings_wechat_contract_and_single_field_cross_validation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setwx").await;
    let auth = cookies(&admin_token);

    let payload = send!(app, get_with("/api/admin/settings", &auth));
    let payload = assert_status!(payload, StatusCode::OK).json();
    let version = find_setting(&payload, "wechat_ilink_channel_version");
    assert_eq!(version["kind"], json!("str"));
    assert_eq!(version["value"], json!("2.4.10"));
    assert_eq!(version["default"], json!("2.4.10"));
    assert_eq!(version["maximum"], json!(null));
    let limit = find_setting(&payload, "wechat_context_token_send_limit");
    assert_eq!(limit["value"], json!(10));
    assert_eq!(limit["default"], json!(10));
    assert_eq!(limit["minimum"].as_f64(), Some(1.0));
    assert_eq!(limit["maximum"].as_f64(), Some(100.0));
    assert!(
        limit["description"]
            .as_str()
            .unwrap_or_default()
            .contains("非官方承诺")
    );
    let reminder = find_setting(&payload, "wechat_context_token_reminder_at");
    assert_eq!(reminder["value"], json!(9));
    assert_eq!(reminder["default"], json!(9));
    assert_eq!(reminder["minimum"].as_f64(), Some(1.0));
    assert_eq!(reminder["maximum"].as_f64(), Some(100.0));
    let base_url = find_setting(&payload, "public_base_url");
    assert!(
        base_url["description"]
            .as_str()
            .unwrap_or_default()
            .contains("相对路径")
    );
    assert!(
        !base_url["description"]
            .as_str()
            .unwrap_or_default()
            .contains("Host 推导")
    );

    // 仅改一项时也要基于当前缓存值做跨字段校验。
    let only_limit = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"wechat_context_token_send_limit": 9}),
            &auth
        )
    );
    let only_limit = assert_status!(only_limit, StatusCode::BAD_REQUEST);
    assert!(only_limit.detail().contains("必须小于"));
    let only_reminder = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"wechat_context_token_reminder_at": 10}),
            &auth
        )
    );
    let only_reminder = assert_status!(only_reminder, StatusCode::BAD_REQUEST);
    assert!(only_reminder.detail().contains("必须小于"));

    for invalid in [
        json!({"wechat_ilink_channel_version": "2.4"}),
        json!({"wechat_ilink_channel_version": "3.0.1/hermes-1.2.0"}),
        json!({"register_enabled": "maybe"}),
    ] {
        let reply = send!(app, patch_json_with("/api/admin/settings", &invalid, &auth));
        assert_status!(reply, StatusCode::BAD_REQUEST);
    }
    let valid = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({
                "wechat_ilink_channel_version": "v2.5.1",
                "wechat_context_token_send_limit": 12,
                "wechat_context_token_reminder_at": 11
            }),
            &auth
        )
    );
    let valid = assert_status!(valid, StatusCode::OK).json();
    assert_eq!(
        find_setting(&valid, "wechat_ilink_channel_version")["value"],
        json!("v2.5.1")
    );
    assert_eq!(
        find_setting(&valid, "wechat_context_token_send_limit")["value"],
        json!(12)
    );
    sqlx::query(
        "DELETE FROM system_settings WHERE `key` IN \
         ('wechat_ilink_channel_version', 'wechat_context_token_send_limit', \
          'wechat_context_token_reminder_at')",
    )
    .execute(&fixture.pool)
    .await
    .expect("清理微信设置失败");
}

#[actix_web::test]
async fn settings_boolean_fields_reject_invalid_types_without_mutation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setbool").await;
    let auth = cookies(&admin_token);
    let keys = [
        "webhook_allow_query_token",
        "register_enabled",
        "cookie_secure",
        "passkey_require_uv",
    ];
    for key in keys {
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(&fixture.pool)
            .await
            .expect("清理布尔设置失败");
    }
    let before = send!(app, get_with("/api/admin/settings", &auth));
    let before = assert_status!(before, StatusCode::OK).json();
    let invalid_values = [
        json!("maybe"),
        json!(1),
        Value::Null,
        json!({"value": true}),
        json!([true]),
    ];
    for key in keys {
        for invalid in &invalid_values {
            let mut object = serde_json::Map::new();
            object.insert(key.to_string(), invalid.clone());
            let reply = send!(
                app,
                patch_json_with("/api/admin/settings", &Value::Object(object), &auth)
            );
            let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
            assert!(
                reply.detail().contains("必须是布尔值"),
                "{key} = {invalid}：{}",
                reply.detail()
            );
        }
    }
    let after = send!(app, get_with("/api/admin/settings", &auth));
    assert_eq!(assert_status!(after, StatusCode::OK).json(), before);
    for key in keys {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM system_settings WHERE `key` = ?",
        )
        .bind(key)
        .fetch_one(&fixture.pool)
        .await
        .expect("统计布尔设置行失败");
        assert_eq!(count, 0, "{key} 非法请求不得落库");
    }
}

#[actix_web::test]
async fn settings_wechat_boundaries_cross_field_and_channel_version_chars() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setwxbound").await;
    let auth = cookies(&admin_token);
    let keys = [
        "wechat_ilink_channel_version",
        "wechat_context_token_send_limit",
        "wechat_context_token_reminder_at",
    ];
    for key in keys {
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(&fixture.pool)
            .await
            .expect("清理微信设置失败");
    }
    let now = Utc::now().naive_utc();
    for (key, value) in [
        ("wechat_context_token_send_limit", "20"),
        ("wechat_context_token_reminder_at", "9"),
    ] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入微信基线设置失败");
    }
    fixture.apply_settings(json!({
        "wechat_context_token_send_limit": 20,
        "wechat_context_token_reminder_at": 9
    }));

    for body in [
        json!({"wechat_context_token_send_limit": 0}),
        json!({"wechat_context_token_send_limit": 101}),
        json!({"wechat_context_token_reminder_at": 0}),
        json!({"wechat_context_token_reminder_at": 101}),
        json!({"wechat_context_token_send_limit": 5, "wechat_context_token_reminder_at": 5}),
        json!({"wechat_context_token_send_limit": 5, "wechat_context_token_reminder_at": 0}),
        json!({"wechat_context_token_send_limit": 5}),
        json!({"wechat_context_token_reminder_at": 20}),
    ] {
        let reply = send!(app, patch_json_with("/api/admin/settings", &body, &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(!reply.detail().is_empty(), "{body}");
    }
    {
        let runtime = fixture.state.settings();
        assert_eq!(runtime.wechat_context_token_send_limit(), 20);
        assert_eq!(runtime.wechat_context_token_reminder_at(), 9);
        assert_eq!(
            runtime
                .source_of("wechat_context_token_send_limit")
                .as_str(),
            "database"
        );
    }
    assert_eq!(
        system_setting_value(&fixture.pool, "wechat_context_token_send_limit")
            .await
            .as_deref(),
        Some("20")
    );
    assert_eq!(
        system_setting_value(&fixture.pool, "wechat_context_token_reminder_at")
            .await
            .as_deref(),
        Some("9")
    );

    for (send_limit, reminder_at) in [(2_i64, 1_i64), (100, 99)] {
        let reply = send!(
            app,
            patch_json_with(
                "/api/admin/settings",
                &json!({
                    "wechat_context_token_send_limit": send_limit,
                    "wechat_context_token_reminder_at": reminder_at
                }),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::OK).json();
        assert_eq!(
            find_setting(&reply, "wechat_context_token_send_limit")["value"],
            json!(send_limit)
        );
        assert_eq!(
            find_setting(&reply, "wechat_context_token_reminder_at")["value"],
            json!(reminder_at)
        );
        assert_eq!(
            system_setting_value(&fixture.pool, "wechat_context_token_send_limit").await,
            Some(send_limit.to_string())
        );
        assert_eq!(
            system_setting_value(&fixture.pool, "wechat_context_token_reminder_at").await,
            Some(reminder_at.to_string())
        );
    }

    let boundary = "0000000002.0000000004.0000000010";
    assert_eq!(boundary.chars().count(), 32);
    let accepted = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"wechat_ilink_channel_version": boundary}),
            &auth
        )
    );
    let accepted = assert_status!(accepted, StatusCode::OK).json();
    assert_eq!(
        find_setting(&accepted, "wechat_ilink_channel_version")["value"],
        json!(boundary)
    );
    assert_eq!(
        system_setting_value(&fixture.pool, "wechat_ilink_channel_version")
            .await
            .as_deref(),
        Some(boundary)
    );

    let too_long = format!("{boundary}0");
    let rejected = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"wechat_ilink_channel_version": too_long}),
            &auth
        )
    );
    let rejected = assert_status!(rejected, StatusCode::BAD_REQUEST);
    assert!(
        rejected.detail().contains("不能超过 32"),
        "{}",
        rejected.detail()
    );

    for raw in ["", "   "] {
        let cleared = send!(
            app,
            patch_json_with(
                "/api/admin/settings",
                &json!({"wechat_ilink_channel_version": raw}),
                &auth
            )
        );
        let cleared = assert_status!(cleared, StatusCode::OK).json();
        assert_eq!(
            find_setting(&cleared, "wechat_ilink_channel_version")["value"],
            json!("")
        );
        assert_eq!(
            system_setting_value(&fixture.pool, "wechat_ilink_channel_version")
                .await
                .as_deref(),
            Some("")
        );
    }

    for key in keys {
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(&fixture.pool)
            .await
            .expect("清理微信设置失败");
    }
}

#[actix_web::test]
async fn settings_corrupted_secret_ciphertext_falls_back_without_failing_load() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let previous_smtp = system_setting_value(&fixture.pool, "smtp_password").await;
    let previous_qps = system_setting_value(&fixture.pool, "qq_qps").await;
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
         VALUES ('qq_qps', '7', ?, ?) \
         ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
    )
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("写入其他设置失败");
    let other_key = URL_SAFE.encode([7u8; 32]);
    let wrong_key_cipher = encrypt_secret("wrong-key-secret", Some(&other_key));

    for corrupted in ["enc1:broken".to_string(), wrong_key_cipher] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
             VALUES ('smtp_password', ?, ?, ?) \
             ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
        )
        .bind(&corrupted)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入损坏密文失败");

        let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
        runtime
            .load_readonly(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
            .await
            .expect("敏感项密文损坏不得中断整体加载");

        assert_eq!(runtime.qq_qps(), 7);
        assert_eq!(runtime.source_of("qq_qps").as_str(), "database");
        assert_eq!(runtime.smtp_password(), "");
        assert_eq!(runtime.source_of("smtp_password").as_str(), "database");
        let item = runtime
            .describe_groups()
            .into_iter()
            .flat_map(|group| group.items)
            .find(|item| item.key == "smtp_password")
            .expect("设置目录缺少 smtp_password");
        assert_eq!(item.value, json!(""));
        assert_eq!(item.has_value, Some(false));
    }

    restore_system_setting(&fixture.pool, "qq_qps", previous_qps.as_deref()).await;
    restore_system_setting(&fixture.pool, "smtp_password", previous_smtp.as_deref()).await;
}

#[actix_web::test]
async fn settings_patch_qq_host_enforces_allowed_hosts_for_default_and_custom_config() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "sethostallow").await;
    let auth = cookies(&admin_token);
    let previous = system_setting_value(&fixture.pool, "qq_host").await;
    sqlx::query("DELETE FROM system_settings WHERE `key` = 'qq_host'")
        .execute(&fixture.pool)
        .await
        .expect("清理 qq_host 设置失败");

    let rejected = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"qq_host": "https://other.bot.qq.com"}),
            &auth
        )
    );
    let rejected = assert_status!(rejected, StatusCode::BAD_REQUEST);
    assert!(
        rejected.detail().contains("不在允许的主机列表"),
        "{}",
        rejected.detail()
    );
    assert_eq!(fixture.state.settings().qq_host(), "https://api.bot.qq.com");
    assert!(
        system_setting_value(&fixture.pool, "qq_host")
            .await
            .is_none()
    );

    let mut config = fixture.state.config.as_ref().clone();
    config.qq_allowed_hosts = vec!["other.bot.qq.com".to_string()];
    let custom_state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(Some(fixture.fernet_key.clone())),
        fixture.state.http.clone(),
        None,
    ));
    let custom_app = app!(custom_state.clone());
    let accepted = send!(
        custom_app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"qq_host": "HTTPS://Other.Bot.QQ.COM:443/"}),
            &auth
        )
    );
    let accepted = assert_status!(accepted, StatusCode::OK).json();
    assert_eq!(
        find_setting(&accepted, "qq_host")["value"],
        json!("https://other.bot.qq.com")
    );
    assert_eq!(
        custom_state.settings().qq_host(),
        "https://other.bot.qq.com"
    );
    assert_eq!(
        system_setting_value(&fixture.pool, "qq_host")
            .await
            .as_deref(),
        Some("https://other.bot.qq.com")
    );

    let rejected_default = send!(
        custom_app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"qq_host": "https://api.bot.qq.com"}),
            &auth
        )
    );
    let rejected_default = assert_status!(rejected_default, StatusCode::BAD_REQUEST);
    assert!(
        rejected_default.detail().contains("不在允许的主机列表"),
        "{}",
        rejected_default.detail()
    );
    assert_eq!(
        custom_state.settings().qq_host(),
        "https://other.bot.qq.com"
    );
    assert_eq!(
        system_setting_value(&fixture.pool, "qq_host")
            .await
            .as_deref(),
        Some("https://other.bot.qq.com")
    );

    restore_system_setting(&fixture.pool, "qq_host", previous.as_deref()).await;
}

#[actix_web::test]
async fn settings_concurrent_patch_cannot_commit_invalid_cross_field_pair() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let (_admin, admin_token) = make_owner(&fixture, "setrace").await;
    let keys = [
        "wechat_context_token_send_limit",
        "wechat_context_token_reminder_at",
        "qq_qps",
        "qq_qpm",
    ];
    let now = Utc::now().naive_utc();
    for (key, value) in [
        ("wechat_context_token_send_limit", "20"),
        ("wechat_context_token_reminder_at", "9"),
        ("qq_qps", "5"),
        ("qq_qpm", "30"),
    ] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入并发基线设置失败");
    }
    fixture.apply_settings(json!({
        "wechat_context_token_send_limit": 20,
        "wechat_context_token_reminder_at": 9,
        "qq_qps": 5,
        "qq_qpm": 30
    }));

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定测试端口失败");
    let addr = listener.local_addr().expect("读取测试端口失败");
    let server_state = fixture.state.clone();
    let server = actix_web::HttpServer::new(move || {
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(server_state.clone()))
            .configure(qbotmessager::api::configure)
    })
    .workers(2)
    .listen(listener)
    .expect("监听测试端口失败")
    .run();
    let handle = server.handle();
    actix_web::rt::spawn(server);

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/api/admin/settings");
    let cookie = format!("sid={admin_token}");
    let first = json!({
        "wechat_context_token_send_limit": 10,
        "qq_qps": 6
    });
    let second = json!({
        "wechat_context_token_reminder_at": 15,
        "qq_qpm": 31
    });
    let (first_resp, second_resp) = tokio::join!(
        client
            .patch(&url)
            .header("Cookie", cookie.clone())
            .json(&first)
            .send(),
        client
            .patch(&url)
            .header("Cookie", cookie)
            .json(&second)
            .send()
    );
    let first_resp = first_resp.expect("发送第一个 PATCH 失败");
    let second_resp = second_resp.expect("发送第二个 PATCH 失败");
    let first_status = first_resp.status().as_u16();
    let second_status = second_resp.status().as_u16();
    let first_body: Value = first_resp.json().await.unwrap_or(Value::Null);
    let second_body: Value = second_resp.json().await.unwrap_or(Value::Null);
    let mut statuses = [first_status, second_status];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 400]);
    if first_status == 200 {
        assert!(
            second_body["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty())
        );
    } else {
        assert!(
            first_body["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty())
        );
    }
    // 成功方写入自己的两项；被拒请求的独立字段必须保持基线值。
    let expected = if first_status == 200 {
        [10_i64, 9, 6, 30]
    } else {
        [20, 15, 5, 31]
    };
    for (key, value) in keys.iter().zip(expected) {
        assert_eq!(
            system_setting_value(&fixture.pool, key).await,
            Some(value.to_string()),
            "数据库中的 {key} 应与成功请求一致"
        );
    }
    {
        let runtime = fixture.state.settings();
        assert_eq!(
            runtime
                .get("wechat_context_token_send_limit")
                .unwrap()
                .as_i64(),
            expected[0]
        );
        assert_eq!(
            runtime
                .get("wechat_context_token_reminder_at")
                .unwrap()
                .as_i64(),
            expected[1]
        );
        assert_eq!(runtime.get("qq_qps").unwrap().as_i64(), expected[2]);
        assert_eq!(runtime.get("qq_qpm").unwrap().as_i64(), expected[3]);
        assert_eq!(
            runtime.wechat_context_token_send_limit(),
            expected[0] as i32
        );
        assert_eq!(
            runtime.wechat_context_token_reminder_at(),
            expected[1] as i32
        );
        assert_eq!(runtime.qq_qps(), expected[2] as u32);
        assert_eq!(runtime.qq_qpm(), expected[3] as u32);
        assert!(
            runtime.wechat_context_token_reminder_at() < runtime.wechat_context_token_send_limit()
        );
    }
    handle.stop(true).await;

    sqlx::query(
        "DELETE FROM system_settings WHERE `key` IN \
         ('wechat_context_token_send_limit', 'wechat_context_token_reminder_at', \
          'qq_qps', 'qq_qpm')",
    )
    .execute(&fixture.pool)
    .await
    .expect("清理并发设置测试数据失败");
}

#[actix_web::test]
async fn settings_load_validates_qq_host_whitelist_and_invalid_values() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    for key in ["qq_host", "passkey_require_uv", "qq_qps"] {
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(&fixture.pool)
            .await
            .expect("清理设置失败");
    }

    // 环境变量导入也必须过白名单；语法合法但不在白名单的值直接忽略。
    unsafe {
        std::env::set_var("QQ_HOST", "https://other.bot.qq.com");
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await;
    unsafe {
        std::env::remove_var("QQ_HOST");
    }
    loaded.expect("环境变量导入校验失败");
    assert_eq!(runtime.qq_host(), "https://api.bot.qq.com");
    assert_eq!(runtime.source_of("qq_host").as_str(), "default");
    let stored_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_settings WHERE `key` = 'qq_host'",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(stored_count, 0);

    // 白名单配置允许的主机可以导入并写回规范形式。
    unsafe {
        std::env::set_var("QQ_HOST", "https://Other.Bot.QQ.Com:443/");
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    let loaded = runtime
        .load(&fixture.pool, &["other.bot.qq.com".to_string()])
        .await;
    unsafe {
        std::env::remove_var("QQ_HOST");
    }
    loaded.expect("合法环境变量导入失败");
    assert_eq!(runtime.qq_host(), "https://other.bot.qq.com");
    assert_eq!(runtime.source_of("qq_host").as_str(), "environment");
    let stored: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'qq_host'")
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored, "https://other.bot.qq.com");

    // 数据库非法值与白名单外主机：告警保留默认，但来源仍标记为 database。
    let now = Utc::now().naive_utc();
    for (key, value) in [
        ("qq_host", "https://evil.example.com"),
        ("passkey_require_uv", "maybe"),
        ("qq_qps", "abc"),
    ] {
        sqlx::query(
            "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("写入非法设置失败");
    }
    let mut runtime = RuntimeSettings::new(Some(fixture.fernet_key.clone()));
    runtime
        .load(&fixture.pool, &fixture.state.config.qq_allowed_hosts)
        .await
        .expect("加载非法设置失败");
    assert_eq!(runtime.qq_host(), "https://api.bot.qq.com");
    assert_eq!(runtime.source_of("qq_host").as_str(), "database");
    assert!(runtime.passkey_require_uv());
    assert_eq!(runtime.source_of("passkey_require_uv").as_str(), "database");
    assert_eq!(runtime.qq_qps(), 5);
    assert_eq!(runtime.source_of("qq_qps").as_str(), "database");

    for key in ["qq_host", "passkey_require_uv", "qq_qps"] {
        sqlx::query("DELETE FROM system_settings WHERE `key` = ?")
            .bind(key)
            .execute(&fixture.pool)
            .await
            .expect("清理设置失败");
    }
}

#[actix_web::test]
async fn settings_env_default_parses_register_enabled_strictly() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setenv").await;
    let auth = cookies(&admin_token);

    for (raw, expected) in [("yes", true), ("maybe", false)] {
        unsafe {
            std::env::set_var("REGISTER_ENABLED", raw);
        }
        let payload = send!(app, get_with("/api/admin/settings", &auth));
        let payload = assert_status!(payload, StatusCode::OK).json();
        unsafe {
            std::env::remove_var("REGISTER_ENABLED");
        }
        assert_eq!(payload["env_default"], json!(expected), "{raw}");
    }
}

#[actix_web::test]
async fn pagination_bounds_are_clamped_not_rejected() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "pageuser").await;
    let user_auth = cookies(&token);
    let (_admin, admin_token) = make_admin(&fixture, "pageadmin").await;
    let admin_auth = cookies(&admin_token);

    let deliveries = send!(app, get_with("/api/deliveries", &user_auth));
    let deliveries = assert_status!(deliveries, StatusCode::OK).json();
    assert_eq!(deliveries["page"], json!(1));
    assert_eq!(deliveries["page_size"], json!(20));
    let deliveries = send!(
        app,
        get_with("/api/deliveries?page=1&page_size=1000", &user_auth)
    );
    let deliveries = assert_status!(deliveries, StatusCode::OK).json();
    assert_eq!(deliveries["page_size"], json!(200));
    let deliveries = send!(
        app,
        get_with("/api/deliveries?page=0&page_size=0", &user_auth)
    );
    let deliveries = assert_status!(deliveries, StatusCode::OK).json();
    assert_eq!(deliveries["page"], json!(1));
    assert_eq!(deliveries["page_size"], json!(20));
    let deliveries = send!(
        app,
        get_with("/api/deliveries?page=-3&page_size=-7", &user_auth)
    );
    let deliveries = assert_status!(deliveries, StatusCode::OK).json();
    assert_eq!(deliveries["page"], json!(1));
    assert_eq!(deliveries["page_size"], json!(20));
    let deliveries = send!(
        app,
        get_with("/api/deliveries?page=10001&page_size=20", &user_auth)
    );
    let deliveries = assert_status!(deliveries, StatusCode::OK).json();
    assert_eq!(deliveries["page"], json!(10000));
    for uri in [
        "/api/deliveries?page=abc",
        "/api/deliveries?page_size=1.5",
        "/api/deliveries?page=99999999999999999999999",
    ] {
        let reply = send!(app, get_with(uri, &user_auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains("必须为整数"),
            "{uri}：{}",
            reply.detail()
        );
    }

    let audits = send!(app, get_with("/api/admin/audit", &admin_auth));
    let audits = assert_status!(audits, StatusCode::OK).json();
    assert_eq!(audits["page"], json!(1));
    assert_eq!(audits["page_size"], json!(50));
    let audits = send!(
        app,
        get_with("/api/admin/audit?page=1&page_size=1000", &admin_auth)
    );
    let audits = assert_status!(audits, StatusCode::OK).json();
    assert_eq!(audits["page_size"], json!(200));
    let audits = send!(
        app,
        get_with("/api/admin/audit?page=10001&page_size=0", &admin_auth)
    );
    let audits = assert_status!(audits, StatusCode::OK).json();
    assert_eq!(audits["page"], json!(10000));
    assert_eq!(audits["page_size"], json!(20));
    let audits = send!(
        app,
        get_with("/api/admin/audit?page=-2&page_size=-9", &admin_auth)
    );
    let audits = assert_status!(audits, StatusCode::OK).json();
    assert_eq!(audits["page"], json!(1));
    assert_eq!(audits["page_size"], json!(20));
    for uri in [
        "/api/admin/audit?page=abc",
        "/api/admin/audit?page_size=1.5",
        "/api/admin/audit?page=99999999999999999999999",
        "/api/admin/audit?actor_user_id=abc",
    ] {
        let reply = send!(app, get_with(uri, &admin_auth));
        let reply = assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            reply.detail().contains("必须为整数"),
            "{uri}：{}",
            reply.detail()
        );
    }
    let invalid_range = send!(
        app,
        get_with(
            "/api/admin/audit?since=2026-01-02T00:00:00Z&until=2026-01-01T00:00:00Z",
            &admin_auth
        )
    );
    let invalid_range = assert_status!(invalid_range, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid_range.detail().contains("since"));
    let equal_range = send!(
        app,
        get_with(
            "/api/admin/audit?since=2026-01-01T00:00:00Z&until=2026-01-01T00:00:00Z",
            &admin_auth
        )
    );
    let equal_range = assert_status!(equal_range, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(equal_range.detail().contains("since"));
}

#[actix_web::test]
async fn delivery_center_json_bodies_are_capped_at_128_kib() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "bodylimit").await;
    let auth = cookies(&token);
    let huge = "x".repeat(140 * 1024);
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/delivery-accounts",
            json!({"name": huge, "provider": "qq", "qq_appid": "a", "qq_app_secret": "b"}),
        ),
        (
            Method::POST,
            "/api/wechat-login-sessions/1/verify-code",
            json!({"verify_code": huge}),
        ),
        (Method::POST, "/api/recipients", json!({"name": huge})),
    ] {
        let reply = send!(app, request(method, uri, Some(&body), &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), "请求体过大", "{uri}");
    }
}

#[actix_web::test]
async fn delivery_account_qq_host_is_canonicalized_on_write() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user, token) = make_user(&fixture, "canonhost").await;
    let auth = cookies(&token);
    let appid = format!("canon-{}", fixture.prefix);

    let created = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "规范化账号",
                "provider": "qq",
                "qq_appid": appid,
                "qq_app_secret": "secret",
                "qq_host": "HTTPS://API.BOT.QQ.COM:443/"
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let account_id = created["id"].as_i64().expect("缺少账号 ID");
    let stored: String =
        sqlx::query_scalar("SELECT qq_host FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 QQ 主机失败");
    assert_eq!(stored, "https://api.bot.qq.com");

    let patched = send!(
        app,
        patch_json_with(
            &format!("/api/delivery-accounts/{account_id}"),
            &json!({"qq_host": "https://API.BOT.QQ.COM"}),
            &auth
        )
    );
    assert_status!(patched, StatusCode::OK);
    let stored: String =
        sqlx::query_scalar("SELECT qq_host FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 QQ 主机失败");
    assert_eq!(stored, "https://api.bot.qq.com");

    for invalid in ["https://api.bot.qq.com?", "https://api.bot.qq.com#"] {
        let reply = send!(
            app,
            patch_json_with(
                &format!("/api/delivery-accounts/{account_id}"),
                &json!({"qq_host": invalid}),
                &auth
            )
        );
        assert_status!(reply, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[actix_web::test]
async fn settings_patch_qq_host_is_stored_canonical() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_owner(&fixture, "setsethost").await;
    let auth = cookies(&admin_token);

    let patched = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"qq_host": "HTTPS://API.BOT.QQ.COM:443/"}),
            &auth
        )
    );
    let patched = assert_status!(patched, StatusCode::OK).json();
    assert_eq!(
        find_setting(&patched, "qq_host")["value"],
        json!("https://api.bot.qq.com")
    );
    let stored: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = 'qq_host'")
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 qq_host 设置失败");
    assert_eq!(stored, "https://api.bot.qq.com");
    sqlx::query("DELETE FROM system_settings WHERE `key` = 'qq_host'")
        .execute(&fixture.pool)
        .await
        .expect("清理 qq_host 设置失败");
}

#[actix_web::test]
async fn audit_insert_failure_does_not_block_business_writes() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (admin, admin_token) = make_owner(&fixture, "auditfail").await;
    let admin_auth = cookies(&admin_token);
    let (user, user_token) = make_user(&fixture, "auditfail-user").await;
    let user_auth = cookies(&user_token);
    let target = make_account(
        &fixture,
        "auditfail-target",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_ACTIVE,
    )
    .await;
    let audit_delete_target = make_account(
        &fixture,
        "auditfail-delete",
        Some(PASSWORD),
        ROLE_USER,
        STATUS_ACTIVE,
    )
    .await;
    let audit_count_before: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs WHERE actor_user_id IN (?, ?)",
    )
    .bind(admin.id)
    .bind(user.id)
    .fetch_one(&fixture.pool)
    .await
    .expect("统计审计日志数量失败");
    let audit_setting_key = "markdown_max_len";
    let previous_setting = system_setting_value(&fixture.pool, audit_setting_key).await;
    let revoke_code = format!("auditrevoke-{}", fixture.prefix);
    let revoke_invite_id = sqlx::query(
        "INSERT INTO invite_codes (code, max_uses, used_count, expires_at, created_by, created_at) \
         VALUES (?, 1, 0, NULL, NULL, ?)",
    )
    .bind(&revoke_code)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入待撤销邀请码失败")
    .last_insert_id() as i64;

    sqlx::raw_sql("DROP TRIGGER IF EXISTS fail_audit_insert")
        .execute(&fixture.pool)
        .await
        .expect("清理旧审计失败触发器失败");
    sqlx::raw_sql(
        "CREATE TRIGGER fail_audit_insert BEFORE INSERT ON admin_audit_logs \
         FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'audit write blocked'",
    )
    .execute(&fixture.pool)
    .await
    .expect("创建审计失败触发器失败");
    let mut trigger_guard = SqlCleanupGuard::new("DROP TRIGGER IF EXISTS fail_audit_insert");

    let invite = send!(
        app,
        post_json_with("/api/admin/invites", &json!({"max_uses": 1}), &admin_auth)
    );
    let renamed = format!("{}-renamed", fixture.prefix);
    let user_patch = send!(
        app,
        patch_json_with(
            &format!("/api/admin/users/{}", target.id),
            &json!({"name": renamed}),
            &admin_auth
        )
    );
    let account = send!(
        app,
        post_json_with(
            "/api/delivery-accounts",
            &json!({
                "name": "审计故障账号",
                "provider": "qq",
                "qq_appid": format!("auditfail-{}", fixture.prefix),
                "qq_app_secret": "auditfail-secret",
                "qq_host": "https://api.bot.qq.com",
            }),
            &user_auth
        )
    );
    let account = assert_status!(account, StatusCode::CREATED).json();
    let account_id = account["id"].as_i64().expect("账号响应缺少 id");
    let recipient = send!(
        app,
        post_json_with(
            "/api/recipients",
            &json!({"name": "审计故障接收人"}),
            &user_auth
        )
    );
    let recipient = assert_status!(recipient, StatusCode::CREATED).json();
    let recipient_id = recipient["id"].as_i64().expect("接收人响应缺少 id");
    let _binding_id = create_binding_row(
        &fixture,
        recipient_id,
        account_id,
        "qq",
        &format!("auditfail-openid-{}", fixture.prefix),
    )
    .await;
    let channel = send!(
        app,
        post_json_with(
            "/api/channels",
            &single_qq_channel_body("dingtalk", "审计故障", account_id, recipient_id),
            &user_auth
        )
    );
    let binding_delete = send!(
        app,
        delete_with(
            &format!("/api/recipients/{recipient_id}/bindings/qq/{account_id}"),
            &user_auth
        )
    );
    let slug = format!("{}-audit", fixture.prefix);
    let plugin_create = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": slug, "name": "审计故障插件"}),
            &admin_auth
        )
    );
    let plugin_delete = send!(
        app,
        delete_with(&format!("/api/admin/custom-plugins/{slug}"), &admin_auth)
    );
    let oauth_key = format!("audit{}", fixture.prefix);
    let oauth = send!(
        app,
        post_json_with(
            "/api/admin/oauth-providers",
            &json!({
                "key": oauth_key,
                "display_name": "审计故障提供方",
                "client_id": "auditfail-client",
                "client_secret": "auditfail-secret",
                "authorization_url": "https://auditfail.example.com/authorize",
                "token_url": "https://auditfail.example.com/token",
                "userinfo_url": "https://auditfail.example.com/userinfo",
            }),
            &admin_auth
        )
    );
    let source_delivery = create_delivery_row(&fixture, user.id, None, "partial", 1).await;
    let source_leg = create_leg_row(
        &fixture,
        source_delivery,
        user.id,
        account_id,
        "primary",
        "failed",
        1,
    )
    .await;
    create_target_row(
        &fixture,
        source_delivery,
        source_leg,
        "failed",
        &format!("auditfail-target-{}", fixture.prefix),
    )
    .await;
    let retry = send!(
        app,
        post_json_with(
            &format!("/api/deliveries/{source_delivery}/retry"),
            &json!({"retry_idempotency_key": format!("auditfail-retry-{}", fixture.prefix)}),
            &user_auth
        )
    );
    let setting_patch = send!(
        app,
        patch_json_with(
            "/api/admin/settings",
            &json!({"markdown_max_len": 4321}),
            &admin_auth
        )
    );
    let invite_revoke = send!(
        app,
        delete_with(
            &format!("/api/admin/invites/{revoke_invite_id}"),
            &admin_auth
        )
    );
    let user_delete = send!(
        app,
        delete_with(
            &format!("/api/admin/users/{}", audit_delete_target.id),
            &admin_auth
        )
    );

    trigger_guard.run(&fixture.pool).await;

    assert_status!(invite, StatusCode::CREATED);
    assert_status!(user_patch, StatusCode::OK);
    assert_status!(channel, StatusCode::CREATED);
    assert_status!(binding_delete, StatusCode::OK);
    assert_status!(plugin_create, StatusCode::CREATED);
    assert_status!(plugin_delete, StatusCode::OK);
    assert_status!(oauth, StatusCode::CREATED);
    let retry = assert_status!(retry, StatusCode::CREATED).json();
    let retry_id = retry["id"].as_i64().expect("重试响应缺少 id");
    let setting_patch = assert_status!(setting_patch, StatusCode::OK).json();
    assert_eq!(
        find_setting(&setting_patch, "markdown_max_len")["value"],
        json!(4321)
    );
    let invite_revoke = assert_status!(invite_revoke, StatusCode::OK);
    assert_eq!(invite_revoke.json(), json!({"ok": true}));
    let user_delete = assert_status!(user_delete, StatusCode::OK);
    assert_eq!(user_delete.json(), json!({"ok": true}));
    let deleted_user: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE id = ?")
        .bind(audit_delete_target.id)
        .fetch_optional(&fixture.pool)
        .await
        .expect("查询被删账号失败");
    assert!(deleted_user.is_none(), "审计写入失败不应阻断用户删除");

    let stored_name: String = sqlx::query_scalar("SELECT name FROM users WHERE id = ?")
        .bind(target.id)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询用户名称失败");
    assert_eq!(stored_name, renamed);
    let invite_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM invite_codes WHERE created_by = ?",
    )
    .bind(admin.id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询邀请码数量失败");
    assert_eq!(invite_count, 1);
    let channel_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM channels WHERE owner_user_id = ?")
            .bind(user.id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询通道数量失败");
    assert_eq!(channel_count, 1);
    let binding_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings WHERE recipient_id = ?",
    )
    .bind(recipient_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定数量失败");
    assert_eq!(binding_count, 0);
    let plugin_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM custom_plugins WHERE slug = ?")
            .bind(&slug)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询自定义插件数量失败");
    assert_eq!(plugin_count, 0);
    let oauth_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM oauth_providers WHERE `key` = ?")
            .bind(&oauth_key)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 OAuth 提供方数量失败");
    assert_eq!(oauth_count, 1);
    let retry_source: Option<i64> =
        sqlx::query_scalar("SELECT retry_of_delivery_id FROM deliveries WHERE id = ?")
            .bind(retry_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询重试来源失败");
    assert_eq!(retry_source, Some(source_delivery));
    let stored_setting: String =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = ?")
            .bind(audit_setting_key)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询改写后的设置失败");
    assert_eq!(stored_setting, "4321");
    assert_eq!(
        fixture
            .state
            .settings()
            .get(audit_setting_key)
            .unwrap()
            .as_i64(),
        4321
    );
    let stored_revoked_at: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM invite_codes WHERE id = ?")
            .bind(revoke_invite_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询邀请码撤销时间失败");
    assert!(stored_revoked_at.is_some(), "邀请码撤销必须已落库");
    let audit_count_after: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs WHERE actor_user_id IN (?, ?)",
    )
    .bind(admin.id)
    .bind(user.id)
    .fetch_one(&fixture.pool)
    .await
    .expect("统计审计日志数量失败");
    assert_eq!(
        audit_count_after, audit_count_before,
        "触发器应阻断所有审计写入"
    );
    restore_system_setting(
        &fixture.pool,
        audit_setting_key,
        previous_setting.as_deref(),
    )
    .await;
}

#[actix_web::test]
async fn custom_plugin_validation_boundaries_and_patch_guard() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_admin, admin_token) = make_admin(&fixture, "custombounds").await;
    let auth = cookies(&admin_token);
    let suffix = fixture.prefix.clone();

    // 空/空白 message_rules 路径与超限规则在创建与修改时均拒绝。
    let mut rules = json!({"title": "$"});
    let mut max_segments = 0usize;
    loop {
        let candidate = json!({"title": format!("${}", ".a".repeat(max_segments + 1))});
        if serde_json::to_vec(&candidate).unwrap().len() > custom::MESSAGE_RULES_MAX_BYTES {
            break;
        }
        max_segments += 1;
    }
    rules["title"] = json!(format!("${}", ".a".repeat(max_segments)));
    assert!(serde_json::to_vec(&rules).unwrap().len() <= custom::MESSAGE_RULES_MAX_BYTES);
    let too_big_rules = json!({"title": format!("${}", ".a".repeat(max_segments + 1))});
    for (rules_value, detail) in [
        (
            json!({"title": ""}),
            "字段映射 title 的路径不合法，应形如 $.a.b".to_string(),
        ),
        (
            json!({"title": "   "}),
            "字段映射 title 的路径不合法，应形如 $.a.b".to_string(),
        ),
        (too_big_rules.clone(), "字段映射不能超过 8 KiB".to_string()),
    ] {
        let reply = send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({"slug": format!("{suffix}-badrules"), "name": "坏规则", "message_rules": rules_value}),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), detail);
    }

    // 请求头：空项/大小写重复不占名额，非法名称拒绝，16 个上限边界。
    let invalid_header = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": format!("{suffix}-badheader"),
                "name": "坏请求头",
                "delivery_headers": ["Bad Header"],
            }),
            &auth
        )
    );
    let invalid_header = assert_status!(invalid_header, StatusCode::BAD_REQUEST);
    assert_eq!(invalid_header.detail(), "请求头名不合法：Bad Header");
    let long_header = format!("X-{}", "a".repeat(127));
    assert_eq!(long_header.len(), 129);
    let long_header_reply = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": format!("{suffix}-longheader"),
                "name": "超长请求头",
                "delivery_headers": [long_header],
            }),
            &auth
        )
    );
    let long_header_reply = assert_status!(long_header_reply, StatusCode::BAD_REQUEST);
    assert!(
        long_header_reply.detail().starts_with("请求头名不合法："),
        "{}",
        long_header_reply.detail()
    );
    let max_header = format!("X-{}", "A".repeat(126));
    assert_eq!(max_header.len(), 128);
    // 输入 17 项（含大小写重复），规范化后恰好 16 个不同请求头。
    let mut headers_16: Vec<String> = (0..15).map(|index| format!("X-H{index}")).collect();
    headers_16.push("x-h0".to_string());
    headers_16.push(max_header.clone());
    let base_slug = format!("{suffix}-base");
    let created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": base_slug,
                "name": "边界基础",
                "description": "d",
                "body_limit": 1024,
                "delivery_headers": headers_16,
            }),
            &auth
        )
    );
    let created = assert_status!(created, StatusCode::CREATED).json();
    let created_headers = created["delivery_headers"].as_array().unwrap();
    assert_eq!(created_headers.len(), 16);
    assert_eq!(
        created_headers.last(),
        Some(&json!(max_header)),
        "128 字符请求头可保存，大小写重复已去重"
    );
    let over_headers: Vec<String> = (0..17).map(|index| format!("X-Over-{index}")).collect();
    let over = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": format!("{suffix}-overheaders"),
                "name": "过多请求头",
                "delivery_headers": over_headers,
            }),
            &auth
        )
    );
    let over = assert_status!(over, StatusCode::BAD_REQUEST);
    assert_eq!(over.detail(), "识别请求头最多 16 个");

    // 名称/说明长度边界与空白名称。
    let blank_name = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": format!("{suffix}-blankname"), "name": "   "}),
            &auth
        )
    );
    let blank_name = assert_status!(blank_name, StatusCode::BAD_REQUEST);
    assert_eq!(blank_name.detail(), "插件名称至少 1 个字符");
    let long_name = "名".repeat(129);
    let long_name_reply = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": format!("{suffix}-longname"), "name": long_name}),
            &auth
        )
    );
    let long_name_reply = assert_status!(long_name_reply, StatusCode::BAD_REQUEST);
    assert_eq!(long_name_reply.detail(), "插件名称最长 128 个字符");
    let long_desc_reply = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({
                "slug": format!("{suffix}-longdesc"),
                "name": "超长说明",
                "description": "d".repeat(513),
            }),
            &auth
        )
    );
    let long_desc_reply = assert_status!(long_desc_reply, StatusCode::BAD_REQUEST);
    assert_eq!(long_desc_reply.detail(), "插件说明最长 512 个字符");

    let base_uri = format!("/api/admin/custom-plugins/{base_slug}");
    let boundary_patch = send!(
        app,
        patch_json_with(
            &base_uri,
            &json!({
                "name": "名".repeat(128),
                "description": "d".repeat(512),
                "message_rules": rules,
            }),
            &auth
        )
    );
    let boundary_patch = assert_status!(boundary_patch, StatusCode::OK).json();
    assert_eq!(
        boundary_patch["name"]
            .as_str()
            .expect("名称应为字符串")
            .chars()
            .count(),
        128
    );
    assert_eq!(
        boundary_patch["description"]
            .as_str()
            .expect("说明应为字符串")
            .chars()
            .count(),
        512
    );
    assert!(boundary_patch["message_rules"]["title"].is_string());

    for (body, detail) in [
        (
            json!({"name": "名".repeat(129)}),
            "插件名称最长 128 个字符".to_string(),
        ),
        (
            json!({"description": "d".repeat(513)}),
            "插件说明最长 512 个字符".to_string(),
        ),
        (json!({"name": "   "}), "插件名称至少 1 个字符".to_string()),
        (
            json!({"message_rules": {"title": ""}}),
            "字段映射 title 的路径不合法，应形如 $.a.b".to_string(),
        ),
        (
            json!({"message_rules": too_big_rules}),
            "字段映射不能超过 8 KiB".to_string(),
        ),
        (
            json!({"delivery_headers": ["Bad Header"]}),
            "请求头名不合法：Bad Header".to_string(),
        ),
    ] {
        let reply = send!(app, patch_json_with(&base_uri, &body, &auth));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), detail);
    }

    // 空 message_rules 对象允许保存，表示整包原文投递。
    let empty_rules = send!(
        app,
        patch_json_with(&base_uri, &json!({"message_rules": {}}), &auth)
    );
    let empty_rules = assert_status!(empty_rules, StatusCode::OK).json();
    assert_eq!(empty_rules["message_rules"], json!({}));

    // body_limit 边界、0 清除覆盖与 PATCH 省略保持。
    let limit_error = "请求体上限需在 1024 到 10485760 字节之间；0 表示清除覆盖";
    for value in [1023_i64, 10_485_761] {
        let reply = send!(
            app,
            post_json_with(
                "/api/admin/custom-plugins",
                &json!({"slug": format!("{suffix}-limit-{value}"), "name": "非法上限", "body_limit": value}),
                &auth
            )
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), limit_error);
        let reply = send!(
            app,
            patch_json_with(&base_uri, &json!({"body_limit": value}), &auth)
        );
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert_eq!(reply.detail(), limit_error);
    }
    let max_limit = send!(
        app,
        patch_json_with(&base_uri, &json!({"body_limit": 10_485_760_i64}), &auth)
    );
    let max_limit = assert_status!(max_limit, StatusCode::OK).json();
    assert_eq!(max_limit["body_limit"], json!(10_485_760_i64));
    let kept = send!(
        app,
        patch_json_with(&base_uri, &json!({"description": "只改说明"}), &auth)
    );
    let kept = assert_status!(kept, StatusCode::OK).json();
    assert_eq!(
        kept["body_limit"],
        json!(10_485_760_i64),
        "PATCH 省略 body_limit 时保持原值"
    );
    let cleared = send!(
        app,
        patch_json_with(&base_uri, &json!({"body_limit": 0}), &auth)
    );
    let cleared = assert_status!(cleared, StatusCode::OK).json();
    assert!(cleared["body_limit"].is_null(), "body_limit=0 清除覆盖");
    let min_limit = send!(
        app,
        patch_json_with(&base_uri, &json!({"body_limit": 1024}), &auth)
    );
    let min_limit = assert_status!(min_limit, StatusCode::OK).json();
    assert_eq!(min_limit["body_limit"], json!(1024));

    // 重复 slug、未知插件、自定义插件前缀的通用 PATCH 入口。
    let duplicate = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": base_slug, "name": "重复"}),
            &auth
        )
    );
    let duplicate = assert_status!(duplicate, StatusCode::CONFLICT);
    assert_eq!(duplicate.detail(), "slug 已存在");
    let missing = send!(
        app,
        patch_json_with(
            &format!("/api/admin/custom-plugins/{suffix}-missing"),
            &json!({"name": "不存在"}),
            &auth
        )
    );
    let missing = assert_status!(missing, StatusCode::NOT_FOUND);
    assert_eq!(missing.detail(), "自定义插件不存在");
    let generic_patch = send!(
        app,
        patch_json_with(
            &format!("/api/admin/plugins/custom-{base_slug}"),
            &json!({"enabled": false}),
            &auth
        )
    );
    let generic_patch = assert_status!(generic_patch, StatusCode::BAD_REQUEST);
    assert_eq!(generic_patch.detail(), "自定义插件请通过自定义插件接口启停");

    // 创建时同样接受 0 表示不覆盖，以及 body_limit 最小值/最大值边界。
    let min_created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": format!("{suffix}-min-limit"), "name": "最小上限", "body_limit": 1024}),
            &auth
        )
    );
    let min_created = assert_status!(min_created, StatusCode::CREATED);
    assert_eq!(min_created.json()["body_limit"], json!(1024));
    let max_created = send!(
        app,
        post_json_with(
            "/api/admin/custom-plugins",
            &json!({"slug": format!("{suffix}-max-limit"), "name": "最大上限", "body_limit": 10_485_760_i64}),
            &auth
        )
    );
    let max_created = assert_status!(max_created, StatusCode::CREATED);
    assert_eq!(max_created.json()["body_limit"], json!(10_485_760_i64));

    for slug in [
        base_slug,
        format!("{suffix}-min-limit"),
        format!("{suffix}-max-limit"),
    ] {
        assert_status!(
            send!(
                app,
                delete_with(&format!("/api/admin/custom-plugins/{slug}"), &auth)
            ),
            StatusCode::OK
        );
    }
}
