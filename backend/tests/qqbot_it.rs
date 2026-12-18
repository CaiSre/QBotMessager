//! QQ 机器人回调与接收人绑定码集成测试。
//!
//! 覆盖：回调地址验证签名、FRIEND_ADD 好友添加绑定、单聊发送绑定码、签名篡改拒绝、
//! 过期/重复事件的幂等、未知或停用 AppID 与跨账号绑定拒绝，以及绑定会话 API 的
//! 绑定码生成、TTL、只存哈希与分享链接失败回收；出站 QQ 接口由本地 mock 承担。

mod common;

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;

use actix_web::body::MessageBody;
use actix_web::dev::{ServerHandle, Service, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::test::{self, TestRequest};
use actix_web::{App, HttpResponse, HttpServer, web};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::{Duration as ChronoDuration, Utc};
use qbotmessager::auth::sessions;
use qbotmessager::config::Config;
use qbotmessager::crypto::{encrypt_secret, hash_token};
use qbotmessager::db::models::{ROLE_USER, STATUS_ACTIVE};
use qbotmessager::db::queries;
use qbotmessager::services::qq_bind;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use serde_json::{Value, json};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

/// 进程内只执行一次迁移，避免并发 DDL 冲突。
static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_qqbot".to_string()
        });
    common::with_database(&url, "qbot_test_qqbot")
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
    appid: String,
    secret: String,
}

async fn setup() -> Fixture {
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
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 10,
        db_max_overflow: 20,
        db_pool_timeout: 10,
        push_queue_max: 20,
        push_queue_max_per_user: 20,
        app_mode: Default::default(),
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
    let prefix = format!("qbind{}", uuid::Uuid::new_v4().simple());
    Fixture {
        pool,
        state,
        appid: format!("app-{prefix}"),
        secret: "test-secret-for-qqbot-callback".to_string(),
        prefix,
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

/// 构造带平台签名的回调请求。
fn signed_callback(appid: &str, secret: &str, event: &Value) -> TestRequest {
    let body = serde_json::to_vec(event).expect("事件必须可序列化");
    let timestamp = "1725442341";
    let signature = qq_bind::validation_signature(
        secret,
        timestamp,
        std::str::from_utf8(&body).expect("事件必须是 UTF-8"),
    )
    .expect("必须能生成签名");
    TestRequest::post()
        .uri("/qqbot/callback")
        .insert_header(("X-Bot-Appid", appid.to_string()))
        .insert_header(("X-Signature-Ed25519", signature))
        .insert_header(("X-Signature-Timestamp", timestamp))
        .set_payload(body)
}

// --------------------------------------------------------------------------- 账号与机器人

async fn make_user(fixture: &Fixture) -> (i64, String) {
    let email = format!("{}@example.com", fixture.prefix);
    let id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, ?, ?, ?)",
    )
    .bind(&email)
    .bind(&fixture.prefix)
    .bind(ROLE_USER)
    .bind(STATUS_ACTIVE)
    .bind(Utc::now().naive_utc())
    .execute(&fixture.pool)
    .await
    .expect("插入测试账号失败")
    .last_insert_id() as i64;
    let user = queries::users::find_by_id(&fixture.pool, id)
        .await
        .expect("查询账号失败")
        .expect("账号不存在");
    let token = sessions::create_session(&fixture.pool, &user, 72, None, None)
        .await
        .expect("创建会话失败");
    (id, token)
}

async fn create_qq_delivery_account(fixture: &Fixture, owner_user_id: i64, name: &str) -> i64 {
    create_qq_delivery_account_with(
        fixture,
        owner_user_id,
        name,
        &fixture.appid,
        &fixture.secret,
        true,
    )
    .await
}

async fn create_qq_delivery_account_with(
    fixture: &Fixture,
    owner_user_id: i64,
    name: &str,
    appid: &str,
    secret: &str,
    enabled: bool,
) -> i64 {
    let now = Utc::now().naive_utc();
    let account_id = queries::delivery_accounts::insert(
        &fixture.pool,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id,
            name,
            provider: "qq",
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入 QQ 投递账号失败");
    queries::qq_accounts::insert(
        &fixture.pool,
        &queries::qq_accounts::NewQqAccount {
            delivery_account_id: account_id,
            qq_appid: appid,
            qq_app_secret: &encrypt_secret(secret, fixture.state.config.app_secret_key.as_deref()),
            qq_host: "https://api.bot.qq.com",
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .expect("插入 QQ 账号失败");
    account_id
}

async fn create_recipient(fixture: &Fixture, owner_user_id: i64, name: &str) -> i64 {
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

async fn insert_recipient_session(
    fixture: &Fixture,
    account_id: i64,
    recipient_id: i64,
    created_by: i64,
    code: &str,
    ttl_seconds: i64,
) -> i64 {
    let now = Utc::now().naive_utc();
    queries::recipient_bind_sessions::insert(
        &fixture.pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &hash_token(code),
            created_by,
            recipient_id,
            delivery_account_id: account_id,
            provider: "qq",
            created_at: now,
            updated_at: now,
            expires_at: now + ChronoDuration::seconds(ttl_seconds),
        },
    )
    .await
    .expect("插入接收人绑定会话失败")
}

async fn recipient_binding_count(fixture: &Fixture, account_id: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'qq'",
    )
    .bind(account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询接收人绑定数失败")
}

async fn bound_recipient(fixture: &Fixture, account_id: i64, openid: &str) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT recipient_id FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'qq' AND platform_user_hash = ?",
    )
    .bind(account_id)
    .bind(hash_token(openid))
    .fetch_optional(&fixture.pool)
    .await
    .expect("查询接收人绑定失败")
}

async fn session_status(fixture: &Fixture, code: &str) -> String {
    sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE code_hash = ?")
        .bind(hash_token(code))
        .fetch_one(&fixture.pool)
        .await
        .expect("查询接收人绑定会话失败")
}

#[derive(Default)]
struct MockQqState {
    link_fails: AtomicBool,
    link_url: std::sync::Mutex<Option<String>>,
}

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
                .route("/app/getAppAccessToken", web::post().to(mock_qq_token))
                .route(
                    "/v2/generate_url_link",
                    web::post().to(mock_qq_generate_link),
                )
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

    fn fail_link(&self, fail: bool) {
        self.state.link_fails.store(fail, Ordering::SeqCst);
    }

    fn link_url(&self, url: Option<&str>) {
        *self.state.link_url.lock().unwrap() = url.map(str::to_string);
    }
}

impl Drop for MockQq {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(handle.stop(false));
        }
    }
}

async fn mock_qq_token() -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "access_token": "mock-token",
        "expires_in": 7200,
    }))
}

async fn mock_qq_generate_link(state: web::Data<MockQqState>) -> HttpResponse {
    if state.link_fails.load(Ordering::SeqCst) {
        return HttpResponse::InternalServerError().json(json!({"message": "mock link failure"}));
    }
    let url = state
        .link_url
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "https://q.qq.com/qqbot/bind/test".to_string());
    HttpResponse::Ok().json(json!({
        "data": {"url": url},
    }))
}

fn post_json_with_cookie(uri: &str, body: &Value, session_token: &str) -> TestRequest {
    TestRequest::post()
        .uri(uri)
        .insert_header(("Cookie", format!("sid={session_token}")))
        .set_json(body)
}

// --------------------------------------------------------------------------- 用例

#[actix_web::test]
async fn callback_validation_returns_expected_signature() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    create_qq_delivery_account(&fixture, user_id, "回调验证账号").await;

    let plain_token = "Arq0D5A61EgUu4OxUvOp";
    let payload = json!({
        "op": 13,
        "d": {"plain_token": plain_token, "event_ts": "1725442341"},
    });
    let reply = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", fixture.appid.clone()))
            .set_json(payload)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["plain_token"], plain_token);
    assert_eq!(
        body["signature"],
        qq_bind::validation_signature(&fixture.secret, "1725442341", plain_token).unwrap()
    );
}

#[actix_web::test]
async fn friend_add_binds_openid_and_is_idempotent() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "好友添加账号").await;
    let recipient_id = create_recipient(&fixture, user_id, "好友添加接收人").await;
    let code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, recipient_id, user_id, &code, 600).await;

    let openid = "A1B2C3D4E5F6A1B2C3D4E5F6A1B2C3D4";
    let event = json!({
        "id": "event-1",
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": openid, "scene": 2003, "scene_param": code},
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &event)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"op": 12, "d": 0}));
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 1);
    assert_eq!(
        bound_recipient(&fixture, account_id, openid).await,
        Some(recipient_id)
    );
    assert_eq!(session_status(&fixture, &code).await, "bound");

    // 平台可能重复推送同一事件：不得重复写入。
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 1);
    assert_eq!(session_status(&fixture, &code).await, "bound");
}

#[actix_web::test]
async fn c2c_message_binds_existing_friend() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "私聊绑定账号").await;
    let recipient_id = create_recipient(&fixture, user_id, "私聊绑定接收人").await;
    let code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, recipient_id, user_id, &code, 600).await;

    let openid = "B2C3D4E5F6A1B2C3D4E5F6A1B2C3D4E5";
    let event = json!({
        "id": "event-2",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "msg-1",
            "content": format!("绑定 {code}"),
            "author": {"id": openid, "user_openid": openid},
        },
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &event)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"op": 12, "d": 0}));
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 1);
    assert_eq!(
        bound_recipient(&fixture, account_id, openid).await,
        Some(recipient_id)
    );
    assert_eq!(session_status(&fixture, &code).await, "bound");
}

#[actix_web::test]
async fn tampered_signature_is_rejected() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    create_qq_delivery_account(&fixture, user_id, "验签账号").await;

    let body = serde_json::to_vec(&json!({
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": "A1B2", "scene_param": "ABCD2345"},
    }))
    .unwrap();
    let reply = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", fixture.appid.clone()))
            .insert_header(("X-Signature-Ed25519", "00".repeat(64)))
            .insert_header(("X-Signature-Timestamp", "1725442341"))
            .set_payload(body)
    );
    assert_status!(reply, StatusCode::UNAUTHORIZED);
}

#[actix_web::test]
async fn expired_code_is_not_bound() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "过期绑定账号").await;
    let recipient_id = create_recipient(&fixture, user_id, "过期绑定接收人").await;
    let code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, recipient_id, user_id, &code, -1).await;

    let openid = "C3D4E5F6A1B2C3D4E5F6A1B2C3D4E5F6";
    let event = json!({
        "id": "event-3",
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": openid, "scene": 2003, "scene_param": code},
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &event)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"op": 12, "d": 0}));
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 0);
    assert!(
        bound_recipient(&fixture, account_id, openid)
            .await
            .is_none()
    );
    assert_eq!(session_status(&fixture, &code).await, "expired");
}

#[actix_web::test]
async fn unknown_or_disabled_appid_is_rejected() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());

    let payload = json!({
        "op": 13,
        "d": {"plain_token": "token", "event_ts": "1725442341"},
    });
    let reply = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", "not-configured"))
            .set_json(payload)
    );
    assert_status!(reply, StatusCode::NOT_FOUND);

    // 未知 AppID 携带非 0/13 op 时也必须 404，而不是在查账号前直接 ACK。
    let unknown_op = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", "not-configured"))
            .set_json(json!({"op": 99, "d": {}}))
    );
    assert_status!(unknown_op, StatusCode::NOT_FOUND);

    // op=0 事件即使缺少签名头，也必须先因未知 AppID 返回 404。
    let unknown_event = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", "not-configured"))
            .set_json(json!({"op": 0, "t": "FRIEND_ADD", "d": {"openid": "unknown"}}))
    );
    assert_status!(unknown_event, StatusCode::NOT_FOUND);

    let (user_id, _) = make_user(&fixture).await;
    create_qq_delivery_account_with(
        &fixture,
        user_id,
        "停用 QQ 账号",
        &fixture.appid,
        &fixture.secret,
        false,
    )
    .await;
    let payload = json!({
        "op": 13,
        "d": {"plain_token": "token", "event_ts": "1725442341"},
    });
    let reply = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", fixture.appid.clone()))
            .set_json(payload)
    );
    assert_status!(reply, StatusCode::NOT_FOUND);

    let disabled_unknown_op = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", fixture.appid.clone()))
            .set_json(json!({"op": 99, "d": {}}))
    );
    assert_status!(disabled_unknown_op, StatusCode::NOT_FOUND);

    let disabled_event = send!(
        app,
        TestRequest::post()
            .uri("/qqbot/callback")
            .insert_header(("X-Bot-Appid", fixture.appid.clone()))
            .set_json(json!({"op": 0, "t": "FRIEND_ADD", "d": {"openid": "disabled"}}))
    );
    assert_status!(disabled_event, StatusCode::NOT_FOUND);
}

#[actix_web::test]
async fn cross_account_bind_code_is_rejected() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    let first_account = create_qq_delivery_account_with(
        &fixture,
        user_id,
        "绑定账号 A",
        &fixture.appid,
        &fixture.secret,
        true,
    )
    .await;
    let other_appid = format!("{}-other", fixture.appid);
    let other_secret = "other-secret-for-qqbot-callback";
    let second_account = create_qq_delivery_account_with(
        &fixture,
        user_id,
        "绑定账号 B",
        &other_appid,
        other_secret,
        true,
    )
    .await;
    let recipient_id = create_recipient(&fixture, user_id, "跨账号接收人").await;
    let code = qq_bind::generate_code();
    insert_recipient_session(&fixture, second_account, recipient_id, user_id, &code, 600).await;

    let openid = "D4E5F6A1B2C3D4E5F6A1B2C3D4E5F6A1";
    let event = json!({
        "id": "cross-account-event",
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": openid, "scene": 2003, "scene_param": code},
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &event)
    );
    let reply = assert_status!(reply, StatusCode::OK);
    assert_eq!(reply.json(), json!({"op": 12, "d": 0}));
    assert_eq!(recipient_binding_count(&fixture, first_account).await, 0);
    assert_eq!(recipient_binding_count(&fixture, second_account).await, 0);
    assert!(
        bound_recipient(&fixture, second_account, openid)
            .await
            .is_none()
    );
    assert_eq!(session_status(&fixture, &code).await, "pending");
}

#[actix_web::test]
async fn recipient_bindings_handle_success_conflict_expiry_and_duplicate_callbacks() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (user_id, _) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "回调绑定账号").await;
    let first = create_recipient(&fixture, user_id, "好友添加接收人").await;
    let second = create_recipient(&fixture, user_id, "私聊接收人").await;
    let conflict = create_recipient(&fixture, user_id, "冲突接收人").await;
    let expired_recipient = create_recipient(&fixture, user_id, "过期接收人").await;

    let first_code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, first, user_id, &first_code, 600).await;
    let first_openid = "F1E2D3C4B5A697887766554433221100";
    let first_event = json!({
        "id": "recipient-friend-add",
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": first_openid, "scene": 2003, "scene_param": first_code},
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &first_event)
    );
    assert_status!(reply, StatusCode::OK);
    let session = queries::recipient_bind_sessions::find_by_code_hash(
        &fixture.pool,
        &hash_token(&first_code),
    )
    .await
    .expect("查询绑定会话失败")
    .expect("绑定会话不存在");
    assert_eq!(session.status, "bound");
    assert_eq!(session.recipient_id, first);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 1);
    let bound_recipient: i64 = sqlx::query_scalar(
        "SELECT recipient_id FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'qq' AND platform_user_hash = ?",
    )
    .bind(account_id)
    .bind(hash_token(first_openid))
    .fetch_one(&fixture.pool)
    .await
    .expect("查询回调绑定失败");
    assert_eq!(bound_recipient, first);

    let duplicate = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &first_event)
    );
    assert_status!(duplicate, StatusCode::OK);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 1);
    let session = queries::recipient_bind_sessions::find_by_code_hash(
        &fixture.pool,
        &hash_token(&first_code),
    )
    .await
    .expect("查询幂等绑定会话失败")
    .expect("绑定会话不存在");
    assert_eq!(session.status, "bound");

    let second_code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, second, user_id, &second_code, 600).await;
    let second_openid = "A1B2C3D4E5F60718293A4B5C6D7E8F90";
    let second_event = json!({
        "id": "recipient-c2c",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "message-recipient-c2c",
            "content": format!("绑定 {second_code}"),
            "author": {"user_openid": second_openid},
        },
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &second_event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 2);
    let session = queries::recipient_bind_sessions::find_by_code_hash(
        &fixture.pool,
        &hash_token(&second_code),
    )
    .await
    .expect("查询私聊绑定会话失败")
    .expect("绑定会话不存在");
    assert_eq!(session.status, "bound");
    assert_eq!(session.recipient_id, second);

    let conflict_code = qq_bind::generate_code();
    insert_recipient_session(&fixture, account_id, conflict, user_id, &conflict_code, 600).await;
    let conflict_event = json!({
        "id": "recipient-conflict",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "message-recipient-conflict",
            "content": format!("绑定 {conflict_code}"),
            "author": {"user_openid": first_openid},
        },
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &conflict_event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 2);
    let session = queries::recipient_bind_sessions::find_by_code_hash(
        &fixture.pool,
        &hash_token(&conflict_code),
    )
    .await
    .expect("查询冲突绑定会话失败")
    .expect("绑定会话不存在");
    assert_eq!(session.status, "conflict");

    let expired_code = qq_bind::generate_code();
    insert_recipient_session(
        &fixture,
        account_id,
        expired_recipient,
        user_id,
        &expired_code,
        -1,
    )
    .await;
    let expired_event = json!({
        "id": "recipient-expired",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "message-recipient-expired",
            "content": format!("绑定 {expired_code}"),
            "author": {"user_openid": "B2C3D4E5F60718293A4B5C6D7E8F9012"},
        },
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &expired_event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 2);
    let session = queries::recipient_bind_sessions::find_by_code_hash(
        &fixture.pool,
        &hash_token(&expired_code),
    )
    .await
    .expect("查询过期绑定会话失败")
    .expect("绑定会话不存在");
    assert_eq!(session.status, "expired");
}

#[actix_web::test]
async fn qq_delivery_account_host_is_canonicalized() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let (_user_id, token) = make_user(&fixture).await;
    let appid = format!("canon-{}", fixture.prefix);
    let reply = send!(
        app,
        TestRequest::post()
            .uri("/api/delivery-accounts")
            .insert_header(("content-type", "application/json"))
            .insert_header(("cookie", format!("sid={token}")))
            .set_json(json!({
                "name": "规范化主机账号",
                "provider": "qq",
                "qq_appid": appid,
                "qq_app_secret": "canon-secret",
                "qq_host": "HTTPS://API.BOT.QQ.COM:443/"
            }))
    );
    let reply = assert_status!(reply, StatusCode::CREATED).json();
    let account_id = reply["id"].as_i64().expect("响应缺少账号 ID");
    let stored: String =
        sqlx::query_scalar("SELECT qq_host FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(account_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("查询 QQ 主机失败");
    assert_eq!(stored, "https://api.bot.qq.com");
}

const QQ_BIND_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[actix_web::test]
async fn api_qq_binding_code_is_safe_hashed_and_binds_via_callback() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let mock = MockQq::start();
    let (user_id, token) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "API 绑定账号").await;
    sqlx::query("UPDATE qq_accounts SET qq_host = ? WHERE delivery_account_id = ?")
        .bind(&mock.base_url)
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .expect("更新 QQ 主机失败");
    let friend_recipient = create_recipient(&fixture, user_id, "好友添加接收人").await;
    let c2c_recipient = create_recipient(&fixture, user_id, "私聊接收人").await;

    let request = post_json_with_cookie(
        &format!("/api/recipients/{friend_recipient}/bindings/qq"),
        &json!({"delivery_account_id": account_id}),
        &token,
    );
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::CREATED);
    let body = reply.json();
    assert_eq!(body["recipient_id"], friend_recipient);
    assert_eq!(body["delivery_account_id"], account_id);
    assert_eq!(body["provider"], "qq");
    assert_eq!(body["status"], "pending");
    assert_eq!(body["url"], "https://q.qq.com/qqbot/bind/test");
    let code = body["code"].as_str().expect("响应缺少绑定码").to_string();
    assert_eq!(code.len(), 8, "绑定码必须为 8 位：{code}");
    assert!(
        code.bytes()
            .all(|byte| QQ_BIND_CODE_ALPHABET.contains(&byte)),
        "绑定码包含易混淆字符：{code}"
    );
    assert_eq!(qq_bind::parse_bind_code(&code), Some(code.clone()));
    assert_eq!(
        qq_bind::parse_bind_code(&format!("绑定 {}", code)),
        Some(code.clone())
    );

    let session =
        queries::recipient_bind_sessions::find_by_code_hash(&fixture.pool, &hash_token(&code))
            .await
            .expect("查询绑定会话失败")
            .expect("绑定会话未按哈希入库");
    assert_eq!(session.status, "pending");
    assert_eq!(session.recipient_id, friend_recipient);
    assert_eq!(session.delivery_account_id, account_id);
    let ttl_seconds: i64 = sqlx::query_scalar(
        "SELECT TIMESTAMPDIFF(SECOND, created_at, expires_at) \
         FROM recipient_bind_sessions WHERE id = ?",
    )
    .bind(session.id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定会话 TTL 失败");
    assert_eq!(ttl_seconds, 600);
    let raw_code_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions WHERE code_hash = ?",
    )
    .bind(&code)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询明文绑定码失败");
    assert_eq!(raw_code_rows, 0, "绑定码不得以明文入库");

    let friend_openid = "E5F6A1B2C3D4E5F6A1B2C3D4E5F6A1B2";
    let first_event = json!({
        "id": "api-binding-friend-add",
        "op": 0,
        "t": "FRIEND_ADD",
        "d": {"openid": friend_openid, "scene": 2003, "scene_param": code},
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &first_event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(
        bound_recipient(&fixture, account_id, friend_openid).await,
        Some(friend_recipient)
    );
    assert_eq!(session_status(&fixture, &code).await, "bound");

    let request = post_json_with_cookie(
        &format!("/api/recipients/{c2c_recipient}/bindings/qq"),
        &json!({"delivery_account_id": account_id}),
        &token,
    );
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::CREATED);
    let second_code = reply.json()["code"]
        .as_str()
        .expect("响应缺少绑定码")
        .to_string();
    let second_openid = "F6A1B2C3D4E5F6A1B2C3D4E5F6A1B2C3";
    let second_event = json!({
        "id": "api-binding-c2c",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "api-binding-c2c-message",
            "content": format!("绑定 {second_code}"),
            "author": {"user_openid": second_openid},
        },
    });
    let reply = send!(
        app,
        signed_callback(&fixture.appid, &fixture.secret, &second_event)
    );
    assert_status!(reply, StatusCode::OK);
    assert_eq!(
        bound_recipient(&fixture, account_id, second_openid).await,
        Some(c2c_recipient)
    );
    assert_eq!(session_status(&fixture, &second_code).await, "bound");
    assert_eq!(recipient_binding_count(&fixture, account_id).await, 2);
}

#[actix_web::test]
async fn qq_link_failure_returns_502_and_removes_pending_session() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let mock = MockQq::start();
    let (user_id, token) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "链接失败账号").await;
    sqlx::query("UPDATE qq_accounts SET qq_host = ? WHERE delivery_account_id = ?")
        .bind(&mock.base_url)
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .expect("更新 QQ 主机失败");
    let recipient_id = create_recipient(&fixture, user_id, "链接失败接收人").await;

    mock.fail_link(true);
    let request = post_json_with_cookie(
        &format!("/api/recipients/{recipient_id}/bindings/qq"),
        &json!({"delivery_account_id": account_id}),
        &token,
    );
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
    assert!(
        !reply.json()["detail"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "502 响应必须带错误说明"
    );
    let session_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
         WHERE recipient_id = ? AND delivery_account_id = ?",
    )
    .bind(recipient_id)
    .bind(account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定会话行数失败");
    assert_eq!(session_rows, 0, "分享链接失败不得残留 pending 会话");

    mock.fail_link(false);
    let request = post_json_with_cookie(
        &format!("/api/recipients/{recipient_id}/bindings/qq"),
        &json!({"delivery_account_id": account_id}),
        &token,
    );
    let reply = send!(app, request);
    let reply = assert_status!(reply, StatusCode::CREATED);
    assert_eq!(reply.json()["url"], "https://q.qq.com/qqbot/bind/test");
    let pending_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
         WHERE recipient_id = ? AND delivery_account_id = ? AND status = 'pending'",
    )
    .bind(recipient_id)
    .bind(account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定会话行数失败");
    assert_eq!(pending_rows, 1);
}

#[actix_web::test]
async fn qq_unsafe_share_link_is_rejected_without_pending_session() {
    let fixture = setup().await;
    let app = app!(fixture.state.clone());
    let mock = MockQq::start();
    let (user_id, token) = make_user(&fixture).await;
    let account_id = create_qq_delivery_account(&fixture, user_id, "不安全链接账号").await;
    sqlx::query("UPDATE qq_accounts SET qq_host = ? WHERE delivery_account_id = ?")
        .bind(&mock.base_url)
        .bind(account_id)
        .execute(&fixture.pool)
        .await
        .expect("更新 QQ 主机失败");
    let recipient_id = create_recipient(&fixture, user_id, "不安全链接接收人").await;
    let request = || {
        post_json_with_cookie(
            &format!("/api/recipients/{recipient_id}/bindings/qq"),
            &json!({"delivery_account_id": account_id}),
            &token,
        )
    };

    for unsafe_url in [
        "http://q.qq.com/qqbot/bind/test",
        "https://qq.com.evil.test/qqbot/bind",
        "javascript:alert(1)",
    ] {
        mock.link_url(Some(unsafe_url));
        let reply = send!(app, request());
        let reply = assert_status!(reply, StatusCode::BAD_GATEWAY);
        let detail = reply.json()["detail"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!detail.is_empty(), "不安全分享链接必须返回错误说明");
        let session_rows: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
             WHERE recipient_id = ? AND delivery_account_id = ?",
        )
        .bind(recipient_id)
        .bind(account_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("查询绑定会话行数失败");
        assert_eq!(
            session_rows, 0,
            "不安全 URL {unsafe_url} 不得残留 pending 会话"
        );
    }

    mock.link_url(None);
    let reply = send!(app, request());
    let reply = assert_status!(reply, StatusCode::CREATED);
    assert_eq!(reply.json()["url"], "https://q.qq.com/qqbot/bind/test");
    let pending_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
         WHERE recipient_id = ? AND delivery_account_id = ? AND status = 'pending'",
    )
    .bind(recipient_id)
    .bind(account_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("查询绑定会话行数失败");
    assert_eq!(pending_rows, 1, "安全 URL 恢复后应正常创建待绑定会话");
}
