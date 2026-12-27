//! Webhook / Markdown 渲染 / 消息体转换集成测试。
//!
//! 覆盖范围：通道鉴权与投递去重、四类钩子适配器解析、Markdown 清洗与
//! 渲染降级、投递结果写入与频控。
//!
//! 驱动方式：`actix_web::test::init_service` + `TestRequest`，数据库为真实 MySQL。
//! 出站 QQ 请求改为本进程内的 Actix mock（`127.0.0.1:0`），机器人 `qq_host`
//! 直接指向 mock，从而不触达真实 QQ 接口。进程内只执行一次 `sqlx::migrate!`，
//! 并用全局互斥锁串行化数据库 / 运行期设置相关用例；每个用例使用随机前缀。
//!
//! 队列去重键存于 MySQL `jobs.idempotency_key`（varchar(36)），由
//! `leg_dedupe_key(delivery_id, leg_id)` 生成。

mod common;

use std::collections::HashMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use actix_web::body::MessageBody;
use actix_web::dev::{ServerHandle, Service, ServiceResponse};
use actix_web::http::header;
use actix_web::http::{Method, StatusCode};
use actix_web::test::{self, TestRequest};
use actix_web::{App, HttpServer, web};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::Utc;
use hmac::{Hmac, Mac};
use qbotmessager::adapters::{
    Adapter, AdapterError, DingTalkAdapter, FMT_MARKDOWN, FMT_TEXT, FeishuAdapter, GitHubAdapter,
    UnifiedMessage, WeComAdapter,
};
use qbotmessager::auth::sessions;
use qbotmessager::config::{AppMode, Config};
use qbotmessager::crypto::{encrypt_secret, hash_token};
use qbotmessager::db::queries;
use qbotmessager::markdown::{degrade_tables, sanitize_markdown, sanitize_text};
use qbotmessager::plugins::custom;
use qbotmessager::renderer::{MSG_TYPE_MARKDOWN, MSG_TYPE_TEXT, render_qq, render_qq_with_limits};
use qbotmessager::services::delivery::domain::Provider;
use qbotmessager::services::delivery::job::DeliveryLegJob;
use qbotmessager::services::delivery::queue_ops::redispatch_ready_legs;
use qbotmessager::services::delivery::runner::execute_leg;
use qbotmessager::services::queue::{PushQueue, QueueError, leg_dedupe_key};
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

/// 进程内串行化：运行期设置与队列内容都是共享状态。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 进程内只执行一次迁移，避免并发 DDL 冲突。
static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_webhook".to_string()
        });
    // 库名固定为本套件的库：与其它套件隔离，避免并跑时互相清库。
    common::with_database(&url, "qbot_test_webhook")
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

// ----------------------------------------------------------------------- mock QQ

#[derive(Debug, Clone)]
struct MockCall {
    target: String,
    body: Value,
}

#[derive(Debug, Clone)]
struct MockFailure {
    code: String,
    message: String,
}

#[derive(Default)]
struct TokenGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Default)]
struct MockQqState {
    calls: Mutex<Vec<MockCall>>,
    failures: Mutex<HashMap<String, MockFailure>>,
    token_calls: AtomicUsize,
    token_gate: Mutex<Option<Arc<TokenGate>>>,
}

impl MockQqState {
    fn calls(&self) -> Vec<MockCall> {
        self.calls.lock().unwrap().clone()
    }

    fn fail(&self, target: &str, code: &str, message: &str) {
        self.failures.lock().unwrap().insert(
            target.to_string(),
            MockFailure {
                code: code.to_string(),
                message: message.to_string(),
            },
        );
    }

    fn clear_failures(&self) {
        self.failures.lock().unwrap().clear();
    }
}

/// 本进程内的 QQ 接口替身。
struct MockQq {
    base_url: String,
    state: Arc<MockQqState>,
    handle: Option<ServerHandle>,
}

impl MockQq {
    fn start() -> Self {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定 mock QQ 端口失败");
        let addr = listener.local_addr().expect("读取 mock QQ 地址失败");
        let state = Arc::new(MockQqState::default());
        let factory_state = state.clone();
        let server = HttpServer::new(move || {
            App::new()
                .app_data(web::Data::from(factory_state.clone()))
                .route("/app/getAppAccessToken", web::post().to(mock_token))
                .route("/v2/{kind}/{id}/messages", web::post().to(mock_message))
        })
        .workers(1)
        .listen(listener)
        .expect("启动 mock QQ 服务失败")
        .run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        Self {
            base_url: format!("http://{addr}"),
            state,
            handle: Some(handle),
        }
    }

    fn calls(&self) -> Vec<MockCall> {
        self.state.calls()
    }

    fn fail(&self, target: &str, code: &str, message: &str) {
        self.state.fail(target, code, message);
    }

    fn clear_failures(&self) {
        self.state.clear_failures();
    }
}

impl Drop for MockQq {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // 命令在调用时同步发出，返回的 future 无需再等待。
            drop(handle.stop(false));
        }
    }
}

async fn mock_token(state: web::Data<MockQqState>) -> actix_web::HttpResponse {
    state.token_calls.fetch_add(1, Ordering::SeqCst);
    let gate = state.token_gate.lock().unwrap().take();
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    actix_web::HttpResponse::Ok().json(json!({
        "access_token": "mock-token",
        "expires_in": 7200,
    }))
}

async fn mock_message(
    path: web::Path<(String, String)>,
    body: web::Json<Value>,
    state: web::Data<MockQqState>,
) -> actix_web::HttpResponse {
    let (kind, id) = path.into_inner();
    let prefix = if kind == "groups" { "group" } else { "user" };
    let target = format!("{prefix}:{id}");
    state.calls.lock().unwrap().push(MockCall {
        target: target.clone(),
        body: body.into_inner(),
    });
    let failure = state.failures.lock().unwrap().get(&target).cloned();
    match failure {
        Some(failure) => actix_web::HttpResponse::BadRequest().json(json!({
            "code": failure.code,
            "message": failure.message,
        })),
        None => actix_web::HttpResponse::Ok().json(json!({"id": "msg-stub"})),
    }
}

// --------------------------------------------------------------------------- 夹具

struct Fixture {
    pool: MySqlPool,
    state: Arc<AppState>,
    prefix: String,
    fernet_key: String,
    mock: MockQq,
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

async fn setup_with_mode_and_queue(
    app_mode: AppMode,
    max_pending: Option<usize>,
    max_pending_per_user: usize,
) -> Fixture {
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
        app_mode,
        worker_shards: 1,
        worker_shard_indices: vec![0],
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 2,
    };
    let mut runtime = RuntimeSettings::new(Some(fernet_key.clone()));
    let queue = match max_pending {
        Some(max_pending) => {
            let changes = json!({
                "push_queue_max": max_pending,
                "push_queue_max_per_user": max_pending_per_user,
            });
            let values = runtime
                .validate(changes.as_object().expect("队列上限设置必须是对象"))
                .expect("测试队列上限设置必须合法");
            runtime.apply(&values);
            Some(Arc::new(
                PushQueue::connect(pool.clone(), 1)
                    .await
                    .expect("连接推送队列失败"),
            ))
        }
        None => None,
    };
    let http = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .build()
        .expect("构造 HTTP 客户端失败");
    let mock = MockQq::start();
    let state = Arc::new(AppState::new(
        pool.clone(),
        Arc::new(config),
        runtime,
        http,
        queue,
    ));
    Fixture {
        pool,
        state,
        prefix: format!("wh{}", uuid::Uuid::new_v4().simple()),
        fernet_key,
        mock,
    }
}

async fn setup_with_queue_limits(
    max_pending: Option<usize>,
    max_pending_per_user: usize,
) -> Fixture {
    setup_with_mode_and_queue(AppMode::All, max_pending, max_pending_per_user).await
}

async fn setup_with_queue(max_pending: Option<usize>) -> Fixture {
    setup_with_queue_limits(max_pending, 20).await
}

async fn setup() -> Fixture {
    setup_with_queue(None).await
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
}

async fn call<S, R, B, E>(app: &S, request: R) -> Reply
where
    S: Service<R, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: Debug,
{
    let response = test::call_service(app, request).await;
    let status = response.status();
    let body = test::read_body(response).await.to_vec();
    Reply { status, body }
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

fn json_request(uri: &str, body: &Value) -> TestRequest {
    TestRequest::default()
        .method(Method::POST)
        .uri(uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .set_payload(body.to_string())
}

fn webhook_request(uri: &str, body: &Value, token: &str) -> TestRequest {
    json_request(uri, body).insert_header(("X-Webhook-Token", token))
}

fn raw_request(uri: &str, body: Vec<u8>, token: &str) -> TestRequest {
    TestRequest::default()
        .method(Method::POST)
        .uri(uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token))
        .set_payload(body)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn signature_bytes(secret: &str, raw: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(raw);
    format!("sha256={}", hex_lower(&mac.finalize().into_bytes()))
}

fn signature(secret: &str, body: &Value) -> String {
    signature_bytes(
        secret,
        &serde_json::to_vec(body).expect("序列化 GitHub 负载失败"),
    )
}

fn github_request(
    path_token: &str,
    event: &str,
    body: &Value,
    signature: Option<&str>,
) -> TestRequest {
    let mut request = TestRequest::default()
        .method(Method::POST)
        .uri(&format!("/webhook/github/{path_token}"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-GitHub-Event", event))
        .set_payload(serde_json::to_vec(body).expect("序列化 GitHub 负载失败"));
    if let Some(signature) = signature {
        request = request.insert_header(("X-Hub-Signature-256", signature));
    }
    request
}

fn github_request_with_delivery(
    path_token: &str,
    event: &str,
    delivery_id: &str,
    body: &Value,
    signature: &str,
) -> TestRequest {
    github_request(path_token, event, body, Some(signature))
        .insert_header(("X-GitHub-Delivery", delivery_id))
}

fn custom_signed_request(
    uri: &str,
    body: &Value,
    token: &str,
    secret: &str,
    timestamp: &str,
    nonce: &str,
) -> TestRequest {
    let raw = serde_json::to_vec(body).expect("序列化自定义 Webhook 失败");
    let body_hash = Sha256::digest(&raw);
    let canonical = format!(
        "POST\n{uri}\n{timestamp}\n{nonce}\n{}",
        hex_lower(&body_hash)
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(canonical.as_bytes());
    let signature = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
    TestRequest::default()
        .method(Method::POST)
        .uri(uri)
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token))
        .insert_header((custom::TIMESTAMP_HEADER, timestamp))
        .insert_header((custom::NONCE_HEADER, nonce))
        .insert_header((custom::SIGNATURE_HEADER, signature))
        .set_payload(raw)
}

// --------------------------------------------------------------------------- 数据

async fn make_user(fixture: &Fixture) -> i64 {
    let email = format!("{}@example.com", fixture.prefix);
    let name = fixture.prefix.clone();
    sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(&email)
    .bind(&name)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入测试账号失败")
    .last_insert_id() as i64
}

#[derive(Clone, Copy)]
struct TestBot {
    account_id: i64,
    group_openid: Option<&'static str>,
}

async fn make_bot(
    fixture: &Fixture,
    owner_user_id: i64,
    openids: &[&'static str],
    group: Option<&'static str>,
) -> TestBot {
    let secret = encrypt_secret("test-app-secret", Some(&fixture.fernet_key));
    let now = Utc::now().naive_utc();
    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'qq', TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(format!("{}-account", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入测试投递账号失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO qq_accounts \
         (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(account_id)
    .bind(format!("{}-app", fixture.prefix))
    .bind(&secret)
    .bind(fixture.mock.base_url.clone())
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入测试 QQ 账号失败");
    for (index, openid) in openids.iter().enumerate() {
        let recipient_id = sqlx::query(
            "INSERT INTO recipients \
             (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, TRUE, ?, ?)",
        )
        .bind(owner_user_id)
        .bind(format!("{}-recipient-{account_id}-{index}", fixture.prefix))
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("插入测试接收人失败")
        .last_insert_id() as i64;
        sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              created_at, updated_at) VALUES (?, ?, 'qq', ?, ?, ?, ?)",
        )
        .bind(recipient_id)
        .bind(account_id)
        .bind(encrypt_secret(openid, Some(&fixture.fernet_key)))
        .bind(hash_token(openid))
        .bind(now)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("插入测试 QQ 绑定失败");
    }
    TestBot {
        account_id,
        group_openid: group,
    }
}

/// 创建通道；GitHub 通道同时生成签名密钥并加密存入 `extra`。
async fn make_channel(
    fixture: &Fixture,
    bot: TestBot,
    hook_type: &str,
) -> (i64, String, Option<String>) {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let owner_user_id: i64 =
        sqlx::query_scalar("SELECT owner_user_id FROM delivery_accounts WHERE id = ?")
            .bind(bot.account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询测试投递账号所有者失败");
    let (extra, secret) = if hook_type == "github" {
        let plain = uuid::Uuid::new_v4().simple().to_string();
        let cipher = encrypt_secret(&plain, Some(&fixture.fernet_key));
        (Some(json!({"secret_cipher": cipher})), Some(plain))
    } else {
        (None, None)
    };
    let id = sqlx::query(
        "INSERT INTO channels (owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, created_at) \
         VALUES (?, ?, '集成测试', ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(hook_type)
    .bind(sessions::hash_token(&token))
    .bind(extra)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入测试通道失败")
    .last_insert_id() as i64;
    link_channel_to_bot(fixture, id, bot).await;
    (id, token, secret)
}

async fn make_token_only_channel(
    fixture: &Fixture,
    bot: TestBot,
    hook_type: &str,
) -> (i64, String) {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let owner_user_id: i64 =
        sqlx::query_scalar("SELECT owner_user_id FROM delivery_accounts WHERE id = ?")
            .bind(bot.account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询测试投递账号所有者失败");
    let id = sqlx::query(
        "INSERT INTO channels (owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, created_at) \
         VALUES (?, ?, '仅 Token 集成测试', ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(hook_type)
    .bind(sessions::hash_token(&token))
    .bind(json!({"auth_mode": "token"}))
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入 token-only 通道失败")
    .last_insert_id() as i64;
    link_channel_to_bot(fixture, id, bot).await;
    (id, token)
}

/// 把测试投递账号、接收人和群目标挂到通道上。
async fn link_channel_to_bot(fixture: &Fixture, channel_id: i64, bot: TestBot) {
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO channel_destinations \
         (channel_id, provider, delivery_account_id, created_at, updated_at) \
         VALUES (?, 'qq', ?, ?, ?)",
    )
    .bind(channel_id)
    .bind(bot.account_id)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入测试通道账号失败");
    sqlx::query(
        "INSERT INTO channel_targets \
         (channel_id, provider, target_kind, recipient_id, qq_group_openid, created_at) \
         SELECT ?, 'both', 'recipient', b.recipient_id, NULL, ? \
         FROM recipient_bindings b WHERE b.delivery_account_id = ? AND b.provider = 'qq'",
    )
    .bind(channel_id)
    .bind(now)
    .bind(bot.account_id)
    .execute(&fixture.pool)
    .await
    .expect("插入测试通道接收人失败");
    if let Some(group) = bot.group_openid {
        sqlx::query(
            "INSERT INTO channel_targets \
             (channel_id, provider, target_kind, recipient_id, qq_group_openid, created_at) \
             VALUES (?, 'qq', 'qq_group', NULL, ?, ?)",
        )
        .bind(channel_id)
        .bind(group)
        .bind(now)
        .execute(&fixture.pool)
        .await
        .expect("插入测试通道群目标失败");
    }
}

async fn link_wechat_destination(fixture: &Fixture, channel_id: i64, bot: TestBot) {
    let now = Utc::now().naive_utc();
    let owner_user_id: i64 =
        sqlx::query_scalar("SELECT owner_user_id FROM delivery_accounts WHERE id = ?")
            .bind(bot.account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 QQ 测试账号所有者失败");
    let recipient_id: i64 = sqlx::query_scalar(
        "SELECT recipient_id FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'qq' ORDER BY id LIMIT 1",
    )
    .bind(bot.account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询 QQ 测试接收人失败");

    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(format!("{}-wechat", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入微信测试投递账号失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, bot_token, poller_state, login_state, \
          created_at, updated_at) \
         VALUES (?, ?, ?, 'running', 'active', ?, ?)",
    )
    .bind(account_id)
    .bind(format!("{}-ilink", fixture.prefix))
    .bind(encrypt_secret("test-bot-token", Some(&fixture.fernet_key)))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入微信测试账号配置失败");

    let platform_user_id = format!("wx-{}-{recipient_id}", fixture.prefix);
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          created_at, updated_at) VALUES (?, ?, 'wechat_ilink', ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(account_id)
    .bind(encrypt_secret(&platform_user_id, Some(&fixture.fernet_key)))
    .bind(hash_token(&platform_user_id))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入微信测试绑定失败");
    sqlx::query(
        "INSERT INTO channel_destinations \
         (channel_id, provider, delivery_account_id, created_at, updated_at) \
         VALUES (?, 'wechat_ilink', ?, ?, ?)",
    )
    .bind(channel_id)
    .bind(account_id)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入微信测试通道账号失败");
}

async fn make_snapshot_qq_account(
    fixture: &Fixture,
    owner_user_id: i64,
    appid: &str,
    enabled: bool,
) -> i64 {
    let now = Utc::now().naive_utc();
    let account_id = queries::delivery_accounts::insert(
        &fixture.pool,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id,
            name: &format!("{appid}-account"),
            provider: "qq",
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入投递账号失败");
    queries::qq_accounts::insert(
        &fixture.pool,
        &queries::qq_accounts::NewQqAccount {
            delivery_account_id: account_id,
            qq_appid: appid,
            qq_app_secret: &encrypt_secret("snapshot-secret", Some(&fixture.fernet_key)),
            qq_host: &fixture.mock.base_url,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入 QQ 账号失败");
    account_id
}

async fn make_snapshot_recipient(fixture: &Fixture, owner_user_id: i64, name: &str) -> i64 {
    let now = Utc::now().naive_utc();
    queries::recipients::insert(
        &fixture.pool,
        &queries::recipients::NewRecipient {
            owner_user_id,
            name,
            enabled: true,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入接收人失败")
}

async fn make_snapshot_binding(
    fixture: &Fixture,
    recipient_id: i64,
    account_id: i64,
    identity: &str,
) {
    let now = Utc::now().naive_utc();
    queries::recipient_bindings::insert(
        &fixture.pool,
        &queries::recipient_bindings::NewRecipientBinding {
            recipient_id,
            delivery_account_id: account_id,
            provider: "qq",
            platform_user_id: &encrypt_secret(identity, Some(&fixture.fernet_key)),
            platform_user_hash: &hash_token(identity),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入接收人绑定失败");
}

async fn make_snapshot_channel(
    fixture: &Fixture,
    owner_user_id: i64,
    account_id: i64,
    recipient_id: Option<i64>,
) -> (i64, String) {
    make_snapshot_channel_for_provider(fixture, owner_user_id, "qq", account_id, recipient_id).await
}

async fn make_snapshot_channel_for_provider(
    fixture: &Fixture,
    owner_user_id: i64,
    provider: &str,
    account_id: i64,
    recipient_id: Option<i64>,
) -> (i64, String) {
    let now = Utc::now().naive_utc();
    let token = format!(
        "{}-snapshot-{}",
        fixture.prefix,
        uuid::Uuid::new_v4().simple()
    );
    let extra = json!({"auth_mode": "token"});
    let channel_id = queries::channels::insert(
        &fixture.pool,
        &queries::channels::NewChannel {
            owner_user_id,
            hook_type: "dingtalk",
            push_source: "业务消息",
            webhook_token_hash: &sessions::hash_token(&token),
            enabled: true,
            extra: Some(&extra),
            mode: "single",
            primary_provider: None,
            wechat_pending_ttl_seconds: 3600,
            created_at: now,
        },
    )
    .await
    .expect("插入快照通道失败");
    queries::channel_destinations::insert(
        &fixture.pool,
        &queries::channel_destinations::NewChannelDestination {
            channel_id,
            provider,
            delivery_account_id: account_id,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入通道 destination 失败");
    if let Some(recipient_id) = recipient_id {
        let target_provider = if provider == "wechat_ilink" {
            "wechat"
        } else {
            provider
        };
        queries::channel_targets::insert(
            &fixture.pool,
            &queries::channel_targets::NewChannelTarget {
                channel_id,
                provider: target_provider,
                target_kind: "recipient",
                recipient_id: Some(recipient_id),
                qq_group_openid: None,
                created_at: now,
            },
        )
        .await
        .expect("插入通道目标失败");
    }
    (channel_id, token)
}

async fn make_snapshot_wechat_account(
    fixture: &Fixture,
    owner_user_id: i64,
    bot_id: &str,
    enabled: bool,
    bot_token_cipher: &str,
) -> i64 {
    let now = Utc::now().naive_utc();
    let account_id = queries::delivery_accounts::insert(
        &fixture.pool,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id,
            name: &format!("{bot_id}-account"),
            provider: "wechat_ilink",
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入微信投递账号失败");
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, bot_token, poller_state, login_state, \
          created_at, updated_at) \
         VALUES (?, ?, ?, 'stopped', 'active', ?, ?)",
    )
    .bind(account_id)
    .bind(bot_id)
    .bind(bot_token_cipher)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入微信账号配置失败");
    account_id
}

async fn make_snapshot_wechat_binding(
    fixture: &Fixture,
    recipient_id: i64,
    account_id: i64,
    identity: &str,
) {
    let now = Utc::now().naive_utc();
    queries::recipient_bindings::insert(
        &fixture.pool,
        &queries::recipient_bindings::NewRecipientBinding {
            recipient_id,
            delivery_account_id: account_id,
            provider: "wechat_ilink",
            platform_user_id: &encrypt_secret(identity, Some(&fixture.fernet_key)),
            platform_user_hash: &hash_token(identity),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入微信接收人绑定失败");
}

async fn delivery_count(fixture: &Fixture, channel_id: i64) -> i64 {
    sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE channel_id = ?")
        .bind(channel_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询 delivery 数量失败")
}

#[actix_web::test]
async fn legacy_custom_webhook_requires_rotation_before_signed_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-custom-legacy"], None).await;
    let slug = format!("{}-legacy", fixture.prefix);
    let plugin_id = format!("custom-{slug}");

    queries::custom_plugins::insert(
        &fixture.pool,
        &queries::custom_plugins::NewCustomPlugin {
            slug: &slug,
            name: "旧版自定义插件",
            description: "未轮换的旧通道",
            enabled: true,
            body_limit: None,
            delivery_headers: &json!([]),
            message_rules: &json!({"title": "$.title", "content": "$.content"}),
            created_by: owner,
            created_at: Utc::now().naive_utc(),
        },
    )
    .await
    .expect("插入自定义插件失败");
    qbotmessager::plugins::install_custom(&fixture.pool)
        .await
        .expect("加载自定义插件失败");

    let (channel_id, token, secret) = make_channel(&fixture, bot_id, &plugin_id).await;
    assert!(secret.is_none(), "未轮换通道不应生成签名密钥");
    let body = json!({"title": "旧版自定义", "content": "未配置投递头"});

    let legacy_uri = format!("/webhook/{plugin_id}/{token}");
    let rejected = send!(app, json_request(&legacy_uri, &body));
    let rejected = assert_status!(rejected, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rejected.json(),
        json!({"ok": false, "error": "旧版通道请先轮换凭据以启用签名"})
    );
    let rejected_header = send!(
        app,
        webhook_request(&format!("/webhook/{plugin_id}"), &body, &token)
    );
    let rejected_header = assert_status!(rejected_header, StatusCode::UNAUTHORIZED);
    assert_eq!(
        rejected_header.json()["error"],
        json!("旧版通道请先轮换凭据以启用签名")
    );
    assert!(fixture.mock.calls().is_empty());

    let session = session_for(&fixture, owner).await;
    let rotated = send!(
        app,
        json_request(&format!("/api/channels/{channel_id}/rotate"), &json!({}))
            .insert_header((header::COOKIE, format!("sid={session}")))
    );
    let rotated = assert_status!(rotated, StatusCode::OK).json();
    assert_eq!(rotated["auth_mode"], json!("signature"));
    let new_token = rotated["webhook_token"]
        .as_str()
        .expect("轮换响应缺少 webhook_token")
        .to_string();
    let new_secret = rotated["secret"]
        .as_str()
        .expect("轮换旧通道应返回签名密钥")
        .to_string();
    assert_ne!(new_token, token);

    let uri = format!("/webhook/{plugin_id}");
    let timestamp = Utc::now().timestamp().to_string();
    let nonce = format!("nonce-{}", uuid::Uuid::new_v4().simple());
    let request =
        || custom_signed_request(&uri, &body, &new_token, &new_secret, &timestamp, &nonce);
    let first = send!(app, request());
    let first = assert_status!(first, StatusCode::OK);
    assert_eq!(first.json(), json!({"ok": true}));
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(fixture.mock.calls().len(), 1);

    let replay = send!(app, request());
    let replay = assert_status!(replay, StatusCode::OK);
    assert_eq!(replay.json(), json!({"ok": true}));
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(
        fixture.mock.calls().len(),
        1,
        "轮换后的签名通道重复投递应按防重放忽略"
    );
}

#[actix_web::test]
async fn token_only_custom_webhook_accepts_header_token_and_dedupes_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-token-only"], None).await;
    let slug = format!("{}-token-only", fixture.prefix);
    let plugin_id = format!("custom-{slug}");

    queries::custom_plugins::insert(
        &fixture.pool,
        &queries::custom_plugins::NewCustomPlugin {
            slug: &slug,
            name: "Token-only 自定义插件",
            description: "仅校验 Webhook Token",
            enabled: true,
            body_limit: None,
            delivery_headers: &json!(["X-Delivery-Id"]),
            message_rules: &json!({"title": "$.title", "content": "$.content"}),
            created_by: owner,
            created_at: Utc::now().naive_utc(),
        },
    )
    .await
    .expect("插入自定义插件失败");
    qbotmessager::plugins::install_custom(&fixture.pool)
        .await
        .expect("加载自定义插件失败");

    let (_channel_id, token) = make_token_only_channel(&fixture, bot_id, &plugin_id).await;
    let uri = format!("/webhook/{plugin_id}");
    let body = json!({"title": "Token-only", "content": "无需签名头"});

    // token-only 未携带投递请求头时放行且不去重，重复请求各投递一次。
    let no_delivery = || webhook_request(&uri, &body, &token);
    for expected_calls in 1..=2 {
        let response = send!(app, no_delivery());
        let response = assert_status!(response, StatusCode::OK);
        assert_eq!(response.json(), json!({"ok": true}));
        execute_and_clear_pending_legs(&fixture).await;
        assert_eq!(fixture.mock.calls().len(), expected_calls);
    }

    let request = || {
        json_request(&uri, &body)
            .insert_header(("X-Webhook-Token", token.as_str()))
            .insert_header(("X-Delivery-Id", "token-only-delivery"))
    };

    let first = send!(app, request());
    let first = assert_status!(first, StatusCode::OK);
    assert_eq!(first.json(), json!({"ok": true}));
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(fixture.mock.calls().len(), 3);

    let replay = send!(app, request());
    let replay = assert_status!(replay, StatusCode::OK);
    assert_eq!(replay.json(), json!({"ok": true}));
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(
        fixture.mock.calls().len(),
        3,
        "携带投递头时 token-only 通道必须继续防重放"
    );
}

async fn session_for(fixture: &Fixture, user_id: i64) -> String {
    let user = queries::users::find_by_id(&fixture.pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号不存在");
    sessions::create_session(&fixture.pool, &user, 24, None, None)
        .await
        .expect("创建会话失败")
}

async fn clear_push_jobs(pool: &MySqlPool) {
    sqlx::query("DELETE FROM jobs WHERE job_type = 'push'")
        .execute(pool)
        .await
        .expect("清理推送队列失败");
}

async fn execute_and_clear_pending_legs(fixture: &Fixture) {
    let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT id, job FROM jobs WHERE job_type = 'push' \
         AND status IN ('Pending', 'Queued') ORDER BY id",
    )
    .fetch_all(&fixture.pool)
    .await
    .expect("查询待执行队列任务失败");
    for (id, raw) in rows {
        let job: DeliveryLegJob =
            serde_json::from_slice(&raw).expect("队列任务必须是 DeliveryLegJob");
        execute_leg(&fixture.state, &job, true)
            .await
            .expect("执行队列 leg 失败");
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(id)
            .execute(&fixture.pool)
            .await
            .expect("清理已执行队列任务失败");
    }
}

// --------------------------------------------------------------------- Webhook 用例

#[actix_web::test]
async fn text_pushes_to_default_openid() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "磁盘消息"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"errcode": 0, "errmsg": "ok"}));
    execute_and_clear_pending_legs(&fixture).await;

    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, "user:u-default");
    assert_eq!(
        calls[0].body,
        json!({
            "msg_type": 0,
            "content": "「消息来源」集成测试\n磁盘消息",
            "msg_id": "",
            "msg_seq": 1,
        })
    );
}

#[actix_web::test]
async fn webhook_rejects_platform_target_fields_as_messages() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("target-field-{}", fixture.prefix),
        true,
    )
    .await;
    let recipient = make_snapshot_recipient(&fixture, owner, "目标字段接收人").await;
    make_snapshot_binding(
        &fixture,
        recipient,
        account,
        &format!("target-field-openid-{}", fixture.prefix),
    )
    .await;
    let (channel_id, token) =
        make_snapshot_channel(&fixture, owner, account, Some(recipient)).await;

    for field in ["openid", "group_openid", "wechat_user_id"] {
        let mut payload = json!({
            "msgtype": "text",
            "text": {"content": "业务消息正文"},
        });
        payload[field] = json!(format!("forbidden-{field}"));
        let reply = send!(app, webhook_request("/webhook/dingtalk", &payload, &token));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(
            reply.text().contains("投递目标必须由通道配置")
                || reply.json()["errmsg"]
                    .as_str()
                    .is_some_and(|message| message.contains("投递目标必须由通道配置")),
            "{}",
            reply.text()
        );
        assert_eq!(
            delivery_count(&fixture, channel_id).await,
            0,
            "{field} 不应创建 delivery"
        );
    }
}

#[actix_web::test]
async fn webhook_distinguishes_no_targets_configuration_and_database_errors() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let payload = json!({
        "msgtype": "text",
        "text": {"content": "业务消息正文"},
    });

    let no_target_account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("no-target-{}", fixture.prefix),
        true,
    )
    .await;
    let (no_target_channel, no_target_token) =
        make_snapshot_channel(&fixture, owner, no_target_account, None).await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &no_target_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert!(reply.text().contains("投递目标"), "{}", reply.text());
    assert_eq!(delivery_count(&fixture, no_target_channel).await, 0);

    let disabled_account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("disabled-{}", fixture.prefix),
        false,
    )
    .await;
    let disabled_recipient = make_snapshot_recipient(&fixture, owner, "停用账号接收人").await;
    make_snapshot_binding(
        &fixture,
        disabled_recipient,
        disabled_account,
        &format!("disabled-openid-{}", fixture.prefix),
    )
    .await;
    let (disabled_channel, disabled_token) =
        make_snapshot_channel(&fixture, owner, disabled_account, Some(disabled_recipient)).await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &disabled_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert_eq!(delivery_count(&fixture, disabled_channel).await, 0);

    let broken_account =
        make_snapshot_qq_account(&fixture, owner, &format!("broken-{}", fixture.prefix), true)
            .await;
    let broken_recipient = make_snapshot_recipient(&fixture, owner, "数据库错误接收人").await;
    make_snapshot_binding(
        &fixture,
        broken_recipient,
        broken_account,
        &format!("broken-openid-{}", fixture.prefix),
    )
    .await;
    let (broken_channel, broken_token) =
        make_snapshot_channel(&fixture, owner, broken_account, Some(broken_recipient)).await;
    let mut connection = fixture.pool.acquire().await.expect("获取测试连接失败");
    sqlx::query("SET SESSION sql_mode = ''")
        .execute(&mut *connection)
        .await
        .expect("关闭严格模式失败");
    sqlx::query("UPDATE delivery_accounts SET created_at = '0000-00-00 00:00:00' WHERE id = ?")
        .bind(broken_account)
        .execute(&mut *connection)
        .await
        .expect("写入非法时间失败");
    drop(connection);
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &broken_token)
    );
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        reply.text().contains("数据库繁忙，请稍后重试"),
        "{}",
        reply.text()
    );
    assert_eq!(delivery_count(&fixture, broken_channel).await, 0);
}

#[actix_web::test]
async fn debug_header_marks_push_source() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "调试消息"}}),
            &token,
        )
        .insert_header(("X-QBot-Debug", "1"))
    );
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;

    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].body["content"],
        json!("「消息来源」推送调试\n调试消息")
    );

    let (source, content_text): (String, String) = sqlx::query_as(
        "SELECT d.push_source, COALESCE(d.content_text, '') FROM deliveries d \
         JOIN delivery_leg_targets t ON t.delivery_id = d.id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询投递记录失败");
    assert_eq!(source, "推送调试");
    assert!(
        content_text.starts_with("「消息来源」推送调试"),
        "{content_text}"
    );
    assert!(content_text.contains("调试消息"), "{content_text}");
}

#[actix_web::test]
async fn markdown_uses_msg_type_2() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "wecom").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/wecom",
            &json!({"msgtype": "markdown", "markdown": {"content": "**服务** 异常"}}),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;
    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, "group:g-default");
    assert_eq!(calls[0].body["msg_type"], json!(2));
    let markdown = calls[0].body["markdown"]["content"]
        .as_str()
        .expect("Markdown 消息缺少正文");
    assert!(
        markdown.starts_with("> 「消息来源」集成测试"),
        "Markdown 应在头部标注推送来源：{markdown}"
    );
    assert_eq!(calls[0].body["content"], json!(""));
    assert_eq!(
        calls[0].body["markdown"]["content"],
        json!("> 「消息来源」集成测试\n\n**服务** 异常")
    );
}

#[actix_web::test]
async fn request_target_fields_do_not_redirect_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    for body in [
        json!({"msgtype": "text", "text": {"content": "a"}, "openid": "u-body"}),
        json!({
            "msgtype": "text",
            "text": {"content": "b"},
            "openid": "u-body",
            "group_openid": "g-body",
        }),
    ] {
        let reply = send!(app, webhook_request("/webhook/dingtalk", &body, &token));
        let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
        assert!(
            reply.text().contains("投递目标必须由通道配置"),
            "{}",
            reply.text()
        );
    }
    execute_and_clear_pending_legs(&fixture).await;

    assert!(
        fixture.mock.calls().is_empty(),
        "请求体目标字段不得触发投递"
    );
}

#[actix_web::test]
async fn unsafe_request_target_field_does_not_redirect_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({
                "msgtype": "text",
                "text": {"content": "x"},
                "openid": "u/../admin?x=1",
            }),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert!(
        reply.text().contains("投递目标必须由通道配置"),
        "{}",
        reply.text()
    );
    execute_and_clear_pending_legs(&fixture).await;
    assert!(
        fixture.mock.calls().is_empty(),
        "非法请求体目标字段不得触发投递"
    );
}

#[actix_web::test]
async fn delivery_target_result_recorded() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "feishu").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/feishu",
            &json!({"msg_type": "text", "content": {"text": "上线通知"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({"code": 0, "msg": "success", "data": {}})
    );
    execute_and_clear_pending_legs(&fixture).await;

    let row: (String, String, String, String, String, i64) = sqlx::query_as(
        "SELECT d.hook_type, d.push_source, t.status, t.target_label, \
         COALESCE(d.content_text, ''), d.owner_user_id \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询投递结果失败");
    assert_eq!(row.0, "feishu");
    assert_eq!(row.1, "集成测试");
    assert_eq!(row.2, "delivered");
    assert_eq!(
        row.3,
        format!("{}-recipient-{}-0", fixture.prefix, bot_id.account_id),
        "投递结果应保留脱敏后的接收人标签"
    );
    assert!(
        row.4.starts_with("「消息来源」集成测试\n"),
        "纯文本应在头部标注推送来源：{}",
        row.4
    );
    assert!(row.4.contains("上线通知"), "{}", row.4);
    assert_eq!(row.5, owner);
}

#[actix_web::test]
async fn failure_returns_502_and_records_target_error() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-failure", fixture.prefix);
    fixture
        .mock
        .fail("user:u-default", "50012", "机器人已被移除");

    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    // 对外文案固定为通用失败提示，钩子细节只记录在投递结果。
    assert_eq!(reply.json()["ok"], json!(false));
    assert_eq!(reply.json()["error"], json!("推送失败，请稍后重试"));

    let (status, error_code): (String, Option<String>) = sqlx::query_as(
        "SELECT t.status, t.error_code FROM delivery_leg_targets t \
         JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询失败投递结果失败");
    assert_eq!(status, "failed");
    assert_eq!(error_code.as_deref(), Some("50012"));
}

#[actix_web::test]
async fn rejects_bad_token_hook_type_and_body() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let bad_token = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text"}),
            "bad-token"
        )
    );
    assert_status!(bad_token, StatusCode::UNAUTHORIZED);

    let unknown_hook_type = send!(app, webhook_request("/webhook/unknown", &json!({}), "x"));
    assert_status!(unknown_hook_type, StatusCode::NOT_FOUND);

    let not_json = send!(
        app,
        raw_request("/webhook/dingtalk", b"not-json".to_vec(), &token)
    );
    assert_status!(not_json, StatusCode::BAD_REQUEST);

    let oversize_body = format!("{{\"a\":\"{}\"}}", "x".repeat(70_000)).into_bytes();
    let oversize = send!(app, raw_request("/webhook/dingtalk", oversize_body, &token));
    assert_status!(oversize, StatusCode::PAYLOAD_TOO_LARGE);

    let unknown_type = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "video", "video": {}}),
            &token,
        )
    );
    assert_status!(unknown_type, StatusCode::BAD_REQUEST);
    assert!(fixture.mock.calls().is_empty());
}

/// 迁移用 MySQL 的 SHA2 把既有明文改写为哈希：两侧结果必须一致，
/// 否则升级后旧令牌会全部失效。
#[actix_web::test]
async fn mysql_sha2_matches_rust_token_hash() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-sha2"], None).await;
    // 令牌带上用例随机前缀：哈希列有唯一约束，重复跑同一用例不会撞车。
    let token = format!("legacy-plaintext-token-{}", fixture.prefix);

    let sql_hash: String = sqlx::query_scalar("SELECT SHA2(?, 256)")
        .bind(&token)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询 SHA2 失败");
    assert_eq!(sql_hash, hash_token(&token));

    // 用 SQL 算出的哈希入库（等同迁移改写的结果），明文令牌仍应通过鉴权。
    let channel_id = sqlx::query(
        "INSERT INTO channels (owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, created_at) \
         VALUES (?, 'dingtalk', '迁移校验', ?, TRUE, NULL, ?)",
    )
    .bind(owner)
    .bind(&sql_hash)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入测试通道失败")
    .last_insert_id() as i64;
    link_channel_to_bot(&fixture, channel_id, bot_id).await;

    let accepted = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "sha2"}}),
            &token
        )
    );
    assert_status!(accepted, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;
}

#[actix_web::test]
async fn authorization_bearer_token_accepted() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-bearer"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let bearer = format!("Bearer {token}");
    let accepted = send!(
        app,
        json_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "bearer"}})
        )
        .insert_header((header::AUTHORIZATION, bearer))
    );
    assert_status!(accepted, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(fixture.mock.calls().len(), 1);

    let basic = format!("Basic {token}");
    let rejected = send!(
        app,
        json_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "basic"}})
        )
        .insert_header((header::AUTHORIZATION, basic))
    );
    assert_status!(rejected, StatusCode::UNAUTHORIZED);
}

#[actix_web::test]
async fn query_token_rejected_by_default() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-query"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let uri = format!("/webhook/dingtalk?token={token}");
    let reply = send!(
        app,
        json_request(
            &uri,
            &json!({"msgtype": "text", "text": {"content": "query"}})
        )
    );
    assert_status!(reply, StatusCode::UNAUTHORIZED);
    assert!(fixture.mock.calls().is_empty());
}

#[actix_web::test]
async fn query_token_allowed_when_enabled() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-query"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    fixture.apply_settings(json!({"webhook_allow_query_token": true}));

    let uri = format!("/webhook/dingtalk?token={token}");
    let reply = send!(
        app,
        json_request(
            &uri,
            &json!({"msgtype": "text", "text": {"content": "query"}})
        )
    );
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(fixture.mock.calls().len(), 1);
}

#[actix_web::test]
async fn missing_target_returns_400() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "x"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert!(
        reply.json()["errmsg"]
            .as_str()
            .unwrap_or_default()
            .contains("投递目标")
    );
}

// ------------------------------------------------------------------------ GitHub

fn ping_payload() -> Value {
    json!({
        "zen": "Keep it logically awesome.",
        "hook_id": 1,
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": "octocat"},
    })
}

#[actix_web::test]
async fn github_signed_ping_pushes_and_records_result() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("{}-delivery-ping", fixture.prefix);

    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"ok": true}));

    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, "group:g-default");
    assert_eq!(calls[0].body["msg_type"], json!(2));
    let markdown = calls[0].body["markdown"]["content"]
        .as_str()
        .expect("Markdown 消息缺少正文");
    assert!(
        markdown.starts_with("> 「消息来源」集成测试"),
        "Markdown 应在头部标注推送来源：{markdown}"
    );

    let source: String = sqlx::query_scalar(
        "SELECT d.source_msgtype FROM deliveries d \
         JOIN delivery_leg_targets t ON t.delivery_id = d.id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询投递来源消息类型失败");
    assert_eq!(source, "ping");
}

#[actix_web::test]
async fn github_rejects_missing_or_bad_signature() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, _secret) = make_channel(&fixture, bot_id, "github").await;
    let body = ping_payload();

    let missing = send!(app, github_request(&token, "ping", &body, None));
    let missing = assert_status!(missing, StatusCode::UNAUTHORIZED);
    assert!(
        missing.json()["error"]
            .as_str()
            .unwrap_or_default()
            .contains("签名")
    );

    let wrong_signature = format!("sha256={}", "0".repeat(64));
    let wrong = send!(
        app,
        github_request(&token, "ping", &body, Some(&wrong_signature))
    );
    let wrong = assert_status!(wrong, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.json()["error"], json!("签名不匹配"));

    let tampered_signature = signature_bytes("other-secret", b"{}");
    let tampered = send!(
        app,
        github_request(&token, "ping", &body, Some(&tampered_signature))
    );
    assert_status!(tampered, StatusCode::UNAUTHORIZED);
    assert!(fixture.mock.calls().is_empty());
}

/// 签名正确但刻意省略 X-GitHub-Delivery 时必须拒绝：该头不在签名覆盖范围内，
/// 缺失时若静默放行，截获一次合法请求后删头即可重放。带上该头则正常处理。
#[actix_web::test]
async fn github_missing_delivery_header_is_rejected() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);

    let reply = send!(app, github_request(&token, "ping", &body, Some(&signed)));
    let reply = assert_status!(reply, StatusCode::BAD_REQUEST);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap_or_default()
            .contains("投递 ID"),
        "缺少投递 ID 时应返回可读错误：{}",
        reply.json()
    );
    assert!(fixture.mock.calls().is_empty(), "缺失投递 ID 不得触发推送");

    let delivery = format!("{}-delivery-missing-check", fixture.prefix);
    let ok = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(ok, StatusCode::OK);
    assert_eq!(fixture.mock.calls().len(), 1);
}

#[actix_web::test]
async fn github_arbitrary_event_pushes_and_records_result() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = json!({
        "action": "created",
        "deployment": {"environment": "production"},
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": "octocat"},
    });
    let signed = signature(&secret, &body);
    let delivery = format!("{}-delivery-deployment", fixture.prefix);

    let reply = send!(
        app,
        github_request_with_delivery(&token, "deployment", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json()["ok"], json!(true));
    assert_eq!(fixture.mock.calls().len(), 1);

    let source: String = sqlx::query_scalar(
        "SELECT d.source_msgtype FROM deliveries d \
         JOIN delivery_leg_targets t ON t.delivery_id = d.id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询投递来源消息类型失败");
    assert_eq!(source, "deployment.created");
}

#[actix_web::test]
async fn github_redelivery_of_succeeded_delivery_is_acked_once() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("{}-delivery-ok", fixture.prefix);

    let first = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let first = assert_status!(first, StatusCode::OK);
    assert_eq!(first.json(), json!({"ok": true}));
    assert_eq!(fixture.mock.calls().len(), 1);

    // 成功后同一 X-GitHub-Delivery 的重投应被防重放守卫直接确认，不再触达 QQ。
    let replay = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let replay = assert_status!(replay, StatusCode::OK);
    assert_eq!(replay.json(), json!({"ok": true}));
    assert_eq!(fixture.mock.calls().len(), 1, "重复投递不应再次推送到 QQ");
}

#[actix_web::test]
async fn github_failed_delivery_can_be_redelivered() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("{}-delivery-retry", fixture.prefix);

    fixture
        .mock
        .fail("group:g-default", "50012", "机器人已被移除");
    let failed = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(failed, StatusCode::BAD_GATEWAY);
    assert_eq!(fixture.mock.calls().len(), 1);

    // 失败投递不占用防重放位，QQ 恢复后同一 delivery 重投必须真正处理。
    fixture.mock.clear_failures();
    let retried = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let retried = assert_status!(retried, StatusCode::OK);
    assert_eq!(retried.json(), json!({"ok": true}));
    assert_eq!(
        fixture.mock.calls().len(),
        2,
        "失败后重投应重新推送，而不是被判为重复"
    );
}

#[actix_web::test]
async fn github_without_path_token_is_rejected() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    make_channel(&fixture, bot_id, "github").await;

    let reply = send!(app, json_request("/webhook/github", &json!({})));
    let reply = assert_status!(reply, StatusCode::NOT_FOUND);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap_or_default()
            .contains("webhook/github/{token}")
    );
}

#[actix_web::test]
async fn disabled_plugin_rejects_requests_until_enabled() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "feishu").await;

    sqlx::query("UPDATE plugins SET enabled = FALSE WHERE id = 'feishu'")
        .execute(&fixture.pool)
        .await
        .expect("停用飞书插件失败");

    let body = json!({"msg_type": "text", "content": {"text": "插件停用测试"}});
    let reply = send!(app, webhook_request("/webhook/feishu", &body, &token));
    let reply = assert_status!(reply, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["code"], json!(404));
    assert_eq!(reply.json()["msg"], json!("插件未启用"));

    sqlx::query("UPDATE plugins SET enabled = TRUE WHERE id = 'feishu'")
        .execute(&fixture.pool)
        .await
        .expect("启用飞书插件失败");

    let reply = send!(app, webhook_request("/webhook/feishu", &body, &token));
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;
}

#[actix_web::test]
async fn github_rotate_replaces_token_and_secret() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (channel_id, old_token, old_secret) = make_channel(&fixture, bot_id, "github").await;
    let old_secret = old_secret.expect("GitHub 通道必须有签名密钥");
    let session = session_for(&fixture, owner).await;

    let rotated = send!(
        app,
        json_request(&format!("/api/channels/{channel_id}/rotate"), &json!({}))
            .insert_header((header::COOKIE, format!("sid={session}")))
    );
    let rotated = assert_status!(rotated, StatusCode::OK).json();
    let new_token = rotated["webhook_token"]
        .as_str()
        .expect("轮换响应缺少 webhook_token")
        .to_string();
    let new_secret = rotated["secret"]
        .as_str()
        .expect("轮换响应缺少 secret")
        .to_string();
    assert_ne!(new_token, old_token);
    assert_ne!(new_secret, old_secret);

    let body = ping_payload();
    let stale = send!(
        app,
        github_request(
            &old_token,
            "ping",
            &body,
            Some(&signature(&old_secret, &body)),
        )
    );
    assert_status!(stale, StatusCode::UNAUTHORIZED);

    let fresh = send!(
        app,
        github_request_with_delivery(
            &new_token,
            "ping",
            &format!("{}-delivery-rotate", fixture.prefix),
            &body,
            &signature(&new_secret, &body),
        )
    );
    assert_status!(fresh, StatusCode::OK);
    assert_eq!(fixture.mock.calls().len(), 1);
}

// --------------------------------------------------------------------------- 队列

#[actix_web::test]
async fn queue_accepts_before_any_send() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "入队即确认"}}),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);
    assert!(fixture.mock.calls().is_empty(), "入队后不应同步发送");

    let rows: Vec<(Vec<u8>, Option<String>)> = sqlx::query_as(
        "SELECT job, idempotency_key FROM jobs WHERE job_type = 'push' AND status = 'Pending'",
    )
    .fetch_all(&fixture.pool)
    .await
    .expect("查询队列任务失败");
    assert_eq!(rows.len(), 1);
    let job: DeliveryLegJob =
        serde_json::from_slice(&rows[0].0).expect("队列任务必须是 DeliveryLegJob");
    assert_eq!(job.provider, Provider::Qq);
    assert_eq!(job.content.text(), "「消息来源」集成测试\n入队即确认");
    let key = rows[0].1.clone().expect("队列任务缺少 idempotency_key");
    assert_eq!(key.len(), 36);
    assert!(
        key.chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );
    assert_eq!(key, leg_dedupe_key(job.delivery_id, job.leg_id));

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn queued_push_rechecks_account_and_channel_state() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "停用后不应发送"}}),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);
    let rows: Vec<(Vec<u8>,)> =
        sqlx::query_as("SELECT job FROM jobs WHERE job_type = 'push' AND status = 'Pending'")
            .fetch_all(&fixture.pool)
            .await
            .expect("查询队列任务失败");
    let job: DeliveryLegJob =
        serde_json::from_slice(&rows[0].0).expect("队列任务必须是 DeliveryLegJob");
    let account_id = bot_id.account_id;

    reset_delivery_target(&fixture.pool, job.delivery_id, job.leg_id).await;
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .expect("停用投递账号失败");
    let outcome = execute_leg(&fixture.state, &job, true)
        .await
        .expect("执行 leg 失败");
    assert_eq!(outcome.failed, 1);
    assert!(!outcome.any_retryable, "停用后不应重试");
    assert!(fixture.mock.calls().is_empty(), "停用后不应请求 QQ");
    let (status, code, channel_ref): (String, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT t.status, t.error_code, d.channel_id FROM delivery_leg_targets t \
         JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询账号停用投递结果失败");
    assert_eq!(status, "failed");
    assert_eq!(code.as_deref(), Some("account_disabled"));
    assert_eq!(channel_ref, Some(channel_id));

    reset_delivery_target(&fixture.pool, job.delivery_id, job.leg_id).await;
    sqlx::query("UPDATE delivery_accounts SET enabled = TRUE WHERE id = ?")
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .expect("启用投递账号失败");
    sqlx::query("UPDATE channels SET enabled = FALSE WHERE id = ?")
        .bind(channel_id)
        .execute(&fixture.pool)
        .await
        .expect("停用通道失败");
    let outcome = execute_leg(&fixture.state, &job, true)
        .await
        .expect("执行 leg 失败");
    assert_eq!(outcome.failed, 1);
    assert!(!outcome.any_retryable);
    let (code, channel_ref): (Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT t.error_code, d.channel_id FROM delivery_leg_targets t \
         JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询通道停用投递结果失败");
    assert_eq!(code.as_deref(), Some("channel_disabled"));
    assert_eq!(channel_ref, Some(channel_id));

    reset_delivery_target(&fixture.pool, job.delivery_id, job.leg_id).await;
    sqlx::query("DELETE FROM channels WHERE id = ?")
        .bind(channel_id)
        .execute(&fixture.pool)
        .await
        .expect("删除通道失败");
    let outcome = execute_leg(&fixture.state, &job, true)
        .await
        .expect("执行 leg 失败");
    assert_eq!(outcome.failed, 1);
    assert!(!outcome.any_retryable);
    let (code, channel_ref): (Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT t.error_code, d.channel_id FROM delivery_leg_targets t \
         JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.owner_user_id = ? ORDER BY t.id DESC LIMIT 1",
    )
    .bind(owner)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询通道删除投递结果失败");
    assert_eq!(code.as_deref(), Some("channel_missing"));
    assert_eq!(channel_ref, None);
    assert!(fixture.mock.calls().is_empty(), "上下文失效时不应请求 QQ");

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn leg_retry_skips_target_already_guarded_as_sent() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-guard"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let msgid = format!("msg-{}-guard", fixture.prefix);

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({
                "msgtype": "text",
                "text": {"content": "只发送一次"},
                "msgid": msgid,
            }),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);

    let (job,): (Vec<u8>,) = sqlx::query_as(
        "SELECT job FROM jobs WHERE job_type = 'push' AND status = 'Pending' LIMIT 1",
    )
    .fetch_one(&fixture.pool)
    .await
    .expect("查询队列任务失败");
    let job: DeliveryLegJob = serde_json::from_slice(&job).expect("队列任务必须是 DeliveryLegJob");

    let first = execute_leg(&fixture.state, &job, true)
        .await
        .expect("首次执行 leg 失败");
    assert!(first.all_success());
    assert_eq!(fixture.mock.calls().len(), 1);

    reset_delivery_target(&fixture.pool, job.delivery_id, job.leg_id).await;
    let guard_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM sent_guards \
         WHERE guard_key LIKE CONCAT(?, ':%')",
    )
    .bind(format!("{}:{}", job.delivery_id, job.leg_id))
    .fetch_one(&fixture.pool)
    .await
    .expect("统计 target guard 失败");
    assert_eq!(guard_count, 1, "成功 target 必须留下发送 guard");

    let retried = execute_leg(&fixture.state, &job, true)
        .await
        .expect("guard 重试执行 leg 失败");
    assert!(retried.all_success());
    assert_eq!(
        fixture.mock.calls().len(),
        1,
        "数据库成功 target 重置后重试仍必须被 guard 跳过"
    );
    let target_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_leg_targets WHERE delivery_leg_id = ?")
            .bind(job.leg_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 target 状态失败");
    assert_eq!(target_status, "delivered");

    clear_push_jobs(&fixture.pool).await;
}

async fn reset_delivery_target(pool: &MySqlPool, delivery_id: i64, leg_id: i64) {
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'pending', error_code = NULL, \
         error_message = NULL, completed_at = NULL, attempts = 0 \
         WHERE delivery_leg_id = ?",
    )
    .bind(leg_id)
    .execute(pool)
    .await
    .expect("重置 target 失败");
    sqlx::query(
        "UPDATE delivery_legs SET status = 'pending', completed_at = NULL, attempt_count = 0, \
         error_code = NULL, error_message = NULL WHERE id = ?",
    )
    .bind(leg_id)
    .execute(pool)
    .await
    .expect("重置 leg 失败");
    sqlx::query("UPDATE deliveries SET status = 'pending', completed_at = NULL WHERE id = ?")
        .bind(delivery_id)
        .execute(pool)
        .await
        .expect("重置 delivery 失败");
}

#[actix_web::test]
async fn shared_http_client_does_not_follow_redirects() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定重定向测试端口失败");
    let addr = listener.local_addr().expect("读取重定向测试地址失败");
    let hits = Arc::new(AtomicUsize::new(0));
    let state = web::Data::new(hits.clone());
    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .route(
                "/redirect",
                web::post().to(|| async {
                    actix_web::HttpResponse::TemporaryRedirect()
                        .insert_header((header::LOCATION, "/target"))
                        .finish()
                }),
            )
            .route(
                "/target",
                web::post().to(|hits: web::Data<Arc<AtomicUsize>>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    actix_web::HttpResponse::Ok().finish()
                }),
            )
    })
    .workers(1)
    .listen(listener)
    .expect("启动重定向测试服务失败")
    .run();
    let handle = server.handle();
    actix_web::rt::spawn(server);

    let client = qbotmessager::services::http::client().expect("构造 HTTP 客户端失败");
    let response = client
        .post(format!("http://{addr}/redirect"))
        .send()
        .await
        .expect("请求重定向测试服务失败");
    assert_eq!(
        response.status().as_u16(),
        StatusCode::TEMPORARY_REDIRECT.as_u16()
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "客户端必须原样返回 3xx，不得跟随重定向"
    );

    drop(handle.stop(false));
}

#[actix_web::test]
async fn duplicate_delivery_is_acked_by_provider_id() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let msgid = format!("{}-dup", fixture.prefix);
    let body = json!({
        "msgtype": "text",
        "text": {"content": "重复"},
        "msgid": msgid,
    });

    let first = send!(app, webhook_request("/webhook/dingtalk", &body, &token));
    assert_status!(first, StatusCode::OK);

    // 同一 msgid 的第二次投递应由 provider_delivery_id 去重并直接确认，不得再次入队。
    let duplicate = send!(app, webhook_request("/webhook/dingtalk", &body, &token));
    let duplicate = assert_status!(duplicate, StatusCode::OK);
    assert_eq!(
        duplicate.json()["errmsg"],
        json!("重复投递，已忽略"),
        "重复投递应按 provider_delivery_id 去重并直接确认，不得再次入队"
    );
    assert!(fixture.mock.calls().is_empty());

    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type = 'push'")
            .fetch_one(&fixture.pool)
            .await
            .expect("统计队列任务失败");
    assert_eq!(count, 1);

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn sync_fallback_excludes_redispatch_until_lease_expires() {
    let _guard = TEST_LOCK.lock().await;
    for cancel in [false, true] {
        let fixture = setup_with_queue_limits(Some(1), 1).await;
        clear_push_jobs(&fixture.pool).await;
        let app = app!(fixture.state.clone());
        let owner = make_user(&fixture).await;
        let bot_id = make_bot(&fixture, owner, &["u-sync"], None).await;
        let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
        let body = ping_payload();
        let signed = signature(&secret.unwrap(), &body);
        let request = |id: &str| github_request_with_delivery(&token, "ping", id, &body, &signed);
        let filler = format!("{}-filler", fixture.prefix);
        assert_status!(send!(app, request(&filler)), StatusCode::OK);

        // 队列满后同步回退，在首次获取 QQ token 时暂停，确保尚未发送任何消息。
        let gate = Arc::new(TokenGate::default());
        *fixture.mock.state.token_gate.lock().unwrap() = Some(gate.clone());
        let delivery = format!("{}-sync", fixture.prefix);
        let mut sending = Box::pin(call(&app, request(&delivery).to_request()));
        tokio::select! {
            reply = &mut sending => panic!("未进入同步回退就收到响应：{}", reply.text()),
            result = tokio::time::timeout(StdDuration::from_secs(10), gate.entered.notified()) => {
                result.expect("等待同步回退获取 QQ token 超时");
            }
        }
        let (delivery_id, leg_id): (i64, i64) = sqlx::query_as(
            "SELECT d.id, l.id FROM deliveries d JOIN delivery_legs l ON l.delivery_id = d.id \
             WHERE d.channel_id = ? AND d.provider_delivery_id = ?",
        )
        .bind(channel_id)
        .bind(&delivery)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询同步发送的 leg 失败");
        let key = leg_dedupe_key(delivery_id, leg_id);

        // 队列恢复时，维护任务可以扫描其它待补派任务，但不能派发本次同步投递。
        clear_push_jobs(&fixture.pool).await;
        fixture.apply_settings(json!({"push_queue_max": 1000, "push_queue_max_per_user": 20}));
        redispatch_ready_legs(&fixture.state, 1000).await.unwrap();
        let jobs: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE idempotency_key = ?",
        )
        .bind(&key)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(jobs, 0, "同步发送中不得补派");
        if cancel {
            drop(sending);
            gate.release.notify_one();
            let expired = sqlx::query(
                "UPDATE sent_guards SET expires_at = UTC_TIMESTAMP() WHERE guard_key = ?",
            )
            .bind(format!("dispatch:{leg_id}"))
            .execute(&fixture.pool)
            .await
            .unwrap();
            assert_eq!(expired.rows_affected(), 1, "取消请求后应有待过期租约");
            redispatch_ready_legs(&fixture.state, 1000).await.unwrap();
            let job: Vec<u8> = sqlx::query_scalar("SELECT job FROM jobs WHERE idempotency_key = ?")
                .bind(&key)
                .fetch_one(&fixture.pool)
                .await
                .expect("租约过期后维护任务应接管");
            let job: DeliveryLegJob = serde_json::from_slice(&job).unwrap();
            assert!(
                execute_leg(&fixture.state, &job, true)
                    .await
                    .unwrap()
                    .all_success()
            );
        } else {
            gate.release.notify_one();
            assert_status!(sending.await, StatusCode::OK);
        }
        assert_eq!(fixture.mock.calls().len(), 1, "只能发送一次");
        clear_push_jobs(&fixture.pool).await;
    }
}

#[actix_web::test]
async fn sync_fallback_duplicate_delivery_is_acked_once() {
    let _guard = TEST_LOCK.lock().await;
    // 未配置队列且单通道为 all 模式 → GitHub 同步回退。
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-sync-dup", fixture.prefix);

    let first = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(first, StatusCode::OK);
    assert_eq!(fixture.mock.calls().len(), 1);

    let duplicate = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let duplicate = assert_status!(duplicate, StatusCode::OK);
    assert_eq!(duplicate.json(), json!({"ok": true}));
    assert_eq!(
        fixture.mock.calls().len(),
        1,
        "同一 delivery 的重复投递不得再次同步发送"
    );
}

#[actix_web::test]
async fn sync_fallback_failed_delivery_can_be_resent() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-sync-retry", fixture.prefix);

    fixture
        .mock
        .fail("user:u-default", "50012", "机器人已被移除");
    let failed = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(failed, StatusCode::BAD_GATEWAY);
    assert_eq!(fixture.mock.calls().len(), 1);

    // 失败必须释放投递占位，QQ 恢复后同一 delivery 重投应真正重新发送。
    fixture.mock.clear_failures();
    let retried = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let retried = assert_status!(retried, StatusCode::OK);
    assert_eq!(retried.json(), json!({"ok": true}));
    assert_eq!(
        fixture.mock.calls().len(),
        2,
        "失败后重投应重新推送，而不是被判为重复"
    );
}

#[actix_web::test]
async fn sync_fallback_partial_failure_returns_bad_gateway() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-ok", "u-bad"], None).await;
    let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-partial", fixture.prefix);

    fixture.mock.fail("user:u-bad", "50012", "机器人已被移除");
    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert_eq!(reply.json()["ok"], json!(false));
    assert_eq!(reply.json()["error"], json!("部分目标推送失败"));

    let mut targets = fixture
        .mock
        .calls()
        .into_iter()
        .map(|call| call.target)
        .collect::<Vec<_>>();
    targets.sort();
    assert_eq!(
        targets,
        ["user:u-bad", "user:u-ok"],
        "部分失败前仍应尝试全部目标"
    );

    sqlx::query("UPDATE deliveries SET content_text = NULL WHERE channel_id = ?")
        .bind(channel_id)
        .execute(&fixture.pool)
        .await
        .expect("清理投递正文失败");
    let redelivery = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(redelivery, StatusCode::BAD_GATEWAY);
    assert_eq!(fixture.mock.calls().len(), 2, "正文清理后不得全量重发");
}

#[actix_web::test]
async fn sync_fallback_partial_redelivery_only_resends_failed_targets() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-ok", "u-bad"], None).await;
    let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-partial-retry", fixture.prefix);

    fixture.mock.fail("user:u-bad", "50012", "机器人已被移除");
    let failed = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let failed = assert_status!(failed, StatusCode::BAD_GATEWAY);
    assert_eq!(failed.json()["error"], json!("部分目标推送失败"));
    let calls = fixture.mock.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.target == "user:u-ok")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.target == "user:u-bad")
            .count(),
        1
    );
    let partial: (String, i32, i32) = sqlx::query_as(
        "SELECT status, delivered_targets, failed_targets FROM deliveries WHERE channel_id = ?",
    )
    .bind(channel_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询部分失败 delivery 失败");
    assert_eq!(partial, ("partial".to_string(), 1, 1));

    let claim_key = format!(
        "delivery:{}",
        hex_lower(&Sha256::digest(
            format!("{channel_id}:{delivery}").as_bytes()
        ))
    );
    sqlx::query(
        "INSERT INTO sent_guards (guard_key, expires_at, created_at) \
         VALUES (?, DATE_ADD(UTC_TIMESTAMP(), INTERVAL 15 MINUTE), UTC_TIMESTAMP())",
    )
    .bind(&claim_key)
    .execute(&fixture.pool)
    .await
    .expect("写入投递占位失败");
    let blocked = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(blocked, StatusCode::BAD_GATEWAY);
    assert_eq!(
        fixture.mock.calls().len(),
        2,
        "已有投递占位时不得再次发送，也不得提前确认成功"
    );
    sqlx::query("DELETE FROM sent_guards WHERE guard_key = ?")
        .bind(&claim_key)
        .execute(&fixture.pool)
        .await
        .expect("清理投递占位失败");

    fixture.mock.clear_failures();
    let retried = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let retried = assert_status!(retried, StatusCode::OK);
    assert_eq!(retried.json(), json!({"ok": true}));

    let calls = fixture.mock.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.target == "user:u-ok")
            .count(),
        1,
        "已成功目标不得在重投时再次发送"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.target == "user:u-bad")
            .count(),
        2,
        "仅失败目标应被补发"
    );
    assert_eq!(calls.len(), 3);

    let summary: (String, i32, i32, i32) = sqlx::query_as(
        "SELECT status, delivered_targets, failed_targets, pending_targets \
         FROM deliveries WHERE channel_id = ?",
    )
    .bind(channel_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询补发后的 delivery 失败");
    assert_eq!(summary, ("delivered".to_string(), 2, 0, 0));
    assert_eq!(
        delivery_count(&fixture, channel_id).await,
        1,
        "同投递 ID 重投应复用原 delivery"
    );

    let duplicate = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    assert_status!(duplicate, StatusCode::OK);
    assert_eq!(
        fixture.mock.calls().len(),
        3,
        "补发成功后同一投递 ID 的重复请求不得再次发送"
    );
}

#[actix_web::test]
async fn database_error_at_webhook_entry_returns_503() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let mut connection = fixture.pool.acquire().await.expect("获取测试连接失败");
    sqlx::query("SET SESSION sql_mode = ''")
        .execute(&mut *connection)
        .await
        .expect("关闭严格模式失败");
    sqlx::query("UPDATE channels SET created_at = '0000-00-00 00:00:00' WHERE id = ?")
        .bind(channel_id)
        .execute(&mut *connection)
        .await
        .expect("写入非法通道时间失败");
    drop(connection);

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "入口数据库错误"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["errcode"], json!(503));
    assert_eq!(reply.json()["errmsg"], json!("数据库繁忙，请稍后重试"));
}

#[actix_web::test]
async fn sync_fallback_execution_error_returns_503() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("msg-{}-sync-db-error", fixture.prefix);

    sqlx::raw_sql(
        "CREATE TRIGGER fail_delivery_leg_update BEFORE UPDATE ON delivery_legs \
         FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'forced failure'",
    )
    .execute(&fixture.pool)
    .await
    .expect("创建失败触发器失败");
    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    sqlx::raw_sql("DROP TRIGGER IF EXISTS fail_delivery_leg_update")
        .execute(&fixture.pool)
        .await
        .expect("删除失败触发器失败");
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["ok"], json!(false));
    assert_eq!(reply.json()["error"], json!("数据库繁忙，请稍后重试"));
    assert!(
        fixture.mock.calls().is_empty(),
        "执行阶段数据库错误不应产生 provider 发送"
    );
}

#[actix_web::test]
async fn non_path_plugins_reject_path_credentials_with_plugin_shape() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    for plugin_id in ["dingtalk", "wecom"] {
        let uri = format!("/webhook/{plugin_id}/{token}");
        let reply = send!(app, json_request(&uri, &json!({})));
        let reply = assert_status!(reply, StatusCode::NOT_FOUND);
        assert_eq!(
            reply.json(),
            json!({"errcode": 404, "errmsg": "该插件不接受路径凭据"})
        );
    }
    let feishu = send!(
        app,
        json_request(&format!("/webhook/feishu/{token}"), &json!({}))
    );
    let feishu = assert_status!(feishu, StatusCode::NOT_FOUND);
    assert_eq!(
        feishu.json(),
        json!({
            "code": 404,
            "msg": "该插件不接受路径凭据",
            "data": {"error": "该插件不接受路径凭据"}
        })
    );
}

#[actix_web::test]
async fn feishu_response_shape_hides_duplicate_reason_and_reports_errors() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-feishu"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "feishu").await;
    let payload = json!({
        "header": {"event_id": format!("feishu-{}", fixture.prefix)},
        "msgtype": "text",
        "content": {"text": "飞书消息"},
    });

    let first = send!(app, webhook_request("/webhook/feishu", &payload, &token));
    let first = assert_status!(first, StatusCode::OK);
    assert_eq!(
        first.json(),
        json!({"code": 0, "msg": "success", "data": {}})
    );
    let duplicate = send!(app, webhook_request("/webhook/feishu", &payload, &token));
    let duplicate = assert_status!(duplicate, StatusCode::OK);
    assert_eq!(
        duplicate.json(),
        json!({"code": 0, "msg": "success", "data": {}}),
        "重复投递原因只在 {{errcode, errmsg}} 类响应输出，飞书保持成功形状"
    );
    assert_eq!(
        delivery_count(&fixture, channel_id).await,
        1,
        "重复投递不得新增 delivery"
    );
    let queued: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type = 'push' \
         AND status IN ('Pending', 'Queued')",
    )
    .fetch_one(&fixture.pool)
    .await
    .expect("统计飞书队列任务失败");
    assert_eq!(queued, 1, "重复投递不得再次入队");

    let missing_token = send!(app, webhook_request("/webhook/feishu", &payload, ""));
    let missing_token = assert_status!(missing_token, StatusCode::UNAUTHORIZED);
    assert_eq!(
        missing_token.json(),
        json!({
            "code": 401,
            "msg": "缺少 webhook token",
            "data": {"error": "缺少 webhook token"}
        })
    );
    let bad_token = send!(
        app,
        webhook_request("/webhook/feishu", &payload, "invalid-token")
    );
    let bad_token = assert_status!(bad_token, StatusCode::UNAUTHORIZED);
    assert_eq!(
        bad_token.json(),
        json!({
            "code": 401,
            "msg": "token 无效或通道已停用",
            "data": {"error": "token 无效或通道已停用"}
        })
    );
    let invalid_json = send!(
        app,
        raw_request("/webhook/feishu", b"{not-json".to_vec(), &token)
    );
    let invalid_json = assert_status!(invalid_json, StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid_json.json(),
        json!({
            "code": 400,
            "msg": "请求体不是合法 JSON",
            "data": {"error": "请求体不是合法 JSON"}
        })
    );
    let too_large = send!(
        app,
        raw_request("/webhook/feishu", vec![b' '; 65_537], &token)
    );
    let too_large = assert_status!(too_large, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        too_large.json(),
        json!({
            "code": 413,
            "msg": "请求体过大",
            "data": {"error": "请求体过大"}
        })
    );

    let invalid = send!(
        app,
        webhook_request(
            "/webhook/feishu",
            &json!({"header": {"event_id": format!("feishu-bad-{}", fixture.prefix)}, "msgtype": "text"}),
            &token,
        )
    );
    let invalid = assert_status!(invalid, StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid.json(),
        json!({
            "code": 400,
            "msg": "content.text 不能为空",
            "data": {"error": "content.text 不能为空"}
        })
    );

    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(fixture.mock.calls().len(), 1);
    assert_eq!(
        delivery_count(&fixture, channel_id).await,
        1,
        "鉴权与负载错误不得新增 delivery"
    );
    // 飞书适配器没有 Ignored 分支：飞书不存在可不投递的未订阅事件形态。
}

#[actix_web::test]
async fn invalid_qq_group_snapshot_is_rejected_with_gateway_error() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot = make_bot(&fixture, owner, &[], Some("valid-group")).await;
    let (channel_id, token, _) = make_channel(&fixture, bot, "dingtalk").await;
    sqlx::query(
        "UPDATE channel_targets SET qq_group_openid = ? \
         WHERE channel_id = ? AND target_kind = 'qq_group'",
    )
    .bind("bad/group")
    .bind(channel_id)
    .execute(&fixture.pool)
    .await
    .expect("写入非法群目标失败");
    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "群消息"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    let body: Value = reply.json();
    assert_eq!(body["errcode"], json!(502));
    assert!(
        body["errmsg"]
            .as_str()
            .expect("errmsg 必须是字符串")
            .contains("QQ 群 group_openid 只能包含字母、数字、下划线与连字符"),
        "{body}"
    );
    assert!(fixture.mock.calls().is_empty());
}

#[actix_web::test]
async fn github_ignored_event_returns_ok_shape_without_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-default")).await;
    let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    for (index, action) in ["requested", "in_progress"].into_iter().enumerate() {
        let body = json!({
            "action": action,
            "workflow_run": {"name": "ci"},
            "repository": {"full_name": "acme/widgets"},
            "sender": {"login": "octocat"},
        });
        let signed = signature(&secret, &body);
        let delivery = format!("{}-ignored-{index}", fixture.prefix);
        let reply = send!(
            app,
            github_request_with_delivery(&token, "workflow_run", &delivery, &body, &signed)
        );
        let reply = assert_status!(reply, StatusCode::OK);
        assert_eq!(
            reply.json(),
            json!({"ok": true}),
            "未订阅事件原因不进入 GitHub 平台响应（{action}）"
        );
        assert_eq!(
            delivery_count(&fixture, channel_id).await,
            0,
            "{action} 事件不得创建 delivery"
        );
        let jobs: i64 =
            sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type = 'push'")
                .fetch_one(&fixture.pool)
                .await
                .expect("统计队列任务失败");
        assert_eq!(jobs, 0, "{action} 事件不得入队");
        assert!(fixture.mock.calls().is_empty());
    }
}

#[actix_web::test]
async fn rustfs_accepts_main_flow_credentials_and_keeps_platform_response_shape() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-rustfs"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "rustfs").await;
    let body_a = br#"{"Records":[{"eventName":"s3:ObjectCreated:Put","s3":{"bucket":{"name":"b"},"object":{"key":"a.txt"}}}]}"#.to_vec();
    let body_b = br#"{"Records":[{"eventName":"s3:ObjectCreated:Put","s3":{"bucket":{"name":"b"},"object":{"key":"b.txt"}}}]}"#.to_vec();
    let body_c = br#"{"Records":[{"eventName":"s3:ObjectCreated:Put","s3":{"bucket":{"name":"b"},"object":{"key":"c.txt"}}}]}"#.to_vec();
    let body_d = br#"{"Records":[{"eventName":"s3:ObjectCreated:Put","s3":{"bucket":{"name":"b"},"object":{"key":"d.txt"}}}]}"#.to_vec();

    let header = send!(app, raw_request("/webhook/rustfs", body_a.clone(), &token));
    let header = assert_status!(header, StatusCode::OK);
    assert_eq!(header.json(), json!({"ok": true}));
    let duplicate = send!(app, raw_request("/webhook/rustfs", body_a.clone(), &token));
    let duplicate = assert_status!(duplicate, StatusCode::OK);
    assert_eq!(
        duplicate.json(),
        json!({"ok": true}),
        "重复投递原因只在 {{errcode, errmsg}} 类响应输出"
    );
    assert_eq!(
        delivery_count(&fixture, channel_id).await,
        1,
        "重复请求不得新增 delivery"
    );
    let job_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type = 'push' AND status IN ('Pending', 'Queued')",
    )
    .fetch_one(&fixture.pool)
    .await
    .expect("统计 RustFS 队列任务失败");
    assert_eq!(job_count, 1, "重复请求不得再次入队");

    let missing_token = send!(app, raw_request("/webhook/rustfs", body_b.clone(), ""));
    let missing_token = assert_status!(missing_token, StatusCode::UNAUTHORIZED);
    assert_eq!(
        missing_token.json(),
        json!({"ok": false, "error": "缺少 webhook token"})
    );
    let bad_token = send!(
        app,
        raw_request("/webhook/rustfs", body_b.clone(), "invalid-token")
    );
    let bad_token = assert_status!(bad_token, StatusCode::UNAUTHORIZED);
    assert_eq!(
        bad_token.json(),
        json!({"ok": false, "error": "token 无效或通道已停用"})
    );
    let invalid_json = send!(
        app,
        raw_request("/webhook/rustfs", b"{not-json".to_vec(), &token)
    );
    let invalid_json = assert_status!(invalid_json, StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid_json.json(),
        json!({"ok": false, "error": "请求体不是合法 JSON"})
    );
    let too_large = send!(
        app,
        raw_request("/webhook/rustfs", vec![b' '; 65_537], &token)
    );
    let too_large = assert_status!(too_large, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        too_large.json(),
        json!({"ok": false, "error": "请求体过大"})
    );

    let bearer = TestRequest::default()
        .method(Method::POST)
        .uri("/webhook/rustfs")
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header((header::AUTHORIZATION, format!("Bearer {token}")))
        .set_payload(body_b);
    let bearer = send!(app, bearer);
    assert_status!(bearer, StatusCode::OK);

    let path_uri = format!("/webhook/rustfs/{token}");
    let path = send!(app, raw_request(&path_uri, body_c, ""));
    assert_status!(path, StatusCode::OK);

    let query_uri = format!("/webhook/rustfs?token={token}");
    let query_disabled = send!(app, raw_request(&query_uri, body_d.clone(), ""));
    assert_status!(query_disabled, StatusCode::UNAUTHORIZED);
    fixture.apply_settings(json!({"webhook_allow_query_token": true}));
    let query_enabled = send!(app, raw_request(&query_uri, body_d, ""));
    assert_status!(query_enabled, StatusCode::OK);

    let invalid = send!(
        app,
        raw_request(
            "/webhook/rustfs",
            br#"{"EventName":"s3:ObjectCreated:Put"}"#.to_vec(),
            &token
        )
    );
    let invalid = assert_status!(invalid, StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid.json(),
        json!({"ok": false, "error": "RustFS 事件缺少 Records"})
    );
    assert_eq!(
        delivery_count(&fixture, channel_id).await,
        4,
        "错误请求不得新增 delivery"
    );

    execute_and_clear_pending_legs(&fixture).await;
    assert_eq!(
        fixture.mock.calls().len(),
        4,
        "header、bearer、path 与启用后的 query 各触发一次投递"
    );
    let (source_msgtype, content_text, payload): (String, String, Value) = sqlx::query_as(
        "SELECT source_msgtype, content_text, payload FROM deliveries WHERE channel_id = ? ORDER BY id LIMIT 1",
    )
    .bind(channel_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("读取 RustFS delivery 失败");
    assert_eq!(source_msgtype, "s3:ObjectCreated:Put");
    assert!(content_text.contains("上传"), "{content_text}");
    assert!(content_text.contains("a.txt"), "{content_text}");
    assert_eq!(payload["Records"][0]["s3"]["object"]["key"], json!("a.txt"));
}

#[actix_web::test]
async fn static_assets_security_headers_csp_cache_and_path_traversal() {
    use actix_web::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
    use base64::engine::general_purpose::STANDARD;

    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let temp = std::env::temp_dir().join(format!("qbot-static-{}", uuid::Uuid::new_v4().simple()));
    let root = temp.join("out");
    std::fs::create_dir_all(root.join("about")).unwrap();
    std::fs::create_dir_all(root.join("_next/static/chunks")).unwrap();
    let inline = "console.log(\"index\")";
    let index_html = format!(
        "<!doctype html><html><body><script>{inline}</script><script src=\"/app.js\"></script></body></html>"
    );
    std::fs::write(root.join("index.html"), &index_html).unwrap();
    std::fs::write(root.join("dashboard.html"), "<html>dashboard</html>").unwrap();
    std::fs::write(root.join("about/index.html"), "<html>about</html>").unwrap();
    std::fs::write(root.join("_next/static/chunks/app.js"), "console.log(1)").unwrap();
    std::fs::write(root.join("plain.txt"), "plain").unwrap();
    std::fs::write(root.join("notes..txt"), "dots").unwrap();
    std::fs::write(root.join("apiary"), "apiary-static").unwrap();
    std::fs::write(temp.join("secret.txt"), "TOP-SECRET").unwrap();

    let mut config = (*fixture.state.config).clone();
    config.static_dir = root.clone();
    let state = Arc::new(AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(None),
        fixture.state.http.clone(),
        None,
    ));
    let app = test::init_service(
        App::new()
            .wrap(qbotmessager::web::SecurityHeaders)
            .app_data(web::Data::from(state))
            .configure(qbotmessager::api::configure)
            .configure(qbotmessager::web::configure),
    )
    .await;

    async fn fetch<S, R, B, E>(app: &S, request: R) -> (StatusCode, header::HeaderMap, Vec<u8>)
    where
        S: Service<R, Response = ServiceResponse<B>, Error = E>,
        B: MessageBody,
        E: Debug,
    {
        let response = test::call_service(app, request).await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = test::read_body(response).await.to_vec();
        (status, headers, body)
    }
    let fetch = |uri: &str| {
        let app = &app;
        let request = TestRequest::get().uri(uri).to_request();
        async move { fetch(app, request).await }
    };

    let assert_security_headers = |headers: &header::HeaderMap, uri: &str| {
        for (name, value) in qbotmessager::web::SECURITY_HEADERS {
            let actual = headers
                .get(name)
                .unwrap_or_else(|| panic!("{uri} 缺少安全头 {name}"))
                .to_str()
                .unwrap();
            if name == "content-security-policy" && uri == "/" {
                assert!(
                    actual.starts_with("default-src 'self'; script-src 'self' 'sha256-"),
                    "{uri} 的 CSP 应包含内联脚本哈希：{actual}"
                );
                continue;
            }
            assert_eq!(actual, value, "{uri} 的安全头 {name} 值不一致");
        }
    };

    // 根 HTML：按内联脚本生成 CSP 哈希，HTML 禁止缓存。
    let (status, headers, body) = fetch("/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, index_html.as_bytes());
    assert_security_headers(&headers, "/");
    let csp = headers
        .get(CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    let expected_hash = STANDARD.encode(Sha256::digest(inline.as_bytes()));
    assert!(
        csp.contains(&format!("script-src 'self' 'sha256-{expected_hash}'")),
        "{csp}"
    );
    assert!(!csp.contains("script-src 'self' 'unsafe-inline'"));
    assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-cache");
    assert!(
        headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    // 扁平 HTML、嵌套 index.html、尾斜杠、query 与直接 index.html 访问。
    for uri in ["/dashboard", "/dashboard?x=1"] {
        let (status, headers, body) = fetch(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body, b"<html>dashboard</html>");
        assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-cache");
        assert_security_headers(&headers, uri);
    }
    for uri in ["/about", "/about/"] {
        let (status, headers, body) = fetch(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body, b"<html>about</html>");
        assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-cache");
        let csp = headers
            .get(CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            !csp.contains("'sha256-"),
            "无内联脚本 HTML 不应生成脚本哈希：{uri} {csp}"
        );
        assert_security_headers(&headers, uri);
    }
    let (status, headers, body) = fetch("/index.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, index_html.as_bytes());
    assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-cache");
    let csp = headers
        .get(CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        csp.contains(&format!("script-src 'self' 'sha256-{expected_hash}'")),
        "{csp}"
    );

    // 内容哈希静态资源长期 immutable；普通静态文件缓存 1 小时。
    let (status, headers, body) = fetch("/_next/static/chunks/app.js").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"console.log(1)");
    assert_security_headers(&headers, "/_next/static/chunks/app.js");
    assert_eq!(
        headers.get(CACHE_CONTROL).unwrap(),
        "public, max-age=31536000, immutable"
    );
    assert!(
        !headers
            .get(CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("'sha256-")
    );
    let (status, headers, _) = fetch("/plain.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "public, max-age=3600");

    // 未匹配 API 路由、精确 `/api` 与 `/api/` 返回 JSON 404，且强制 no-store。
    for uri in ["/api/not-found", "/api", "/api/"] {
        let (status, headers, body) = fetch(uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_security_headers(&headers, uri);
        assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-store", "{uri}");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": "接口不存在"}),
            "{uri}"
        );
    }

    // 已注册 API 路由同样带安全头与 no-store。
    let (status, headers, _) = fetch("/api/auth/me").await;
    assert_ne!(status, StatusCode::NOT_FOUND);
    assert_security_headers(&headers, "/api/auth/me");
    assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "no-store");

    // `/apiary` 等前缀相同的普通静态路径不按 API 处理。
    let (status, headers, body) = fetch("/apiary").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"apiary-static");
    assert_eq!(headers.get(CACHE_CONTROL).unwrap(), "public, max-age=3600");

    // 其他未匹配路径返回 text/plain 404。
    let (status, headers, body) = fetch("/missing-page").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_security_headers(&headers, "/missing-page");
    assert_eq!(body, b"Not Found");
    assert!(
        headers
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );

    // 路径穿越变体与含 `..` 的路径段全部拒绝，不泄露根目录之外的文件。
    for uri in [
        "/../secret.txt",
        "/..%2fsecret.txt",
        "/%2e%2e/secret.txt",
        "/about/../../secret.txt",
        "/notes..txt",
        "/%5csecret.txt",
        "/..%5csecret.txt",
        "/%00",
        "/%252e%252e/secret.txt",
        "/%2E%2E/secret.txt",
        "/about//../../secret.txt",
    ] {
        let (status, headers, body) = fetch(uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} 应返回 404");
        assert_security_headers(&headers, uri);
        assert_eq!(body, b"Not Found", "{uri}");
        assert!(
            !body
                .windows(b"TOP-SECRET".len())
                .any(|w| w == b"TOP-SECRET"),
            "{uri} 泄露了根目录之外的 secret"
        );
    }

    let _ = std::fs::remove_dir_all(&temp);
}

#[actix_web::test]
async fn queue_dedupe_key_is_scoped_per_channel() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    // 同一机器人挂两个相同钩子类型的通道：钩子类型的投递 ID 相同也不互相压制。
    let (_channel_a, token_a, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let (_channel_b, token_b, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let msgid = format!("{}-cross", fixture.prefix);
    let body = json!({
        "msgtype": "text",
        "text": {"content": "跨通道去重"},
        "msgid": msgid,
    });

    let first = send!(app, webhook_request("/webhook/dingtalk", &body, &token_a));
    assert_status!(first, StatusCode::OK);
    let second = send!(app, webhook_request("/webhook/dingtalk", &body, &token_b));
    let second = assert_status!(second, StatusCode::OK);
    // 第二条若被误判为重复会返回「重复投递，已忽略」。
    assert_eq!(second.json()["errmsg"], json!("ok"));
    assert!(fixture.mock.calls().is_empty());

    let jobs: Vec<DeliveryLegJob> = sqlx::query_as::<_, (Vec<u8>,)>(
        "SELECT job FROM jobs WHERE job_type = 'push' AND status = 'Pending'",
    )
    .fetch_all(&fixture.pool)
    .await
    .expect("查询队列任务失败")
    .into_iter()
    .map(|(job,)| serde_json::from_slice::<DeliveryLegJob>(&job).expect("队列任务格式错误"))
    .collect();
    assert_eq!(jobs.len(), 2, "两个通道的相同投递 ID 应各自入队");
    let key_a = leg_dedupe_key(jobs[0].delivery_id, jobs[0].leg_id);
    let key_b = leg_dedupe_key(jobs[1].delivery_id, jobs[1].leg_id);
    assert_ne!(key_a, key_b, "跨通道的投递任务必须使用独立 delivery");

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn queue_full_asks_sender_to_retry() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue_limits(Some(1), 1).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let queue = fixture.state.queue.as_ref().expect("测试夹具必须配置队列");
    let pending = DeliveryLegJob::new(
        1,
        1,
        Provider::Qq,
        bot_id.account_id,
        owner,
        vec![1],
        qbotmessager::services::delivery::job::RenderedLegContent {
            msg_type: 0,
            content: "占用队列".to_string(),
            markdown: None,
        },
        Utc::now().timestamp(),
    )
    .expect("队列任务必须有效");
    assert!(
        queue
            .enqueue(pending, &uuid::Uuid::new_v4().simple().to_string(), 1, 1)
            .await
            .expect("预置任务应成功入队")
    );

    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "积压"}}),
            &token,
        )
    );
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["errcode"], json!(503));
    assert!(fixture.mock.calls().is_empty());
}

#[actix_web::test]
async fn queue_limits_follow_runtime_settings_immediately() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue_limits(Some(2), 2).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let send_text = |token: &str, text: &str| {
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": text}}),
            token,
        )
    };
    assert_status!(send!(app, send_text(&token, "一")), StatusCode::OK);
    assert_status!(send!(app, send_text(&token, "二")), StatusCode::OK);

    // 调低上限后下一次入队立即按新上限判定为满。
    fixture.apply_settings(json!({
        "push_queue_max": 1,
        "push_queue_max_per_user": 1,
    }));
    let blocked = send!(app, send_text(&token, "三"));
    let blocked = assert_status!(blocked, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(blocked.json()["errcode"], json!(503));

    // 调高上限后无需重启，下一次入队立即通过。
    fixture.apply_settings(json!({
        "push_queue_max": 4,
        "push_queue_max_per_user": 4,
    }));
    assert_status!(send!(app, send_text(&token, "四")), StatusCode::OK);

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn failover_queue_unavailable_returns_503_and_parallel_requires_migration() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-queue"], None).await;
    let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    link_wechat_destination(&fixture, channel_id, bot_id).await;

    let body = ping_payload();
    let signed = signature(&secret, &body);
    sqlx::query("UPDATE channels SET mode = 'failover', primary_provider = 'qq' WHERE id = ?")
        .bind(channel_id)
        .execute(&fixture.pool)
        .await
        .expect("更新测试通道投递模式失败");
    let delivery = format!("msg-{}-failover", fixture.prefix);
    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["ok"], json!(false));
    assert_eq!(reply.json()["error"], json!("推送队列繁忙，请稍后重试"));
    let failover_delivery_id: i64 = sqlx::query_scalar(
        "SELECT id FROM deliveries WHERE channel_id = ? AND provider_delivery_id = ?",
    )
    .bind(channel_id)
    .bind(&delivery)
    .fetch_one(&fixture.pool)
    .await
    .expect("failover 队列不可用时应保留 delivery 等待补派");
    let dispatch_state: String = sqlx::query_scalar(
        "SELECT dispatch_state FROM delivery_legs WHERE delivery_id = ? ORDER BY id LIMIT 1",
    )
    .bind(failover_delivery_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询 failover leg 派发状态失败");
    assert_eq!(dispatch_state, "failed");

    sqlx::query("UPDATE channels SET mode = 'parallel', primary_provider = NULL WHERE id = ?")
        .bind(channel_id)
        .execute(&fixture.pool)
        .await
        .expect("更新历史并行通道失败");
    let delivery = format!("msg-{}-parallel", fixture.prefix);
    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &delivery, &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert_eq!(reply.json()["ok"], json!(false));
    assert!(
        reply.json()["error"]
            .as_str()
            .is_some_and(|message| message.contains("parallel 模式已移除"))
    );
    let parallel_deliveries: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE request_id = ?")
            .bind(&delivery)
            .fetch_one(&fixture.pool)
            .await
            .expect("统计并行请求 delivery 失败");
    assert_eq!(parallel_deliveries, 0);
    assert!(
        fixture.mock.calls().is_empty(),
        "主备与历史并行通道都不得绕过队列同步发送"
    );
}

#[actix_web::test]
async fn queue_per_user_full_returns_busy_only_for_that_owner() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue_limits(Some(10), 1).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner_a = make_user(&fixture).await;
    let bot_a = make_bot(&fixture, owner_a, &["u-a"], None).await;
    let (_channel_a, token_a, _) = make_channel(&fixture, bot_a, "dingtalk").await;
    let owner_b = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("{}-b@example.com", fixture.prefix))
    .bind(format!("{}-b", fixture.prefix))
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入第二个测试账号失败")
    .last_insert_id() as i64;
    let bot_b = make_bot(&fixture, owner_b, &["u-b"], None).await;
    let (_channel_b, token_b, _) = make_channel(&fixture, bot_b, "dingtalk").await;

    let send_text = |token: &str, text: &str| {
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": text}}),
            token,
        )
    };
    assert_status!(send!(app, send_text(&token_a, "A1")), StatusCode::OK);
    let blocked = send!(app, send_text(&token_a, "A2"));
    let blocked = assert_status!(blocked, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(blocked.json()["errcode"], json!(503));
    assert_status!(send!(app, send_text(&token_b, "B1")), StatusCode::OK);
    assert!(fixture.mock.calls().is_empty());

    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn queue_per_user_limit_does_not_block_other_users() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue_limits(Some(10), 2).await;
    clear_push_jobs(&fixture.pool).await;
    let queue = fixture.state.queue.as_ref().expect("测试夹具必须配置队列");
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-queue"], None).await;
    let account_id = bot_id.account_id;
    let mut leg_id = 0_i64;
    let mut job = |owner_user_id: i64| {
        leg_id += 1;
        DeliveryLegJob::new(
            1,
            leg_id,
            Provider::Qq,
            account_id,
            owner_user_id,
            vec![1],
            qbotmessager::services::delivery::job::RenderedLegContent {
                msg_type: 0,
                content: "队列公平性".to_string(),
                markdown: None,
            },
            Utc::now().timestamp(),
        )
        .expect("队列任务必须有效")
    };

    let owner_a = 900_001;
    let owner_b = 900_002;
    let key = || uuid::Uuid::new_v4().simple().to_string();
    for _ in 0..2 {
        let id = key();
        assert!(
            queue
                .enqueue(job(owner_a), &id, 10, 2)
                .await
                .expect("用户 A 的前两条应入队")
        );
    }
    let over = key();
    assert!(matches!(
        queue.enqueue(job(owner_a), &over, 10, 2).await,
        Err(QueueError::OwnerFull(2))
    ));
    let other = key();
    assert!(
        queue
            .enqueue(job(owner_b), &other, 10, 2)
            .await
            .expect("其他用户不应被单用户配额阻塞")
    );
    assert_eq!(queue.pending_for_user(owner_a).await.unwrap(), 2);
    assert_eq!(queue.pending_for_user(owner_b).await.unwrap(), 1);

    clear_push_jobs(&fixture.pool).await;
}

// --------------------------------------------------------- 长度限制（HTTP 全链路）

#[actix_web::test]
async fn webhook_applies_markdown_length_limit() {
    // 覆盖 test_renderer.py::test_truncation_limits 的 HTTP 侧行为
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "wecom").await;
    fixture.apply_settings(json!({"markdown_max_len": 100}));

    let content = "字".repeat(500);
    let reply = send!(
        app,
        webhook_request(
            "/webhook/wecom",
            &json!({"msgtype": "markdown", "markdown": {"content": content}}),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;

    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    let rendered = calls[0].body["markdown"]["content"]
        .as_str()
        .expect("Markdown 消息缺少 markdown.content");
    assert_eq!(rendered.chars().count(), 100);
    assert!(rendered.ends_with("（内容过长已截断）"));
}

#[actix_web::test]
async fn webhook_applies_text_length_limit() {
    // 覆盖 test_renderer.py 的纯文本长度上限语义
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    fixture.apply_settings(json!({"text_max_len": 50}));

    let content = "a".repeat(200);
    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": content}}),
            &token,
        )
    );
    assert_status!(reply, StatusCode::OK);
    execute_and_clear_pending_legs(&fixture).await;

    let calls = fixture.mock.calls();
    assert_eq!(calls.len(), 1);
    let rendered = calls[0].body["content"]
        .as_str()
        .expect("纯文本消息缺少 content");
    assert_eq!(rendered.chars().count(), 50);
    assert!(rendered.ends_with("（内容过长已截断）"));
}

// ---------------------------------------------------------------- Markdown 清洗

#[test]
fn degrades_table_to_list() {
    let content = "指标|值\n|磁盘|90%|\n|CPU|12%|\n";
    assert!(degrade_tables(content).starts_with("指标|值"));

    let table = "|指标|值|\n|---|:---:|\n|磁盘|90%|\n|CPU|12%|";
    assert_eq!(
        degrade_tables(table),
        "- **指标**：磁盘，**值**：90%\n- **指标**：CPU，**值**：12%"
    );
}

#[test]
fn strips_html_and_images() {
    let content = "<font color=\"warning\">警告</font>\n![图](https://img.example.com/a.png)";
    let cleaned = sanitize_markdown(content, None);
    assert!(!cleaned.contains("<font"));
    assert!(cleaned.contains("警告"));
    assert!(cleaned.contains("（图片：图）"));
    assert!(!cleaned.contains("https://img.example.com/a.png"));
}

#[test]
fn truncates_with_suffix() {
    let cleaned = sanitize_markdown(&"a".repeat(100), Some(20));
    assert!(cleaned.ends_with("（内容过长已截断）"));
    assert_eq!(cleaned.chars().count(), 20);
}

#[test]
fn sanitize_text_removes_control_chars_and_blank_lines() {
    let raw = "第一行\x00\n\n\n\n第二行\r\n";
    assert_eq!(sanitize_text(raw, None), "第一行\n\n第二行");
}

// -------------------------------------------------------------- 渲染（QQ 消息体）

#[test]
fn markdown_message_uses_msg_type_2_with_empty_content() {
    let payload = render_qq(&UnifiedMessage::markdown("**磁盘** 90%").with_title("消息"));
    assert_eq!(payload.msg_type, MSG_TYPE_MARKDOWN);
    let body = payload.to_dict();
    assert_eq!(body["msg_type"], json!(2));
    assert_eq!(body["content"], json!(""));
    assert_eq!(
        body["markdown"]["content"],
        json!("### 消息\n\n**磁盘** 90%")
    );
}

#[test]
fn text_message_uses_msg_type_0() {
    let payload = render_qq(&UnifiedMessage::text("内容").with_title("标题"));
    assert_eq!(payload.msg_type, MSG_TYPE_TEXT);
    let body = payload.to_dict();
    assert_eq!(body["msg_type"], json!(0));
    assert_eq!(body["content"], json!("标题\n内容"));
    assert!(body.get("markdown").is_none());
}

#[test]
fn markdown_empty_after_sanitize_falls_back_to_text() {
    let payload = render_qq(&UnifiedMessage::markdown("<div></div>"));
    assert_eq!(payload.msg_type, MSG_TYPE_TEXT);
}

#[test]
fn empty_message_gets_placeholder() {
    let payload = render_qq(&UnifiedMessage::text(""));
    assert_eq!(payload.content, "（消息内容为空）");
}

#[test]
fn truncation_limits() {
    let payload = render_qq_with_limits(&UnifiedMessage::markdown("字".repeat(500)), 100, 2000);
    assert!(payload.markdown.is_some());
    assert_eq!(payload.markdown.as_ref().unwrap().chars().count(), 100);
}

// ------------------------------------------------------------------ 钩子适配器

fn parse_hook_type(hook_type: &str, payload: &Value) -> Result<UnifiedMessage, AdapterError> {
    parse_event(hook_type, "", payload)
}

fn parse_event(
    hook_type: &str,
    event: &str,
    payload: &Value,
) -> Result<UnifiedMessage, AdapterError> {
    match hook_type {
        "dingtalk" => DingTalkAdapter::new().parse(payload, event),
        "wecom" => WeComAdapter::new().parse(payload, event),
        "feishu" => FeishuAdapter::new().parse(payload, event),
        "github" => GitHubAdapter::new().parse(payload, event),
        other => panic!("未知测试钩子类型：{other}"),
    }
}

fn assert_payload_error(result: Result<UnifiedMessage, AdapterError>) {
    let error = result.expect_err("期望负载错误");
    assert!(
        matches!(error, AdapterError::Payload(_)),
        "期望 Payload 错误，实际 {error:?}"
    );
}

fn assert_ignored(result: Result<UnifiedMessage, AdapterError>) {
    let error = result.expect_err("期望忽略事件");
    assert!(
        matches!(error, AdapterError::Ignored(_)),
        "期望 Ignored 错误，实际 {error:?}"
    );
}

// 钉钉 ---------------------------------------------------------------------

#[test]
fn dingtalk_text_with_mentions() {
    let message = parse_hook_type(
        "dingtalk",
        &json!({
            "msgtype": "text",
            "text": {"content": "磁盘消息"},
            "at": {"atMobiles": ["user-a"], "isAtAll": false},
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_TEXT);
    assert_eq!(message.body, "磁盘消息 @user-a");
    assert_eq!(message.mentions, ["user-a"]);
    assert_eq!(message.source_msgtype, "text");
}

#[test]
fn dingtalk_markdown_keeps_title_separate() {
    let message = parse_hook_type(
        "dingtalk",
        &json!({
            "msgtype": "markdown",
            "markdown": {"title": "消息", "text": "### 磁盘\n> 90%"},
            "at": {"atUserIds": ["user-b"]},
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert_eq!(message.title.as_deref(), Some("消息"));
    assert!(!message.body.contains("### 消息"));
    assert_eq!(message.mentions, ["user-b"]);
    assert!(message.body.ends_with("@user-b"));
}

#[test]
fn dingtalk_link_and_action_card() {
    let link = parse_hook_type(
        "dingtalk",
        &json!({
            "msgtype": "link",
            "link": {
                "title": "发布失败",
                "text": "流水线 #12",
                "messageUrl": "https://ci.example.com/12",
                "picUrl": "https://ci.example.com/12.png",
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(link.fmt, FMT_MARKDOWN);
    assert_eq!(link.title.as_deref(), Some("发布失败"));
    assert!(link.body.contains("[查看详情](https://ci.example.com/12)"));
    assert_eq!(link.attachments[0].kind, "image");

    let card = parse_hook_type(
        "dingtalk",
        &json!({
            "msgtype": "actionCard",
            "actionCard": {
                "title": "审批",
                "text": "请确认",
                "singleTitle": "查看",
                "singleURL": "https://oa.example.com/1",
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(card.fmt, FMT_MARKDOWN);
    assert!(card.body.contains("- [查看](https://oa.example.com/1)"));
}

#[test]
fn dingtalk_feed_card_and_unknown_type() {
    let feed = parse_hook_type(
        "dingtalk",
        &json!({
            "msgtype": "feedCard",
            "feedCard": {"links": [{"title": "a", "messageURL": "https://a.example.com"}]},
        }),
    )
    .expect("解析成功");
    assert_eq!(feed.fmt, FMT_MARKDOWN);
    assert_eq!(feed.body, "- [a](https://a.example.com)");

    assert_payload_error(parse_hook_type(
        "dingtalk",
        &json!({"msgtype": "video", "video": {}}),
    ));
}

// 企业微信 -----------------------------------------------------------------

#[test]
fn wecom_text_strips_mention_tags() {
    let message = parse_hook_type(
        "wecom",
        &json!({
            "msgtype": "text",
            "text": {
                "content": "服务 <@all> 异常 <@zhangsan>",
                "mentioned_list": ["@all", "lisi"],
                "mentioned_mobile_list": ["13800000000"],
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_TEXT);
    assert!(!message.body.contains("<@"));
    assert!(message.body.starts_with("服务 异常"));
    assert_eq!(
        message.mentions,
        ["所有人", "zhangsan", "lisi", "13800000000"]
    );
    assert_eq!(message.body.matches("@所有人").count(), 1);
}

#[test]
fn wecom_markdown_v2_degrades_tables() {
    let message = parse_hook_type(
        "wecom",
        &json!({
            "msgtype": "markdown_v2",
            "markdown_v2": {"content": "|指标|值|\n|---|---|\n|CPU|90%|"},
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert_eq!(message.body, "- **指标**：CPU，**值**：90%");
}

#[test]
fn wecom_news_image_and_template_card() {
    let news = parse_hook_type(
        "wecom",
        &json!({
            "msgtype": "news",
            "news": {
                "articles": [
                    {"title": "n1", "description": "d1", "url": "https://n1.example.com"}
                ]
            },
        }),
    )
    .expect("解析成功");
    assert!(news.body.contains("- [n1](https://n1.example.com)"));

    let image = parse_hook_type(
        "wecom",
        &json!({"msgtype": "image", "image": {"media_id": "m-1", "content": ""}}),
    )
    .expect("解析成功");
    assert_eq!(image.fmt, FMT_TEXT);
    assert_eq!(image.body, "[图片]");
    assert_eq!(image.attachments[0].media_id.as_deref(), Some("m-1"));

    let card = parse_hook_type(
        "wecom",
        &json!({
            "msgtype": "template_card",
            "template_card": {
                "main_title": {"title": "构建", "desc": "成功"},
                "sub_title_text": "分支 main",
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(card.fmt, FMT_MARKDOWN);
    assert_eq!(card.title.as_deref(), Some("构建"));
    assert!(!card.body.contains("### 构建"));
    assert!(card.body.contains("**分支 main**"));
}

#[test]
fn wecom_unknown_type() {
    assert_payload_error(parse_hook_type(
        "wecom",
        &json!({"msgtype": "video", "video": {"media_id": "x"}}),
    ));
}

// 飞书 ---------------------------------------------------------------------

#[test]
fn feishu_text_replaces_at_tags() {
    let message = parse_hook_type(
        "feishu",
        &json!({"msg_type": "text", "content": {"text": "hi <at user_id=\"ou_1\">张三</at>"}}),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_TEXT);
    assert_eq!(message.body, "hi @张三");
    assert_eq!(message.mentions, ["张三"]);
}

#[test]
fn feishu_post_renders_inline_elements() {
    let message = parse_hook_type(
        "feishu",
        &json!({
            "msg_type": "post",
            "content": {
                "post": {
                    "zh_cn": {
                        "title": "每日报表",
                        "content": [
                            [
                                {"tag": "text", "text": "访问量 "},
                                {"tag": "a", "text": "详情", "href": "https://x.example.com"},
                            ],
                            [{"tag": "md", "text": "**环比 +5%**"}],
                            [{"tag": "hr"}],
                        ],
                    }
                }
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert_eq!(message.title.as_deref(), Some("每日报表"));
    assert!(
        message
            .body
            .contains("访问量 [详情](https://x.example.com)")
    );
    assert!(message.body.contains("**环比 +5%**"));
    assert!(message.body.contains("---"));
}

#[test]
fn feishu_interactive_card() {
    let message = parse_hook_type(
        "feishu",
        &json!({
            "msg_type": "interactive",
            "card": {
                "header": {"title": {"tag": "plain_text", "content": "值班提醒"}},
                "elements": [{"tag": "div", "text": {"tag": "lark_md", "content": "**张三**"}}],
            },
        }),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert_eq!(message.title.as_deref(), Some("值班提醒"));
    assert!(message.body.contains("**张三**"));
    assert!(!message.body.contains("### 值班提醒"));
}

#[test]
fn feishu_share_chat_and_post_media_tags() {
    let share = parse_hook_type(
        "feishu",
        &json!({"msg_type": "share_chat", "content": {"share_chat_id": "oc_1"}}),
    )
    .expect("解析成功");
    assert_eq!(share.body, "[群聊分享] oc_1");

    let post = parse_hook_type(
        "feishu",
        &json!({
            "msg_type": "post",
            "content": {
                "post": {
                    "zh_cn": {
                        "content": [
                            [
                                {"tag": "at", "user_id": "ou_1", "user_name": "张三"},
                                {"tag": "img", "image_key": "img_1"},
                            ]
                        ]
                    }
                }
            },
        }),
    )
    .expect("解析成功");
    assert!(post.body.contains("@张三"));
    assert!(post.body.contains("[图片](img_1)"));
}

#[test]
fn feishu_unknown_type() {
    assert_payload_error(parse_hook_type(
        "feishu",
        &json!({"msg_type": "audio", "content": {}}),
    ));
}

// GitHub -------------------------------------------------------------------

fn github_payload() -> Value {
    json!({
        "repository": {"full_name": "acme/widgets"},
        "sender": {"login": "octocat"},
    })
}

fn github_payload_with(extra: Value) -> Value {
    let mut payload = github_payload();
    if let Value::Object(extra) = extra {
        let object = payload.as_object_mut().expect("GitHub 负载必须是对象");
        for (key, value) in extra {
            object.insert(key, value);
        }
    }
    payload
}

#[test]
fn github_ping() {
    let message = parse_event(
        "github",
        "ping",
        &github_payload_with(json!({
            "zen": "Keep it logically awesome.",
            "hook_id": 42,
        })),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert!(
        message
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("接入成功")
    );
    assert!(message.body.contains("acme/widgets"));
    assert!(message.body.contains("Keep it logically awesome."));
    assert_eq!(message.source_msgtype, "ping");
}

#[test]
fn github_push_lists_commits_and_compare() {
    let commits = (0..7)
        .map(|index| {
            json!({
                "id": format!("{index:040x}"),
                "message": format!("fix #{index}\n\n细节"),
                "author": {"name": "Alice"},
            })
        })
        .collect::<Vec<_>>();
    let message = parse_event(
        "github",
        "push",
        &github_payload_with(json!({
            "ref": "refs/heads/main",
            "before": "a".repeat(40),
            "after": "b".repeat(40),
            "commits": commits,
            "compare": "https://github.com/acme/widgets/compare/a...b",
        })),
    )
    .expect("解析成功");
    assert_eq!(message.title.as_deref(), Some("acme/widgets 推送 main"));
    assert!(message.body.contains("octocat"));
    assert!(message.body.contains("7 个提交"));
    assert!(message.body.contains("fix #0"));
    assert!(!message.body.contains("fix #5"));
    assert!(message.body.contains("另有 2 条提交"));
    assert!(message.body.contains("[查看对比]"));
    assert_eq!(message.source_msgtype, "push");
}

#[test]
fn github_push_deleted_branch() {
    let message = parse_event(
        "github",
        "push",
        &github_payload_with(json!({
            "ref": "refs/heads/feature",
            "deleted": true,
            "commits": [],
        })),
    )
    .expect("解析成功");
    assert!(
        message
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("删除分支")
    );
    assert!(message.body.contains("feature"));
}

#[test]
fn github_pull_request_merged_uses_merger() {
    let message = parse_event(
        "github",
        "pull_request",
        &github_payload_with(json!({
            "action": "closed",
            "number": 12,
            "pull_request": {
                "number": 12,
                "title": "新增登录",
                "html_url": "https://github.com/acme/widgets/pull/12",
                "merged": true,
                "merged_by": {"login": "maintainer"},
            },
        })),
    )
    .expect("解析成功");
    assert_eq!(message.title.as_deref(), Some("acme/widgets PR #12"));
    assert!(message.body.contains("maintainer"));
    assert!(message.body.contains("合并"));
    assert_eq!(message.source_msgtype, "pull_request.closed");
}

#[test]
fn github_issues_and_release() {
    let issue = parse_event(
        "github",
        "issues",
        &github_payload_with(json!({
            "action": "opened",
            "issue": {
                "number": 7,
                "title": "按钮错位",
                "html_url": "https://github.com/acme/widgets/issues/7",
            },
        })),
    )
    .expect("解析成功");
    assert!(
        issue
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("Issue #7")
    );
    assert!(issue.body.contains("打开"));

    let release = parse_event(
        "github",
        "release",
        &github_payload_with(json!({
            "action": "published",
            "release": {
                "tag_name": "v1.2.0",
                "name": "v1.2.0",
                "html_url": "https://github.com/acme/widgets/releases/v1.2.0",
                "body": "修复若干问题",
            },
        })),
    )
    .expect("解析成功");
    assert!(
        release
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("Release v1.2.0")
    );
    assert!(release.body.contains("修复若干问题"));
    assert_eq!(release.source_msgtype, "release.published");
}

#[test]
fn github_workflow_run_completed_only() {
    let message = parse_event(
        "github",
        "workflow_run",
        &github_payload_with(json!({
            "action": "completed",
            "workflow_run": {
                "name": "CI",
                "conclusion": "failure",
                "head_branch": "main",
                "html_url": "https://github.com/acme/widgets/actions/runs/1",
            },
        })),
    )
    .expect("解析成功");
    assert!(
        message
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("工作流 CI 失败")
    );
    assert!(message.body.contains("main"));

    assert_ignored(parse_event(
        "github",
        "workflow_run",
        &github_payload_with(json!({
            "action": "in_progress",
            "workflow_run": {"name": "CI"},
        })),
    ));
}

#[test]
fn github_workflow_job_status() {
    let message = parse_event(
        "github",
        "workflow_job",
        &github_payload_with(json!({
            "action": "completed",
            "workflow_job": {
                "name": "build",
                "status": "completed",
                "conclusion": "success",
                "head_branch": "main",
                "html_url": "https://github.com/acme/widgets/actions/runs/1/job/2",
            },
        })),
    )
    .expect("解析成功");
    assert!(
        message
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("工作流任务 build 成功")
    );
    assert!(message.body.contains("main"));
    assert_eq!(message.source_msgtype, "workflow_job.completed");

    let running = parse_event(
        "github",
        "workflow_job",
        &github_payload_with(json!({
            "action": "in_progress",
            "workflow_job": {"name": "build", "status": "in_progress"},
        })),
    )
    .expect("解析成功");
    assert!(
        running
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("build 进行中")
    );
}

#[test]
fn github_generic_event_and_missing_header() {
    let message = parse_event(
        "github",
        "deployment",
        &github_payload_with(json!({
            "action": "created",
            "deployment": {
                "environment": "production",
                "html_url": "https://github.com/acme/widgets/deployments/1",
            },
        })),
    )
    .expect("解析成功");
    assert_eq!(message.fmt, FMT_MARKDOWN);
    assert_eq!(message.title.as_deref(), Some("acme/widgets 部署"));
    assert!(message.body.contains("octocat"));
    assert!(message.body.contains("创建"));
    assert!(
        message
            .body
            .contains("[production](https://github.com/acme/widgets/deployments/1)")
    );
    assert_eq!(message.source_msgtype, "deployment.created");

    let unknown = parse_event(
        "github",
        "future_event",
        &github_payload_with(json!({"action": "happened"})),
    )
    .expect("解析成功");
    assert_eq!(unknown.title.as_deref(), Some("acme/widgets future_event"));
    assert!(unknown.body.contains("octocat"));
    assert_eq!(unknown.source_msgtype, "future_event.happened");

    assert_payload_error(parse_hook_type("github", &github_payload()));
}

#[actix_web::test]
async fn webhook_token_header_and_github_delivery_are_trimmed() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &[], Some("g-trim")).await;
    let (channel_id, token, secret) = make_channel(&fixture, bot_id, "github").await;
    let secret = secret.expect("GitHub 通道必须有签名密钥");
    let body = ping_payload();
    let signed = signature(&secret, &body);
    let delivery = format!("{}-trim", fixture.prefix);

    let reply = send!(
        app,
        github_request_with_delivery(&token, "ping", &format!("  {delivery}  "), &body, &signed)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"ok": true}));
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT provider_delivery_id FROM deliveries WHERE channel_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(channel_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询 GitHub 投递 ID 失败");
    assert_eq!(stored.as_deref(), Some(delivery.as_str()));

    let (feishu_channel, feishu_token, _) = make_channel(&fixture, bot_id, "feishu").await;
    let feishu_body = json!({"msg_type": "text", "content": {"text": "头部空白裁剪"}});
    let reply = send!(
        app,
        webhook_request(
            "/webhook/feishu",
            &feishu_body,
            &format!("  {feishu_token}  ")
        )
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(
        reply.json(),
        json!({"code": 0, "msg": "success", "data": {}})
    );
    let count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE channel_id = ?")
            .bind(feishu_channel)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询飞书投递计数失败");
    assert_eq!(count, 1);
    execute_and_clear_pending_legs(&fixture).await;
}

#[actix_web::test]
async fn webhook_snapshot_rejects_owner_mismatch_without_creating_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let other = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("{}-other@example.com", fixture.prefix))
    .bind(format!("{}-other", fixture.prefix))
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入第二测试账号失败")
    .last_insert_id() as i64;
    let payload = json!({"msgtype": "text", "text": {"content": "归属不一致"}});

    let other_account = make_snapshot_qq_account(
        &fixture,
        other,
        &format!("mismatch-account-{}", fixture.prefix),
        true,
    )
    .await;
    let owner_recipient = make_snapshot_recipient(&fixture, owner, "通道所有者接收人").await;
    make_snapshot_binding(
        &fixture,
        owner_recipient,
        other_account,
        &format!("mismatch-account-openid-{}", fixture.prefix),
    )
    .await;
    let (account_channel, account_token) =
        make_snapshot_channel(&fixture, owner, other_account, Some(owner_recipient)).await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &account_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert!(
        reply.text().contains("不属于通道所有者"),
        "{}",
        reply.text()
    );
    assert_eq!(delivery_count(&fixture, account_channel).await, 0);

    let owner_account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("mismatch-recipient-{}", fixture.prefix),
        true,
    )
    .await;
    let other_recipient = make_snapshot_recipient(&fixture, other, "他人接收人").await;
    make_snapshot_binding(
        &fixture,
        other_recipient,
        owner_account,
        &format!("mismatch-recipient-openid-{}", fixture.prefix),
    )
    .await;
    let (recipient_channel, recipient_token) =
        make_snapshot_channel(&fixture, owner, owner_account, Some(other_recipient)).await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &recipient_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert!(
        reply.text().contains("接收人不属于通道所有者"),
        "{}",
        reply.text()
    );
    assert_eq!(delivery_count(&fixture, recipient_channel).await, 0);

    let missing_account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("mismatch-missing-{}", fixture.prefix),
        true,
    )
    .await;
    let missing_recipient = make_snapshot_recipient(&fixture, owner, "已删除接收人").await;
    make_snapshot_binding(
        &fixture,
        missing_recipient,
        missing_account,
        &format!("mismatch-missing-openid-{}", fixture.prefix),
    )
    .await;
    let (missing_channel, missing_token) =
        make_snapshot_channel(&fixture, owner, missing_account, Some(missing_recipient)).await;
    let mut connection = fixture.pool.acquire().await.expect("获取测试连接失败");
    sqlx::query("SET SESSION FOREIGN_KEY_CHECKS = 0")
        .execute(&mut *connection)
        .await
        .expect("关闭外键检查失败");
    sqlx::query("DELETE FROM recipients WHERE id = ?")
        .bind(missing_recipient)
        .execute(&mut *connection)
        .await
        .expect("删除目标接收人失败");
    sqlx::query("SET SESSION FOREIGN_KEY_CHECKS = 1")
        .execute(&mut *connection)
        .await
        .expect("恢复外键检查失败");
    drop(connection);
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &missing_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert!(
        reply.text().contains("通道目标的接收人不存在"),
        "{}",
        reply.text()
    );
    assert_eq!(delivery_count(&fixture, missing_channel).await, 0);
}

#[actix_web::test]
async fn webhook_snapshot_rejects_unreadable_qq_and_wechat_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let payload = json!({"msgtype": "text", "text": {"content": "凭据损坏"}});

    let qq_account = make_snapshot_qq_account(
        &fixture,
        owner,
        &format!("broken-credential-{}", fixture.prefix),
        true,
    )
    .await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = 'enc1:broken' WHERE delivery_account_id = ?",
    )
    .bind(qq_account)
    .execute(&fixture.pool)
    .await
    .expect("写入损坏 QQ 凭据失败");
    let qq_recipient = make_snapshot_recipient(&fixture, owner, "QQ 凭据接收人").await;
    make_snapshot_binding(
        &fixture,
        qq_recipient,
        qq_account,
        &format!("broken-credential-openid-{}", fixture.prefix),
    )
    .await;
    let (qq_channel, qq_token) =
        make_snapshot_channel(&fixture, owner, qq_account, Some(qq_recipient)).await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &qq_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert_eq!(delivery_count(&fixture, qq_channel).await, 0);

    let wechat_account = make_snapshot_wechat_account(
        &fixture,
        owner,
        &format!("broken-wechat-{}", fixture.prefix),
        true,
        "enc1:broken",
    )
    .await;
    let wechat_recipient = make_snapshot_recipient(&fixture, owner, "微信凭据接收人").await;
    make_snapshot_wechat_binding(
        &fixture,
        wechat_recipient,
        wechat_account,
        &format!("broken-wechat-openid-{}", fixture.prefix),
    )
    .await;
    let (wechat_channel, wechat_token) = make_snapshot_channel_for_provider(
        &fixture,
        owner,
        "wechat_ilink",
        wechat_account,
        Some(wechat_recipient),
    )
    .await;
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &payload, &wechat_token)
    );
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(reply.text().contains("投递配置不可用"), "{}", reply.text());
    assert_eq!(delivery_count(&fixture, wechat_channel).await, 0);
}

#[actix_web::test]
async fn webhook_plugin_state_database_error_returns_503() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(None).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-default"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    sqlx::query("RENAME TABLE plugins TO plugins_p0_webhook_error_backup")
        .execute(&fixture.pool)
        .await
        .expect("临时重命名 plugins 表失败");
    let reply = send!(
        app,
        webhook_request(
            "/webhook/dingtalk",
            &json!({"msgtype": "text", "text": {"content": "插件查询失败"}}),
            &token,
        )
    );
    sqlx::query("RENAME TABLE plugins_p0_webhook_error_backup TO plugins")
        .execute(&fixture.pool)
        .await
        .expect("恢复 plugins 表失败");
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["errcode"], json!(503));
    assert_eq!(reply.json()["errmsg"], json!("数据库繁忙，请稍后重试"));
    assert_eq!(delivery_count(&fixture, channel_id).await, 0);
}

#[actix_web::test]
async fn rustfs_queue_unavailable_keeps_platform_shape_and_records_delivery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-rustfs-503"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "rustfs").await;
    let body = br#"{"Records":[{"eventName":"s3:ObjectCreated:Put","s3":{"bucket":{"name":"b"},"object":{"key":"queued.txt"}}}]}"#.to_vec();

    let reply = send!(app, raw_request("/webhook/rustfs", body, &token));
    let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.json(),
        json!({"ok": false, "error": "推送队列繁忙，请稍后重试"})
    );
    assert!(fixture.mock.calls().is_empty());
    assert_eq!(delivery_count(&fixture, channel_id).await, 1);
    let dispatch_state: String = sqlx::query_scalar(
        "SELECT dispatch_state FROM delivery_legs WHERE delivery_id = \
         (SELECT id FROM deliveries WHERE channel_id = ? ORDER BY id DESC LIMIT 1) ORDER BY id LIMIT 1",
    )
    .bind(channel_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询 RustFS leg 派发状态失败");
    assert_eq!(dispatch_state, "failed");
}

#[actix_web::test]
async fn content_length_precheck_non_numeric_fallback_and_oversized_body() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-length"], None).await;
    let (channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;
    let body = json!({"msgtype": "text", "text": {"content": "长度检查"}});

    // 声明长度超限时直接 413，不读取实际请求体。
    let declared = send!(
        app,
        json_request("/webhook/dingtalk", &body)
            .insert_header((header::CONTENT_LENGTH, "65537"))
            .insert_header(("X-Webhook-Token", token.as_str()))
    );
    let declared = assert_status!(declared, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        declared.json(),
        json!({"errcode": 413, "errmsg": "请求体过大"})
    );
    assert_eq!(delivery_count(&fixture, channel_id).await, 0);

    // 非纯数字 Content-Length 视为缺失，回退到读体时的上限检查。
    let non_numeric = send!(
        app,
        json_request("/webhook/dingtalk", &body)
            .insert_header((header::CONTENT_LENGTH, "65537x"))
            .insert_header(("X-Webhook-Token", token.as_str()))
    );
    let non_numeric = assert_status!(non_numeric, StatusCode::OK);
    assert_eq!(non_numeric.json()["errmsg"], json!("ok"));
    assert_eq!(delivery_count(&fixture, channel_id).await, 1);

    // 未声明长度但实际超限时在读体阶段返回 413。
    let oversized = send!(
        app,
        raw_request("/webhook/dingtalk", vec![b' '; 65_537], &token)
    );
    let oversized = assert_status!(oversized, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        oversized.json(),
        json!({"errcode": 413, "errmsg": "请求体过大"})
    );
    assert_eq!(delivery_count(&fixture, channel_id).await, 1);
    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn payload_read_error_returns_400_plugin_shape() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};

    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-read-error"], None).await;
    let (_channel_id, token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定测试端口失败");
    let addr = listener.local_addr().expect("读取测试端口失败");
    let state = fixture.state.clone();
    let server = HttpServer::new(move || {
        App::new()
            .app_data(web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure)
    })
    .workers(1)
    .listen(listener)
    .expect("启动测试 HTTP 服务失败")
    .run();
    let handle = server.handle();
    actix_web::rt::spawn(server);

    // 声明 100 字节却只发送部分正文并半关闭写端，触发读体错误。
    let response = actix_web::rt::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(addr).expect("连接测试服务失败");
        let head = format!(
            "POST /webhook/dingtalk HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/json\r\nX-Webhook-Token: {token}\r\n\
             Content-Length: 100\r\nConnection: close\r\n\r\n{{\"msgtype\":\"text\""
        );
        stream.write_all(head.as_bytes()).expect("写入请求头失败");
        stream.shutdown(Shutdown::Write).expect("关闭写端失败");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("读取响应失败");
        String::from_utf8_lossy(&response).into_owned()
    })
    .await
    .expect("测试客户端线程失败");

    drop(handle.stop(false));
    assert!(response.contains(" 400 "), "{response}");
    assert!(response.contains("请求体读取失败"), "{response}");
    assert!(
        response.contains("\"errcode\":400"),
        "响应应为并钉钉平台形状：{response}"
    );
    assert_eq!(
        delivery_count(&fixture, _channel_id).await,
        0,
        "读取失败不得创建 delivery"
    );
}

#[actix_web::test]
async fn body_limits_apply_github_runtime_and_custom_overrides() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = setup_with_queue(Some(20)).await;
    clear_push_jobs(&fixture.pool).await;
    let app = app!(fixture.state.clone());
    let owner = make_user(&fixture).await;
    let bot_id = make_bot(&fixture, owner, &["u-limits"], None).await;
    let (github_channel, github_token, github_secret) =
        make_channel(&fixture, bot_id, "github").await;
    let github_secret = github_secret.expect("GitHub 通道必须有签名密钥");
    let (dingtalk_channel, dingtalk_token, _) = make_channel(&fixture, bot_id, "dingtalk").await;

    // GitHub 专用上限：运行时调小后超限 413，调大后同一请求通过。
    fixture.apply_settings(json!({"github_max_body_bytes": 1024}));
    let mut big_ping = ping_payload();
    big_ping["padding"] = json!("a".repeat(1500));
    let signed = signature(&github_secret, &big_ping);
    let delivery = format!("{}-gh-big", fixture.prefix);
    let reply = send!(
        app,
        github_request_with_delivery(&github_token, "ping", &delivery, &big_ping, &signed)
    );
    let reply = assert_status!(reply, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.json(), json!({"ok": false, "error": "请求体过大"}));
    assert_eq!(delivery_count(&fixture, github_channel).await, 0);

    fixture.apply_settings(json!({"github_max_body_bytes": 4096}));
    let reply = send!(
        app,
        github_request_with_delivery(&github_token, "ping", &delivery, &big_ping, &signed)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(delivery_count(&fixture, github_channel).await, 1);

    // GitHub 使用专用上限，不受全局 max_body_bytes 影响。
    fixture.apply_settings(json!({"max_body_bytes": 1024}));
    let delivery_second = format!("{}-gh-big-second", fixture.prefix);
    let reply = send!(
        app,
        github_request_with_delivery(&github_token, "ping", &delivery_second, &big_ping, &signed)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(delivery_count(&fixture, github_channel).await, 2);

    // 其他插件跟随全局上限运行时调整。
    let big_text = json!({"msgtype": "text", "text": {"content": "a".repeat(1500)}});
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &big_text, &dingtalk_token)
    );
    let reply = assert_status!(reply, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        reply.json(),
        json!({"errcode": 413, "errmsg": "请求体过大"})
    );
    fixture.apply_settings(json!({"max_body_bytes": 4096}));
    let reply = send!(
        app,
        webhook_request("/webhook/dingtalk", &big_text, &dingtalk_token)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(delivery_count(&fixture, dingtalk_channel).await, 1);

    // 自定义插件：显式 body_limit 覆盖全局上限，无覆盖时跟随全局。
    fixture.apply_settings(json!({"max_body_bytes": 1024}));
    let now = Utc::now().naive_utc();
    let mut custom_slugs = Vec::new();
    for (suffix, limit) in [
        ("explicit", Some(2048_i32)),
        ("global", None),
        ("small", Some(1024_i32)),
    ] {
        let slug = format!("{}-body-{suffix}", fixture.prefix);
        queries::custom_plugins::insert(
            &fixture.pool,
            &queries::custom_plugins::NewCustomPlugin {
                slug: &slug,
                name: "请求体上限测试",
                description: "",
                enabled: true,
                body_limit: limit,
                delivery_headers: &json!(["X-Delivery-Id"]),
                message_rules: &json!({"content": "$.content"}),
                created_by: owner,
                created_at: now,
            },
        )
        .await
        .expect("插入自定义插件失败");
        custom_slugs.push(slug);
    }
    qbotmessager::plugins::install_custom(&fixture.pool)
        .await
        .expect("加载自定义插件失败");

    let custom_body = serde_json::to_vec(&json!({"content": "a".repeat(1500)})).unwrap();

    for (index, slug) in custom_slugs.iter().enumerate() {
        let (_, token) = make_token_only_channel(&fixture, bot_id, &format!("custom-{slug}")).await;
        let delivery_id = format!("{}-custom-{index}", fixture.prefix);
        let request = TestRequest::default()
            .method(Method::POST)
            .uri(&format!("/webhook/custom-{slug}"))
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header(("X-Webhook-Token", token.as_str()))
            .insert_header(("X-Delivery-Id", delivery_id.as_str()))
            .set_payload(custom_body.clone());
        let reply = send!(app, request);
        let expect_ok = index == 0;
        if expect_ok {
            assert_status!(reply, StatusCode::OK);
        } else {
            let reply = assert_status!(reply, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(reply.json(), json!({"ok": false, "error": "请求体过大"}));
        }
    }
    // small 插件显式上限 1024 小于全局 4096 时同样生效。
    fixture.apply_settings(json!({"max_body_bytes": 4096}));
    let small_slug = &custom_slugs[2];
    let (_, token) =
        make_token_only_channel(&fixture, bot_id, &format!("custom-{small_slug}")).await;
    let request = TestRequest::default()
        .method(Method::POST)
        .uri(&format!("/webhook/custom-{small_slug}"))
        .insert_header((header::CONTENT_TYPE, "application/json"))
        .insert_header(("X-Webhook-Token", token.as_str()))
        .insert_header(("X-Delivery-Id", "custom-small-second"))
        .set_payload(custom_body);
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.json(), json!({"ok": false, "error": "请求体过大"}));

    for slug in &custom_slugs {
        queries::custom_plugins::delete(&fixture.pool, slug)
            .await
            .expect("清理自定义插件失败");
    }
    qbotmessager::plugins::reload_custom(&fixture.pool)
        .await
        .expect("刷新自定义插件注册表失败");
    clear_push_jobs(&fixture.pool).await;
}

#[actix_web::test]
async fn sync_fallback_matrix_respects_app_mode_and_channel_mode() {
    let _guard = TEST_LOCK.lock().await;
    for mode in [AppMode::All, AppMode::Web, AppMode::Worker] {
        let fixture = setup_with_mode_and_queue(mode, None, 20).await;
        let app = app!(fixture.state.clone());
        let owner = make_user(&fixture).await;
        let bot_id = make_bot(&fixture, owner, &["u-matrix"], None).await;
        let (github_channel, token, secret) = make_channel(&fixture, bot_id, "github").await;
        let secret = secret.expect("GitHub 通道必须有签名密钥");
        let (dingtalk_channel, dingtalk_token, _) =
            make_channel(&fixture, bot_id, "dingtalk").await;
        let body = ping_payload();
        let signed = signature(&secret, &body);

        // 单通道 + SyncFallback 插件（GitHub）：仅 all 模式同步发送。
        let single_delivery = format!("msg-{}-single-{mode:?}", fixture.prefix);
        let reply = send!(
            app,
            github_request_with_delivery(&token, "ping", &single_delivery, &body, &signed)
        );
        match mode {
            AppMode::All => {
                let reply = assert_status!(reply, StatusCode::OK);
                assert_eq!(reply.json(), json!({"ok": true}));
                assert_eq!(fixture.mock.calls().len(), 1, "all+single 应同步发送");
            }
            AppMode::Web | AppMode::Worker => {
                let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    reply.json(),
                    json!({"ok": false, "error": "推送队列繁忙，请稍后重试"})
                );
                assert!(
                    fixture.mock.calls().is_empty(),
                    "拆分模式不得绕过队列同步发送"
                );
                let delivery_id: i64 = sqlx::query_scalar(
                    "SELECT id FROM deliveries WHERE channel_id = ? AND provider_delivery_id = ?",
                )
                .bind(github_channel)
                .bind(&single_delivery)
                .fetch_one(&fixture.pool)
                .await
                .expect("拆分模式应保留 delivery 等待补派");
                let dispatch_state: String = sqlx::query_scalar(
                    "SELECT dispatch_state FROM delivery_legs WHERE delivery_id = ? ORDER BY id LIMIT 1",
                )
                .bind(delivery_id)
                .fetch_one(&fixture.pool)
                .await
                .expect("查询 leg 派发状态失败");
                assert_eq!(dispatch_state, "failed");
            }
        }

        // 单通道 + Reject503 插件（钉钉）：所有模式队列不可用均 503。
        let reply = send!(
            app,
            webhook_request(
                "/webhook/dingtalk",
                &json!({"msgtype": "text", "text": {"content": "队列不可用"}}),
                &dingtalk_token
            )
        );
        let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            reply.json(),
            json!({"errcode": 503, "errmsg": "推送队列繁忙，请稍后重试"})
        );
        assert_eq!(delivery_count(&fixture, dingtalk_channel).await, 1);

        // failover + SyncFallback（GitHub）：所有模式均 503，不产生发送。
        link_wechat_destination(&fixture, github_channel, bot_id).await;
        sqlx::query("UPDATE channels SET mode = 'failover', primary_provider = 'qq' WHERE id = ?")
            .bind(github_channel)
            .execute(&fixture.pool)
            .await
            .expect("更新主备通道失败");
        let calls_before = fixture.mock.calls().len();
        let failover_delivery = format!("msg-{}-failover-{mode:?}", fixture.prefix);
        let reply = send!(
            app,
            github_request_with_delivery(&token, "ping", &failover_delivery, &body, &signed)
        );
        let reply = assert_status!(reply, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            reply.json(),
            json!({"ok": false, "error": "推送队列繁忙，请稍后重试"})
        );
        assert_eq!(
            fixture.mock.calls().len(),
            calls_before,
            "failover 通道不得同步发送"
        );
        let failover_id: i64 = sqlx::query_scalar(
            "SELECT id FROM deliveries WHERE channel_id = ? AND provider_delivery_id = ?",
        )
        .bind(github_channel)
        .bind(&failover_delivery)
        .fetch_one(&fixture.pool)
        .await
        .expect("failover 队列不可用时应保留 delivery");
        let leg_count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs WHERE delivery_id = ?",
        )
        .bind(failover_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("统计 failover leg 失败");
        assert!(leg_count >= 1);

        // 历史 parallel：规划阶段拒绝，不创建 delivery。
        sqlx::query("UPDATE channels SET mode = 'parallel', primary_provider = NULL WHERE id = ?")
            .bind(github_channel)
            .execute(&fixture.pool)
            .await
            .expect("更新历史并行通道失败");
        let parallel_delivery = format!("msg-{}-parallel-{mode:?}", fixture.prefix);
        let reply = send!(
            app,
            github_request_with_delivery(&token, "ping", &parallel_delivery, &body, &signed)
        );
        let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
        assert!(
            reply.json()["error"]
                .as_str()
                .unwrap_or_default()
                .contains("parallel 模式已移除")
        );
        let parallel_count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE provider_delivery_id = ?",
        )
        .bind(&parallel_delivery)
        .fetch_one(&fixture.pool)
        .await
        .expect("统计并行 delivery 失败");
        assert_eq!(parallel_count, 0);
        assert_eq!(fixture.mock.calls().len(), calls_before);
    }
}
