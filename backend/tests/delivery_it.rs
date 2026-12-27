//! 投递历史去标识化集成测试。
//!
//! 删除账号或接收人前必须在同一事务中清理平台标识、token 与可识别文本；
//! delivery/leg/target 的状态、统计数字和时间线保持不变。

mod common;

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration as StdDuration;

use actix_web::dev::ServerHandle;
use actix_web::{App, HttpServer, web};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use chrono::{Duration, NaiveDateTime, Timelike, Utc};
use qbotmessager::auth::sessions;
use qbotmessager::config::Config;
use qbotmessager::crypto::{decrypt_secret, encrypt_secret, hash_token};
use qbotmessager::db::queries;
use qbotmessager::db::queries::delivery_leg_targets;
use qbotmessager::services::alerts::criteria::{
    TYPE_LOGIN_EXPIRED, TYPE_PENDING_BACKLOG, TYPE_POLLER_STALLED, collect_snapshot,
    evaluate_snapshot,
};
use qbotmessager::services::alerts::{
    AlertSignal, AlertTransition, Severity, notify_alert, record_firing, record_recovery,
    sync_alerts,
};
use qbotmessager::services::delivery::binding::{
    RecipientBindOutcome, consume_recipient_bind_code,
};
use qbotmessager::services::delivery::deidentify::{
    DeidentifyReport, REDACTED_RECIPIENT_LABEL, deidentify_account_history,
    deidentify_binding_history, deidentify_recipient_history,
};
use qbotmessager::services::delivery::domain::Provider;
use qbotmessager::services::delivery::identity::{self, IdentityActor, NewAccount};
use qbotmessager::services::delivery::job::{DeliveryLegJob, RenderedLegContent};
use qbotmessager::services::delivery::provider::{ProviderSendOutcome, qq_send_outcome};
use qbotmessager::services::delivery::queue_ops;
use qbotmessager::services::delivery::runner::{RunError, execute_leg};
use qbotmessager::services::delivery::snapshot::load_channel;
use qbotmessager::services::delivery::submit::{
    DeliverySubmission, SubmitError, SubmitOutcome, submit_delivery,
};
use qbotmessager::services::mail::MailError;
use qbotmessager::services::push::QQ_CONTEXT_EXPIRED_REMINDER;
use qbotmessager::services::qq::QqTarget;
use qbotmessager::services::queue::PushQueue;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::services::wechat::pending_store::{
    PendingReplayOutcome, PendingReplayRequest, PendingStageResult, WechatPendingStore,
};
use qbotmessager::state::AppState;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use sqlx::{Connection, MySqlConnection};

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static ALERT_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static DELIVERY_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type TargetTimelineRow = (
    Option<String>,
    Option<i64>,
    String,
    String,
    Option<String>,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
);

type DeidentifiedTargetRow = (
    Option<i64>,
    Option<String>,
    Option<i64>,
    String,
    String,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
    String,
);

type RetryTargetRow = (
    i64,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

type PrimaryTargetRow = (i64, Option<i64>, Option<i64>, String, Option<String>);

type RetryTargetsRow = (
    i64,
    i64,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

type FallbackTargetRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    String,
    String,
    String,
);

type AccountDeidentifyLoginRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

type AccountDeleteLoginRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

type ExpiredLegSummaryRow = (
    String,
    i32,
    i32,
    i32,
    i32,
    i32,
    Option<String>,
    Option<String>,
    Option<NaiveDateTime>,
);

type FaultTargetRow = (
    String,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
);

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_delivery".to_string()
        });
    common::with_database(&url, "qbot_test_delivery")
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
        .max_connections(5)
        .acquire_timeout(StdDuration::from_secs(15))
        .connect(&database_url())
        .await
        .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）")
}

async fn count(pool: &MySqlPool, sql: &'static str, value: i64) -> i64 {
    sqlx::query_scalar(sql)
        .bind(value)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|err| panic!("统计失败：{err}"))
}

async fn insert_user(pool: &MySqlPool, suffix: &str, now: NaiveDateTime) -> i64 {
    sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("delivery-{suffix}@example.com"))
    .bind(format!("delivery-{suffix}"))
    .bind(now)
    .execute(pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id() as i64
}

async fn insert_role_user(
    pool: &MySqlPool,
    suffix: &str,
    role: &str,
    status: &str,
    now: NaiveDateTime,
) -> (i64, String) {
    let email = format!("delivery-{suffix}@example.com");
    let id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, ?, ?, ?)",
    )
    .bind(&email)
    .bind(format!("delivery-{suffix}"))
    .bind(role)
    .bind(status)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入测试角色账号失败")
    .last_insert_id() as i64;
    (id, email)
}

async fn insert_active_admin(pool: &MySqlPool, suffix: &str, now: NaiveDateTime) -> i64 {
    insert_role_user(pool, suffix, "admin", "active", now)
        .await
        .0
}

async fn insert_account(
    pool: &MySqlPool,
    owner_user_id: i64,
    provider: &str,
    name: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(provider)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入投递账号失败")
    .last_insert_id() as i64
}

async fn insert_recipient(
    pool: &MySqlPool,
    owner_user_id: i64,
    name: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入接收人失败")
    .last_insert_id() as i64
}

async fn insert_binding(
    pool: &MySqlPool,
    recipient_id: i64,
    account_id: i64,
    provider: &str,
    suffix: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(account_id)
    .bind(provider)
    .bind(format!("enc1:platform-user-{suffix}"))
    .bind(format!("platform-hash-{suffix}"))
    .bind(format!("enc1:context-token-{suffix}"))
    .bind(format!("context-hash-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入接收人绑定失败")
    .last_insert_id() as i64
}

struct Seed {
    delivery_id: i64,
    leg_id: i64,
    target_id: i64,
    created_at: NaiveDateTime,
    sent_at: NaiveDateTime,
    completed_at: NaiveDateTime,
}

#[allow(clippy::too_many_arguments)]
async fn seed_delivery(
    pool: &MySqlPool,
    owner_user_id: i64,
    account_id: i64,
    recipient_id: i64,
    binding_id: i64,
    provider: &str,
    request_id: &str,
    suffix: &str,
    now: NaiveDateTime,
) -> Seed {
    let created_at = now - Duration::hours(2);
    let started_at = now - Duration::hours(1);
    let completed_at = now - Duration::minutes(30);
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, payload, \
          content_text, content_len, status, total_targets, delivered_targets, created_at, \
          updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'deidentify', 'push', ?, '保留的消息正文', 7, \
                 'delivered', 1, 1, ?, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(request_id)
    .bind(serde_json::json!({"body": "保留的消息正文"}))
    .bind(created_at)
    .bind(completed_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery 失败")
    .last_insert_id() as i64;

    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, delivered_targets, started_at, completed_at, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, 'primary', 'succeeded', 'queued', 1, 1, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner_user_id)
    .bind(provider)
    .bind(account_id)
    .bind(started_at)
    .bind(completed_at)
    .bind(created_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery leg 失败")
    .last_insert_id() as i64;

    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
          platform_target, target_hash, target_label, status, error_message, duration_ms, \
          sent_at, completed_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'recipient', ?, ?, ?, 'delivered', ?, 25, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(recipient_id)
    .bind(binding_id)
    .bind(format!("enc1:target-{suffix}"))
    .bind(format!("target-hash-{suffix}"))
    .bind(format!("目标-{suffix}"))
    .bind(format!("old error with platform user {suffix}"))
    .bind(started_at)
    .bind(completed_at)
    .bind(created_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery target 失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, recipient_id, \
          recipient_binding_id, content, original_created_at, expires_at, status, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(target_id)
    .bind(recipient_id)
    .bind(binding_id)
    .bind(format!("enc1:pending-{suffix}"))
    .bind(created_at)
    .bind(now + Duration::hours(1))
    .bind(created_at)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("插入微信待补发失败");

    Seed {
        delivery_id,
        leg_id,
        target_id,
        created_at,
        sent_at: started_at,
        completed_at,
    }
}

async fn insert_redaction_notice(
    pool: &MySqlPool,
    owner: i64,
    recipient: i64,
    binding: i64,
    delivery_id: i64,
    suffix: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO delivery_notices \
         (owner_user_id, recipient_id, delivery_id, recipient_binding_id, notice_type, \
          dedupe_key, token_hash, status, title, body, error_message, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'pre_expiry', ?, ?, 'failed', '微信上下文即将失效', \
                 '请尽快回复以刷新上下文', '平台用户错误详情', ?, ?)",
    )
    .bind(owner)
    .bind(recipient)
    .bind(delivery_id)
    .bind(binding)
    .bind(format!("pre_expiry:{binding}:token-hash-{suffix}"))
    .bind(format!("token-hash-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入交付通知失败")
    .last_insert_id() as i64
}

async fn make_app_state(pool: &MySqlPool, fernet_key: &str) -> Arc<AppState> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let http = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .build()
        .expect("构造 HTTP 客户端失败");
    make_app_state_with_http(pool, fernet_key, http).await
}

async fn make_app_state_with_http(
    pool: &MySqlPool,
    fernet_key: &str,
    http: reqwest::Client,
) -> Arc<AppState> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = Config {
        mysql_url: database_url(),
        app_secret_key: Some(fernet_key.to_string()),
        bootstrap_owner_email: String::new(),
        bootstrap_owner_password: String::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 5,
        db_max_overflow: 5,
        db_pool_timeout: 10,
        app_mode: Default::default(),
        worker_shards: 1,
        worker_shard_indices: vec![0],
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 1,
    };
    let queue = PushQueue::connect(pool.clone(), 1)
        .await
        .expect("连接投递测试队列失败");
    Arc::new(AppState::new(
        pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(Some(fernet_key.to_string())),
        http,
        Some(Arc::new(queue)),
    ))
}

#[derive(Debug, Clone)]
struct MockQqCall {
    target: String,
    body: serde_json::Value,
}

#[derive(Default)]
struct MockQqState {
    calls: Mutex<Vec<MockQqCall>>,
    failures: Mutex<HashSet<String>>,
}

impl MockQqState {
    fn calls(&self) -> Vec<MockQqCall> {
        self.calls.lock().unwrap().clone()
    }

    fn fail(&self, target: &str) {
        self.failures.lock().unwrap().insert(target.to_string());
    }

    fn clear_failures(&self) {
        self.failures.lock().unwrap().clear();
    }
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
                .route("/v2/{kind}/{id}/messages", web::post().to(mock_qq_message))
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

    fn calls(&self) -> Vec<MockQqCall> {
        self.state.calls()
    }

    fn fail(&self, target: &str) {
        self.state.fail(target);
    }

    fn clear_failures(&self) {
        self.state.clear_failures();
    }
}

impl Drop for MockQq {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(handle.stop(false));
        }
    }
}

async fn mock_qq_token() -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok().json(serde_json::json!({
        "access_token": "mock-token",
        "expires_in": 7200,
    }))
}

async fn mock_qq_generate_link(
    body: web::Json<serde_json::Value>,
    state: web::Data<MockQqState>,
) -> actix_web::HttpResponse {
    state.calls.lock().unwrap().push(MockQqCall {
        target: "generate_url_link".to_string(),
        body: body.into_inner(),
    });
    actix_web::HttpResponse::Ok().json(serde_json::json!({
        "data": {"url": "https://q.qq.com/qqbot/bind/test"},
    }))
}

async fn mock_qq_message(
    path: web::Path<(String, String)>,
    body: web::Json<serde_json::Value>,
    state: web::Data<MockQqState>,
) -> actix_web::HttpResponse {
    let (kind, id) = path.into_inner();
    let prefix = if kind == "groups" { "group" } else { "user" };
    let target = format!("{prefix}:{id}");
    state.calls.lock().unwrap().push(MockQqCall {
        target: target.clone(),
        body: body.into_inner(),
    });
    if state.failures.lock().unwrap().contains(&target) {
        return actix_web::HttpResponse::InternalServerError()
            .insert_header(("Retry-After", "0"))
            .json(serde_json::json!({
                "code": 500,
                "message": "mock retryable failure",
            }));
    }
    actix_web::HttpResponse::Ok().json(serde_json::json!({"id": "msg-stub"}))
}

struct MockWechatSendState {
    responses: VecDeque<(u16, serde_json::Value)>,
    calls: Vec<serde_json::Value>,
}

/// 本地 HTTPS 微信 iLink 发送 mock。
///
/// 生产路径固定使用 `https://ilinkai.weixin.qq.com`；测试客户端通过 reqwest
/// `resolve` 把域名指向本地回环地址并接受自签名证书，服务端的域名与协议校验
/// 仍按生产规则执行。
struct MockWechatSend {
    address: SocketAddr,
    state: Arc<Mutex<MockWechatSendState>>,
    stop: Arc<AtomicBool>,
}

impl MockWechatSend {
    fn start() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = test_pem_der(include_str!("fixtures/wechat_login_tls_cert.pem"));
        let key = test_pem_der(include_str!("fixtures/wechat_login_tls_key.pem"));
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
                )
                .expect("构造微信发送 TLS mock 配置失败"),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定微信发送 mock 端口失败");
        listener
            .set_nonblocking(true)
            .expect("设置微信发送 mock 非阻塞失败");
        let address = listener.local_addr().expect("读取微信发送 mock 地址失败");
        let state = Arc::new(Mutex::new(MockWechatSendState {
            responses: VecDeque::new(),
            calls: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = state.clone();
        let thread_stop = stop.clone();
        thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        serve_mock_wechat_send(stream, config.clone(), thread_state.clone())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(StdDuration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            state,
            stop,
        }
    }

    fn push_response(&self, status: u16, body: serde_json::Value) {
        self.state
            .lock()
            .unwrap()
            .responses
            .push_back((status, body));
    }

    fn calls(&self) -> Vec<serde_json::Value> {
        self.state.lock().unwrap().calls.clone()
    }
}

impl Drop for MockWechatSend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn test_pem_der(pem: &str) -> Vec<u8> {
    let content: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect();
    STANDARD.decode(content).expect("PEM 解码失败")
}

fn serve_mock_wechat_send(
    stream: TcpStream,
    config: Arc<rustls::ServerConfig>,
    state: Arc<Mutex<MockWechatSendState>>,
) {
    let _ = stream.set_read_timeout(Some(StdDuration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(StdDuration::from_secs(5)));
    let Ok(connection) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        match tls.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let content_length = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .next()
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match tls.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let body_end = (body_start + content_length).min(buffer.len());
    let response = {
        let mut inner = state.lock().unwrap();
        if path.starts_with("/ilink/bot/sendmessage") {
            let payload =
                serde_json::from_slice::<serde_json::Value>(&buffer[body_start..body_end])
                    .unwrap_or(serde_json::Value::Null);
            inner.calls.push(payload);
        }
        inner.responses.pop_front().unwrap_or_else(|| {
            (
                500,
                serde_json::json!({"message": "unexpected mock wechat send call"}),
            )
        })
    };
    let status_text = match response.0 {
        200 => "OK",
        500 => "Internal Server Error",
        _ => "Mock Error",
    };
    let body = serde_json::to_vec(&response.1).expect("序列化微信 mock 响应失败");
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.0,
        status_text,
        body.len()
    );
    let _ = tls.write_all(head.as_bytes());
    let _ = tls.write_all(&body);
    let _ = tls.flush();
    tls.conn.send_close_notify();
}

fn wechat_mock_http_client(mock: &MockWechatSend) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .connect_timeout(StdDuration::from_secs(5))
        .resolve("ilinkai.weixin.qq.com", mock.address)
        .tls_danger_accept_invalid_certs(true)
        .build()
        .expect("构造微信发送 mock 客户端失败")
}

#[allow(clippy::too_many_arguments)]
async fn seed_provider_account(
    pool: &MySqlPool,
    owner_user_id: i64,
    provider: &str,
    suffix: &str,
    now: NaiveDateTime,
) -> i64 {
    let account_id = insert_account(
        pool,
        owner_user_id,
        provider,
        &format!("{provider}-account-{suffix}"),
        now,
    )
    .await;
    if provider == "qq" {
        sqlx::query(
            "INSERT INTO qq_accounts \
             (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
             VALUES (?, ?, 'plain1:secret', 'https://api.bot.qq.com', ?, ?)",
        )
        .bind(account_id)
        .bind(format!("appid-{suffix}"))
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("插入 QQ 账号失败");
    } else {
        sqlx::query(
            "INSERT INTO wechat_ilink_accounts \
             (delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, login_state, \
              created_at, updated_at) \
             VALUES (?, ?, 'plain1:owner', 'plain1:bot-token', 'active', ?, ?)",
        )
        .bind(account_id)
        .bind(format!("wechat-bot-{suffix}"))
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("插入微信账号失败");
    }
    account_id
}

struct ChannelSeed<'a> {
    owner_user_id: i64,
    mode: &'a str,
    primary_provider: Option<&'a str>,
    destinations: &'a [(&'a str, i64)],
    recipient_id: i64,
    suffix: &'a str,
    now: NaiveDateTime,
}

async fn insert_channel(pool: &MySqlPool, seed: ChannelSeed<'_>) -> i64 {
    let channel_id = queries::channels::insert(
        pool,
        &queries::channels::NewChannel {
            owner_user_id: seed.owner_user_id,
            hook_type: "dingtalk",
            push_source: "投递集成测试",
            webhook_token_hash: &hash_token(&format!("token-{}", seed.suffix)),
            enabled: true,
            extra: Some(&serde_json::json!({"auth_mode": "token"})),
            mode: seed.mode,
            primary_provider: seed.primary_provider,
            wechat_pending_ttl_seconds: 3600,
            created_at: seed.now,
        },
    )
    .await
    .expect("插入投递测试通道失败");
    for (provider, account_id) in seed.destinations {
        queries::channel_destinations::insert(
            pool,
            &queries::channel_destinations::NewChannelDestination {
                channel_id,
                provider,
                delivery_account_id: *account_id,
                created_at: seed.now,
                updated_at: seed.now,
            },
        )
        .await
        .expect("插入投递测试 destination 失败");
    }
    queries::channel_targets::insert(
        pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(seed.recipient_id),
            qq_group_openid: None,
            created_at: seed.now,
        },
    )
    .await
    .expect("插入投递测试目标失败");
    channel_id
}

async fn ingest_message(
    state: &AppState,
    channel_id: i64,
    request_id: &str,
    _now: NaiveDateTime,
) -> i64 {
    let outcome = submit_delivery(
        state,
        DeliverySubmission {
            channel_id,
            request_id: request_id.to_string(),
            provider_delivery_id: Some(request_id.to_string()),
            hook_type: "dingtalk".to_string(),
            push_source: "投递集成测试".to_string(),
            source_msgtype: "text".to_string(),
            payload: Some(serde_json::json!({"text": "业务消息"})),
            content: RenderedLegContent {
                msg_type: 0,
                content: "业务消息".to_string(),
                markdown: None,
            },
            sync_fallback: false,
        },
    )
    .await
    .expect("创建 delivery 失败");
    let delivery_id = match outcome {
        SubmitOutcome::Queued { delivery_id } | SubmitOutcome::QueueUnavailable { delivery_id } => {
            delivery_id
        }
        SubmitOutcome::SyncFinished { delivery_id, .. } => delivery_id,
        SubmitOutcome::Duplicate { delivery_id } => {
            panic!("消息不应重复：{delivery_id:?}")
        }
    };
    // 测试自行执行 leg；清理主路径派发的队列任务，避免占用队列容量影响其他断言。
    let leg_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM delivery_legs WHERE delivery_id = ?")
            .bind(delivery_id)
            .fetch_all(&state.pool)
            .await
            .expect("查询派发 leg 失败");
    for leg_id in leg_ids {
        let key = qbotmessager::services::queue::leg_dedupe_key(delivery_id, leg_id);
        sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(key)
            .execute(&state.pool)
            .await
            .expect("清理测试派发任务失败");
    }
    delivery_id
}

async fn leg_rows(pool: &MySqlPool, delivery_id: i64) -> Vec<(String, String, String, i32)> {
    sqlx::query_as(
        "SELECT provider, leg_role, dispatch_state, target_count \
         FROM delivery_legs WHERE delivery_id = ? ORDER BY provider, id",
    )
    .bind(delivery_id)
    .fetch_all(pool)
    .await
    .expect("查询 leg 失败")
}

#[tokio::test]
async fn submit_creates_single_and_failover_and_rejects_legacy_parallel() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("接收人-{suffix}"), now).await;
    let qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    assert!(qq_binding > 0 && wechat_binding > 0);
    let state = make_app_state(&pool, &format!("key-{suffix}")).await;

    let single_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", qq_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-single"),
            now,
        },
    )
    .await;
    let failover_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-failover"),
            now,
        },
    )
    .await;
    let parallel_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "parallel",
            primary_provider: None,
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-parallel"),
            now,
        },
    )
    .await;

    let single = ingest_message(&state, single_channel, &format!("msg-single-{suffix}"), now).await;
    let failover = ingest_message(
        &state,
        failover_channel,
        &format!("msg-failover-{suffix}"),
        now,
    )
    .await;
    assert_eq!(
        leg_rows(&pool, single).await,
        vec![(
            "qq".to_string(),
            "primary".to_string(),
            "queued".to_string(),
            1
        )]
    );
    assert_eq!(
        leg_rows(&pool, failover).await,
        vec![(
            "qq".to_string(),
            "primary".to_string(),
            "queued".to_string(),
            1
        )]
    );
    let parallel_request = format!("msg-parallel-{suffix}");
    let parallel_error = submit_delivery(
        &state,
        DeliverySubmission {
            channel_id: parallel_channel,
            request_id: parallel_request.clone(),
            provider_delivery_id: Some(parallel_request),
            hook_type: "dingtalk".to_string(),
            push_source: "投递集成测试".to_string(),
            source_msgtype: "text".to_string(),
            payload: Some(serde_json::json!({"text": "业务消息"})),
            content: RenderedLegContent {
                msg_type: 0,
                content: "业务消息".to_string(),
                markdown: None,
            },
            sync_fallback: false,
        },
    )
    .await
    .expect_err("历史并行通道不得创建新 delivery");
    assert!(
        matches!(parallel_error, SubmitError::Unavailable(message) if message.contains("parallel 模式已移除"))
    );
    let parallel_deliveries: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE channel_id = ?")
            .bind(parallel_channel)
            .fetch_one(&pool)
            .await
            .expect("统计并行通道 delivery 失败");
    assert_eq!(parallel_deliveries, 0);
    let parallel_legs: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs l \
         JOIN deliveries d ON d.id = l.delivery_id WHERE d.channel_id = ?",
    )
    .bind(parallel_channel)
    .fetch_one(&pool)
    .await
    .expect("统计并行通道 leg 失败");
    assert_eq!(parallel_legs, 0);

    for delivery_id in [single, failover] {
        let delivery: (String, i32) =
            sqlx::query_as("SELECT status, total_targets FROM deliveries WHERE id = ?")
                .bind(delivery_id)
                .fetch_one(&pool)
                .await
                .expect("查询 delivery 失败");
        assert_eq!(delivery, ("pending".to_string(), 1));
    }
}

#[tokio::test]
async fn load_channel_ignores_bindings_for_other_destinations() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("接收人-{suffix}"), now).await;
    let qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let wechat_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-single"),
            now,
        },
    )
    .await;
    let qq_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", qq_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-qq-single"),
            now,
        },
    )
    .await;

    let loaded = load_channel(&pool, wechat_channel)
        .await
        .expect("加载通道快照失败");
    assert_eq!(loaded.snapshot.bindings.len(), 1);
    assert_eq!(loaded.snapshot.bindings[0].id, wechat_binding);
    assert_eq!(loaded.snapshot.bindings[0].provider, Provider::WechatIlink);

    let loaded = load_channel(&pool, qq_channel)
        .await
        .expect("加载通道快照失败");
    assert_eq!(loaded.snapshot.bindings.len(), 1);
    assert_eq!(loaded.snapshot.bindings[0].id, qq_binding);
    assert_eq!(loaded.snapshot.bindings[0].provider, Provider::Qq);
}

#[tokio::test]
async fn load_channel_batches_recipients_and_bindings_across_accounts() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let unrelated_qq =
        seed_provider_account(&pool, owner, "qq", &format!("{suffix}-other"), now).await;
    let recipient_a = insert_recipient(&pool, owner, &format!("批量 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("批量 B-{suffix}"), now).await;
    let recipient_c = insert_recipient(&pool, owner, &format!("批量 C-{suffix}"), now).await;
    let a_qq_binding = insert_binding(
        &pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-a-qq"),
        now,
    )
    .await;
    let a_wechat_binding = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-a-wx"),
        now,
    )
    .await;
    let b_qq_binding = insert_binding(
        &pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-b-qq"),
        now,
    )
    .await;
    let unrelated_binding = insert_binding(
        &pool,
        recipient_c,
        unrelated_qq,
        "qq",
        &format!("{suffix}-c-other"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-batch"),
            now,
        },
    )
    .await;
    for recipient_id in [recipient_b, recipient_c] {
        queries::channel_targets::insert(
            &pool,
            &queries::channel_targets::NewChannelTarget {
                channel_id,
                provider: "both",
                target_kind: "recipient",
                recipient_id: Some(recipient_id),
                qq_group_openid: None,
                created_at: now,
            },
        )
        .await
        .expect("创建批量测试通道目标失败");
    }

    let loaded = load_channel(&pool, channel_id)
        .await
        .expect("加载通道快照失败");
    assert_eq!(
        loaded
            .snapshot
            .targets
            .iter()
            .map(|target| target.recipient_id)
            .collect::<Vec<_>>(),
        vec![Some(recipient_a), Some(recipient_b), Some(recipient_c),],
        "批量加载不得改变通道目标顺序"
    );
    assert!(loaded.recipients.contains_key(&recipient_a));
    assert!(loaded.recipients.contains_key(&recipient_b));
    assert!(loaded.recipients.contains_key(&recipient_c));
    assert_eq!(loaded.recipients.len(), 3);
    assert_eq!(loaded.snapshot.recipients.len(), 3);

    let binding_ids: HashSet<i64> = loaded
        .snapshot
        .bindings
        .iter()
        .map(|binding| binding.id)
        .collect();
    assert_eq!(
        binding_ids,
        HashSet::from([a_qq_binding, a_wechat_binding, b_qq_binding])
    );
    assert_eq!(loaded.bindings.len(), 3);
    assert!(!loaded.bindings.contains_key(&unrelated_binding));
    let a_qq = loaded
        .bindings
        .get(&a_qq_binding)
        .expect("缺少 A 的 QQ 绑定");
    assert_eq!(
        (
            a_qq.recipient_id,
            a_qq.delivery_account_id,
            a_qq.provider.as_str(),
        ),
        (recipient_a, qq_account, "qq")
    );
    let a_wechat = loaded
        .bindings
        .get(&a_wechat_binding)
        .expect("缺少 A 的微信绑定");
    assert_eq!(
        (
            a_wechat.recipient_id,
            a_wechat.delivery_account_id,
            a_wechat.provider.as_str(),
        ),
        (recipient_a, wechat_account, "wechat_ilink")
    );
    let b_qq = loaded
        .bindings
        .get(&b_qq_binding)
        .expect("缺少 B 的 QQ 绑定");
    assert_eq!(
        (
            b_qq.recipient_id,
            b_qq.delivery_account_id,
            b_qq.provider.as_str()
        ),
        (recipient_b, qq_account, "qq")
    );

    let empty_recipients = queries::recipients::find_by_ids(&pool, &[])
        .await
        .expect("空接收人批量查询失败");
    assert!(empty_recipients.is_empty());
    let empty_recipient_bindings =
        queries::recipient_bindings::list_for_recipient_accounts(&pool, &[], &[(qq_account, "qq")])
            .await
            .expect("空接收人绑定批量查询失败");
    assert!(empty_recipient_bindings.is_empty());
    let missing_accounts =
        queries::recipient_bindings::list_for_recipient_accounts(&pool, &[recipient_a], &[])
            .await
            .expect("空账号绑定批量查询失败");
    assert!(missing_accounts.is_empty());
}

#[tokio::test]
async fn execute_leg_blocks_invalid_targets_after_batched_preparation() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([31u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let disabled_recipient =
        insert_recipient(&pool, owner, &format!("停用接收人-{suffix}"), now).await;
    let changed_recipient =
        insert_recipient(&pool, owner, &format!("变更接收人-{suffix}"), now).await;
    let disabled_binding = insert_binding(
        &pool,
        disabled_recipient,
        qq_account,
        "qq",
        &format!("{suffix}-disabled"),
        now,
    )
    .await;
    let changed_binding = insert_binding(
        &pool,
        changed_recipient,
        qq_account,
        "qq",
        &format!("{suffix}-changed"),
        now,
    )
    .await;
    let openid_disabled = format!("batch-disabled-{suffix}");
    let openid_changed = format!("batch-changed-{suffix}");
    for (binding_id, openid) in [
        (disabled_binding, &openid_disabled),
        (changed_binding, &openid_changed),
    ] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(binding_id)
        .execute(&pool)
        .await
        .expect("配置批量预检测试绑定身份失败");
    }
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", qq_account)],
            recipient_id: disabled_recipient,
            suffix: &format!("{suffix}-runner"),
            now,
        },
    )
    .await;
    queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(changed_recipient),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建变更接收人目标失败");
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-runner-batch-{suffix}"),
        now,
    )
    .await;
    let leg_id: i64 = sqlx::query_scalar(
        "SELECT id FROM delivery_legs WHERE delivery_id = ? AND provider = 'qq'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询批量预检测试 leg 失败");
    let target_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询批量预检测试 target 失败");
    assert_eq!(target_ids.len(), 2);
    sqlx::query("UPDATE recipients SET enabled = FALSE, updated_at = ? WHERE id = ?")
        .bind(now)
        .bind(disabled_recipient)
        .execute(&pool)
        .await
        .expect("停用批量预检接收人失败");
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_hash = ?, updated_at = ? WHERE id = ?",
    )
    .bind(hash_token(&format!("changed-{suffix}")))
    .bind(now)
    .bind(changed_binding)
    .execute(&pool)
    .await
    .expect("变更批量预检绑定哈希失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        qq_account,
        owner,
        target_ids,
        RenderedLegContent {
            msg_type: 0,
            content: "批量预检消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造批量预检任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行批量预检 leg 失败");
    assert_eq!(
        (
            outcome.total,
            outcome.delivered,
            outcome.failed,
            outcome.pending
        ),
        (2, 0, 2, 0)
    );
    type BlockedTarget = (Option<i64>, String, Option<String>, Option<String>);
    let results: Vec<BlockedTarget> = sqlx::query_as(
        "SELECT recipient_id, status, error_code, error_message \
         FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY recipient_id",
    )
    .bind(leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询批量预检 target 结果失败");
    assert_eq!(
        results,
        vec![
            (
                Some(disabled_recipient),
                "failed".to_string(),
                Some("binding_changed".to_string()),
                Some("接收人已停用".to_string()),
            ),
            (
                Some(changed_recipient),
                "failed".to_string(),
                Some("binding_changed".to_string()),
                Some("接收人平台身份已变化".to_string()),
            ),
        ],
        "批量预检应保持停用接收人与平台身份变化的阻断语义"
    );
}

#[tokio::test]
async fn failover_primary_failure_creates_only_fallback_for_failed_recipient() {
    check_primary_failure_fallback(false).await;
}

#[tokio::test]
async fn pending_fallback_is_redispatched_once_when_queue_recovers() {
    check_primary_failure_fallback(true).await;
}

async fn disabled_primary_fixture() -> (Arc<AppState>, DeliveryLegJob, i64, i64) {
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("接收人-{suffix}"), now).await;
    let _qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &suffix,
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &format!("key-{suffix}")).await;
    let delivery_id =
        ingest_message(&state, channel_id, &format!("msg-failover-{suffix}"), now).await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(qq_account)
        .execute(&pool)
        .await
        .expect("模拟账号停用失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    (state, job, wechat_binding, recipient)
}

#[tokio::test]
async fn exhausted_job_recovers_guarded_targets_and_only_fails_over_unsent_targets() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    for guarded in [false, true] {
        let (state, job, _, _) = disabled_primary_fixture().await;
        let pool = &state.pool;
        let target_id = job.target_ids[0];
        let key = qbotmessager::services::queue::leg_dedupe_key(job.delivery_id, job.leg_id);
        if guarded {
            state
                .sent_guard
                .mark_leg_target(job.delivery_id, job.leg_id, target_id)
                .await
                .unwrap();
        }
        // 模拟最后一次执行在写入目标状态前超时，业务计数仍为零。
        sqlx::query(
            "INSERT INTO jobs (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
             VALUES (?, ?, 'push', 'Failed', 3, 1, UTC_TIMESTAMP(), ?)",
        )
        .bind(serde_json::to_vec(&job).unwrap())
        .bind(uuid::Uuid::new_v4().simple().to_string())
        .bind(&key)
        .execute(pool)
        .await
        .unwrap();

        if guarded {
            // 切换到多分片后，旧 push 队列的失败行也必须先恢复业务状态。
            qbotmessager::services::queue::purge_stale_shard_jobs(pool, 2)
                .await
                .unwrap();
        } else {
            qbotmessager::services::queue::vacuum_finished(pool, 1)
                .await
                .unwrap();
        }
        let target = delivery_leg_targets::find_by_id(pool, target_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(target.attempts, 0);
        assert!(target.completed_at.is_some());
        let fallback = queries::delivery_legs::find_by_delivery_provider_role(
            pool,
            job.delivery_id,
            "wechat_ilink",
            "fallback",
        )
        .await
        .unwrap()
        .unwrap();
        let delivery = queries::deliveries::find_by_id(pool, job.delivery_id)
            .await
            .unwrap()
            .unwrap();
        if guarded {
            assert_eq!(target.status, "delivered");
            assert!(target.error_code.is_none());
            assert_eq!(fallback.status, "not_needed");
            assert_eq!(delivery.status, "delivered");
        } else {
            assert_eq!(target.status, "failed");
            assert_eq!(target.error_code.as_deref(), Some("retries_exhausted"));
            assert_eq!(fallback.dispatch_state, "ready");
            assert!(fallback.completed_at.is_none());
            assert_eq!(delivery.pending_targets, 1);
            queue_ops::redispatch_ready_legs(&state, 200).await.unwrap();
            let leg = queries::delivery_legs::find_by_id(pool, fallback.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(leg.dispatch_state, "queued");
        }
        let remaining: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE idempotency_key = ?",
        )
        .bind(&key)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
    }
}

async fn check_primary_failure_fallback(interrupt_queue: bool) {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let (mut state, job, wechat_binding, recipient) = disabled_primary_fixture().await;
    let delivery_id = job.delivery_id;
    let pool = state.pool.clone();
    let queue = if interrupt_queue {
        Arc::get_mut(&mut state).unwrap().queue.take()
    } else {
        None
    };
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行主 leg 失败");
    assert_eq!(outcome.total, 1);
    assert_eq!(outcome.delivered, 0);
    assert_eq!(outcome.failed, 0);
    assert_eq!(outcome.pending, 1);

    if interrupt_queue {
        let (id, status, dispatch, completed): (i64, String, String, Option<NaiveDateTime>) =
            sqlx::query_as(
                "SELECT id, status, dispatch_state, completed_at FROM delivery_legs \
                 WHERE delivery_id = ? AND leg_role = 'fallback'",
            )
            .bind(delivery_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(dispatch, "failed");
        assert_eq!(completed, None, "未派发的备用 leg 必须保留补派资格");
        Arc::get_mut(&mut state).unwrap().queue = queue;
        for _ in 0..2 {
            queue_ops::redispatch_ready_legs(&state, 200).await.unwrap();
        }
        let jobs: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE idempotency_key = ?",
        )
        .bind(qbotmessager::services::queue::leg_dedupe_key(
            delivery_id,
            id,
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 1);
    }

    let fallback: (String, String, String, i32) = sqlx::query_as(
        "SELECT provider, leg_role, dispatch_state, target_count FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 leg 失败");
    assert_eq!(
        fallback,
        (
            "wechat_ilink".to_string(),
            "fallback".to_string(),
            "queued".to_string(),
            1
        )
    );
    let fallback_target: (Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT recipient_binding_id, recipient_id, t.status FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         WHERE l.delivery_id = ? AND l.leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 target 失败");
    assert_eq!(
        fallback_target,
        (Some(wechat_binding), Some(recipient), "pending".to_string())
    );
}

#[tokio::test]
async fn context_missing_is_terminal_without_pending_and_fails_over_to_qq() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("接收人-{suffix}"), now).await;
    let _qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET bot_token = ?, ilink_user_id = ?, login_state = 'active' \
         WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("bot-token", Some(&key)))
    .bind(encrypt_secret("ilink-user", Some(&key)))
    .bind(wechat_account)
    .execute(&pool)
    .await
    .expect("更新微信账号凭据失败");
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ?, \
         context_token = NULL, context_token_hash = NULL, context_token_captured_at = NULL \
         WHERE id = ?",
    )
    .bind(encrypt_secret("wechat-user", Some(&key)))
    .bind(hash_token("wechat-user"))
    .bind(wechat_binding)
    .execute(&pool)
    .await
    .expect("清空微信上下文失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("wechat_ilink"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-failover"),
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &key).await;
    let content = RenderedLegContent {
        msg_type: 0,
        content: "业务消息".to_string(),
        markdown: None,
    };
    let delivery_id =
        ingest_message(&state, channel_id, &format!("msg-missing-{suffix}"), now).await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id \
         WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::WechatIlink,
        wechat_account,
        owner,
        vec![target_id],
        content.clone(),
        now.and_utc().timestamp(),
    )
    .expect("构造微信主 leg 任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行微信主 leg 失败");
    assert_eq!(outcome.pending, 1);
    assert_eq!(outcome.failed, 0);

    let primary: (String, Option<String>) =
        sqlx::query_as("SELECT status, error_code FROM delivery_leg_targets WHERE id = ?")
            .bind(target_id)
            .fetch_one(&pool)
            .await
            .expect("查询微信主 target 失败");
    assert_eq!(primary.0, "failed");
    assert_eq!(primary.1.as_deref(), Some("context_missing"));
    let pending_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("统计 context_missing 待补发失败");
    assert_eq!(pending_count, 0);

    let (fallback_leg_id, fallback_target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id \
         WHERE l.delivery_id = ? AND l.leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("缺少 QQ 备用 leg");
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'delivered', sent_at = ?, completed_at = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(fallback_target_id)
    .execute(&pool)
    .await
    .expect("模拟 QQ 备用送达失败");
    let canceled =
        queries::delivery_leg_targets::cancel_superseded_for_delivery(&pool, delivery_id, now)
            .await
            .expect("执行接管查询失败");
    assert_eq!(canceled, 0);
    assert!(
        queries::delivery_leg_targets::list_pending_context_expired_for_delivery(
            &pool,
            delivery_id,
        )
        .await
        .expect("读取转投提醒目标失败")
        .is_empty()
    );
    let fallback_job = DeliveryLegJob::new(
        delivery_id,
        fallback_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![fallback_target_id],
        content.clone(),
        now.and_utc().timestamp(),
    )
    .expect("构造 QQ 备用 leg 任务失败");
    let fallback_outcome = execute_leg(&state, &fallback_job, true)
        .await
        .expect("汇总 QQ 备用 leg 失败");
    assert_eq!(fallback_outcome.delivered, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询 delivery 状态失败");
    assert_eq!(status, "delivered");
    let preserved: (String, Option<String>) =
        sqlx::query_as("SELECT status, error_code FROM delivery_leg_targets WHERE id = ?")
            .bind(target_id)
            .fetch_one(&pool)
            .await
            .expect("查询微信 target 失败");
    assert_eq!(
        preserved,
        ("failed".to_string(), Some("context_missing".to_string()))
    );

    let single_channel = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-single"),
            now,
        },
    )
    .await;
    let single_delivery = ingest_message(
        &state,
        single_channel,
        &format!("msg-missing-single-{suffix}"),
        now,
    )
    .await;
    let (single_leg_id, single_target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id \
         WHERE l.delivery_id = ?",
    )
    .bind(single_delivery)
    .fetch_one(&pool)
    .await
    .expect("查询单通道 leg 失败");
    let single_job = DeliveryLegJob::new(
        single_delivery,
        single_leg_id,
        Provider::WechatIlink,
        wechat_account,
        owner,
        vec![single_target_id],
        content,
        now.and_utc().timestamp(),
    )
    .expect("构造单通道任务失败");
    let single_outcome = execute_leg(&state, &single_job, true)
        .await
        .expect("执行单通道 context_missing 失败");
    assert_eq!(single_outcome.failed, 1);
    assert_eq!(single_outcome.pending, 0);
    let single_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(single_delivery)
        .fetch_one(&pool)
        .await
        .expect("查询单通道 delivery 失败");
    assert_eq!(single_status, "failed");
    let fallback_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(single_delivery)
    .fetch_one(&pool)
    .await
    .expect("统计单通道备用 leg 失败");
    assert_eq!(fallback_count, 0);
}

#[actix_web::test]
async fn qq_failover_reminder_is_target_scoped_budgeted_and_idempotent() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock = MockQq::start();
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置 QQ mock 账号失败");
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient_a = insert_recipient(&pool, owner, &format!("转投 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("缺失 B-{suffix}"), now).await;
    let openid_a = format!("qqopenidA{suffix}");
    let openid_b = format!("qqopenidB{suffix}");
    let qq_binding_a = insert_binding(
        &pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-qq-a"),
        now,
    )
    .await;
    let qq_binding_b = insert_binding(
        &pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-qq-b"),
        now,
    )
    .await;
    for (binding_id, openid) in [(qq_binding_a, &openid_a), (qq_binding_b, &openid_b)] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(binding_id)
        .execute(&pool)
        .await
        .expect("更新 QQ 绑定身份失败");
    }
    let wechat_binding_a = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    let wechat_binding_b = insert_binding(
        &pool,
        recipient_b,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-b"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("wechat_ilink"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-reminder"),
            now,
        },
    )
    .await;
    let logical_a: i64 = sqlx::query_scalar(
        "SELECT id FROM channel_targets WHERE channel_id = ? AND recipient_id = ?",
    )
    .bind(channel_id)
    .bind(recipient_a)
    .fetch_one(&pool)
    .await
    .expect("查询 A 通道目标失败");
    let logical_b = queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建 B 通道目标失败");
    let long_body = "告".repeat(1990);
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, primary_provider, hook_type, push_source, \
          source_msgtype, content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, ?, 'failover', 'wechat_ilink', 'github', '测试', 'push', ?, ?, 'pending', \
                 2, ?, ?)",
    )
    .bind(owner)
    .bind(channel_id)
    .bind(format!("qq-reminder-{suffix}"))
    .bind(&long_body)
    .bind(long_body.chars().count() as i32)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入转投提醒 delivery 失败")
    .last_insert_id() as i64;
    let primary_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', ?, 'primary', 'pending', 'queued', 2, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(wechat_account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信主 leg 失败")
    .last_insert_id() as i64;
    let fallback_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'fallback', 'pending', 'queued', 2, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(qq_account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 QQ 备用 leg 失败")
    .last_insert_id() as i64;
    let primary_a = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, channel_target_id, recipient_id, recipient_binding_id, \
          target_kind, target_hash, target_label, status, error_code, error_message, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, 'recipient', ?, '微信 A', 'pending', '-2', '微信上下文已失效', ?, ?)",
    )
    .bind(delivery_id)
    .bind(primary_leg)
    .bind(logical_a)
    .bind(recipient_a)
    .bind(wechat_binding_a)
    .bind(format!("wx-a-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 A target 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, channel_target_id, recipient_id, recipient_binding_id, \
          target_kind, target_hash, target_label, status, error_code, error_message, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, 'recipient', ?, '微信 B', 'failed', 'context_missing', \
                 '微信绑定没有可用上下文', ?, ?)",
    )
    .bind(delivery_id)
    .bind(primary_leg)
    .bind(logical_b)
    .bind(recipient_b)
    .bind(wechat_binding_b)
    .bind(format!("wx-b-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 B target 失败");
    let mut fallback_target_a = 0;
    let mut fallback_target_b = 0;
    for (logical_target, recipient, binding, openid, label, target_id) in [
        (
            logical_a,
            recipient_a,
            qq_binding_a,
            openid_a.as_str(),
            "QQ A",
            &mut fallback_target_a,
        ),
        (
            logical_b,
            recipient_b,
            qq_binding_b,
            openid_b.as_str(),
            "QQ B",
            &mut fallback_target_b,
        ),
    ] {
        *target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
              recipient_binding_id, target_kind, platform_target, target_hash, target_label, \
              status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'recipient', ?, ?, ?, 'pending', ?, ?)",
        )
        .bind(delivery_id)
        .bind(fallback_leg)
        .bind(logical_target)
        .bind(recipient)
        .bind(binding)
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(label)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入 QQ 备用 target 失败")
        .last_insert_id() as i64;
    }

    let state = make_app_state(&pool, &key).await;
    let content = RenderedLegContent {
        msg_type: 0,
        content: long_body.clone(),
        markdown: None,
    };
    let job = DeliveryLegJob::new(
        delivery_id,
        fallback_leg,
        Provider::Qq,
        qq_account,
        owner,
        vec![fallback_target_a, fallback_target_b],
        content,
        now.and_utc().timestamp(),
    )
    .expect("构造 QQ 备用任务失败");

    mock.fail(&format!("user:{openid_a}"));
    let first = execute_leg(&state, &job, false)
        .await
        .expect("首次执行 QQ 备用 leg 失败");
    assert!(first.any_retryable);
    mock.clear_failures();
    let second = execute_leg(&state, &job, true)
        .await
        .expect("重试 QQ 备用 leg 失败");
    assert_eq!(
        (
            second.total,
            second.delivered,
            second.pending,
            second.failed
        ),
        (2, 2, 0, 0)
    );
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询转投 delivery 状态失败");
    assert_eq!(delivery_status, "delivered");

    let request_ids: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, provider_request_id FROM delivery_leg_targets \
         WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(fallback_target_a)
    .bind(fallback_target_b)
    .fetch_all(&pool)
    .await
    .expect("查询 provider 请求标识失败");
    assert_eq!(request_ids.len(), 2);
    for (target_id, request_id) in request_ids {
        assert_eq!(
            request_id.as_deref(),
            Some("msg-stub"),
            "target {target_id} 缺少 QQ 响应请求标识"
        );
    }

    let cancelled: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, error_code, cancel_reason FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(primary_a)
    .fetch_one(&pool)
    .await
    .expect("查询接管后的微信 target 失败");
    assert_eq!(
        cancelled,
        (
            "cancelled".to_string(),
            Some("-2".to_string()),
            Some("superseded_by_provider".to_string()),
        )
    );

    let calls = mock.calls();
    let a_target = format!("user:{openid_a}");
    let b_target = format!("user:{openid_b}");
    let a_calls: Vec<_> = calls
        .iter()
        .filter(|call| call.target == a_target)
        .collect();
    let b_calls: Vec<_> = calls
        .iter()
        .filter(|call| call.target == b_target)
        .collect();
    assert_eq!(a_calls.len(), 4, "首次三次临时失败加重试一次");
    assert_eq!(b_calls.len(), 1);
    let reminder = format!("\n\n*{QQ_CONTEXT_EXPIRED_REMINDER}");
    for call in a_calls {
        assert_eq!(call.body["msg_type"], 0);
        let text = call.body["content"]
            .as_str()
            .expect("QQ 文本消息缺少 content");
        assert!(text.chars().count() <= 2000);
        assert!(text.ends_with(&reminder));
        assert_eq!(text.matches(QQ_CONTEXT_EXPIRED_REMINDER).count(), 1);
        assert!(call.body.get("markdown").is_none());
    }
    assert_eq!(
        b_calls[0].body["content"].as_str(),
        Some(long_body.as_str())
    );
    assert!(
        !b_calls[0].body["content"]
            .as_str()
            .unwrap_or_default()
            .contains(QQ_CONTEXT_EXPIRED_REMINDER)
    );
    let notice_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices WHERE delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("统计转投提醒账本失败");
    assert_eq!(notice_count, 0);
}

#[tokio::test]
async fn failover_takeover_cancels_pending_wechat_and_keeps_delivery_delivered() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient_a = insert_recipient(&pool, owner, &format!("转投 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("缺失 B-{suffix}"), now).await;
    let recipient_c = insert_recipient(&pool, owner, &format!("网络 C-{suffix}"), now).await;
    let binding_a = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-a"),
        now,
    )
    .await;
    for (recipient, account, provider, label) in [
        (recipient_b, wechat_account, "wechat_ilink", "b"),
        (recipient_c, wechat_account, "wechat_ilink", "c"),
    ] {
        insert_binding(
            &pool,
            recipient,
            account,
            provider,
            &format!("{suffix}-{label}"),
            now,
        )
        .await;
    }
    // 未绑定 QQ 不影响接管查询；备用 target 的快照身份在测试中不使用。
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("wechat_ilink"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-takeover"),
            now,
        },
    )
    .await;
    let logical_target_a: i64 = sqlx::query_scalar(
        "SELECT id FROM channel_targets WHERE channel_id = ? AND recipient_id = ?",
    )
    .bind(channel_id)
    .bind(recipient_a)
    .fetch_one(&pool)
    .await
    .expect("查询通道目标失败");
    let mut logical_targets = vec![logical_target_a];
    for recipient in [recipient_b, recipient_c] {
        let id = queries::channel_targets::insert(
            &pool,
            &queries::channel_targets::NewChannelTarget {
                channel_id,
                provider: "both",
                target_kind: "recipient",
                recipient_id: Some(recipient),
                qq_group_openid: None,
                created_at: now,
            },
        )
        .await
        .expect("创建通道目标失败");
        logical_targets.push(id);
    }
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, primary_provider, hook_type, push_source, \
          source_msgtype, content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, ?, 'failover', 'wechat_ilink', 'github', '测试', 'push', '业务消息', 4, \
                 'running', 3, ?, ?)",
    )
    .bind(owner)
    .bind(channel_id)
    .bind(format!("msg-takeover-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入主备 delivery 失败")
    .last_insert_id() as i64;
    let primary_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', ?, 'primary', 'pending', 'queued', 3, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(wechat_account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信主 leg 失败")
    .last_insert_id() as i64;
    let fallback_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'fallback', 'pending', 'queued', 3, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(qq_account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 QQ 备用 leg 失败")
    .last_insert_id() as i64;
    let mut wechat_target_ids = Vec::new();
    let mut qq_target_ids = Vec::new();
    for (logical_target_id, recipient, status, error_code, error_message) in [
        (
            logical_targets[0],
            recipient_a,
            "pending",
            Some("-2"),
            Some("微信上下文已失效"),
        ),
        (
            logical_targets[1],
            recipient_b,
            "failed",
            Some("context_missing"),
            Some("微信绑定没有可用的上下文"),
        ),
        (
            logical_targets[2],
            recipient_c,
            "failed",
            Some("network"),
            Some("网络错误"),
        ),
    ] {
        let wechat_target = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
              recipient_binding_id, target_kind, target_hash, target_label, status, error_code, \
              error_message, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'recipient', ?, '微信接收人', ?, ?, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(primary_leg)
        .bind(logical_target_id)
        .bind(recipient)
        .bind((recipient == recipient_a).then_some(binding_a))
        .bind(format!("wx-hash-{suffix}-{recipient}"))
        .bind(status)
        .bind(error_code)
        .bind(error_message)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入微信 target 失败")
        .last_insert_id() as i64;
        wechat_target_ids.push(wechat_target);
        let qq_target = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, channel_target_id, recipient_id, target_kind, \
              target_hash, target_label, status, sent_at, completed_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'recipient', ?, 'QQ 接收人', 'delivered', ?, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(fallback_leg)
        .bind(logical_target_id)
        .bind(recipient)
        .bind(format!("qq-hash-{suffix}-{recipient}"))
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入 QQ target 失败")
        .last_insert_id() as i64;
        qq_target_ids.push(qq_target);
    }
    let expired_at = now + Duration::hours(1);
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, recipient_id, \
          recipient_binding_id, content, original_created_at, expires_at, status, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(primary_leg)
    .bind(wechat_target_ids[0])
    .bind(channel_id)
    .bind(recipient_a)
    .bind(binding_a)
    .bind("enc1:test")
    .bind(now - Duration::minutes(1))
    .bind(expired_at)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入活跃待补发失败");

    let detail = queries::delivery_leg_targets::list_detail_for_delivery(&pool, delivery_id)
        .await
        .expect("读取 delivery 详情失败");
    let pending_for = |target_id: i64| {
        detail
            .iter()
            .find(|(target, ..)| target.id == target_id)
            .and_then(|(.., pending)| *pending)
    };
    assert_eq!(pending_for(wechat_target_ids[0]), Some(expired_at));
    assert!(pending_for(wechat_target_ids[1]).is_none());
    assert!(pending_for(wechat_target_ids[2]).is_none());

    for (status, expected) in [
        ("replaying", true),
        ("cancelled", false),
        ("expired", false),
        ("delivered", false),
        ("pending", true),
    ] {
        sqlx::query(
            "UPDATE wechat_pending_outbox SET status = ?, completed_at = ? WHERE delivery_id = ?",
        )
        .bind(status)
        .bind((status != "pending").then_some(now))
        .bind(delivery_id)
        .execute(&pool)
        .await
        .expect("切换待补发状态失败");
        let detail = queries::delivery_leg_targets::list_detail_for_delivery(&pool, delivery_id)
            .await
            .expect("读取 delivery 详情失败");
        let pending = detail
            .iter()
            .find(|(target, ..)| target.id == wechat_target_ids[0])
            .and_then(|(.., pending)| *pending);
        assert_eq!(pending.is_some(), expected, "status={status}");
    }

    let reminder_targets =
        queries::delivery_leg_targets::list_pending_context_expired_for_delivery(
            &pool,
            delivery_id,
        )
        .await
        .expect("读取转投提醒目标失败");
    assert_eq!(
        reminder_targets,
        vec![(Some(logical_targets[0]), Some(recipient_a))]
    );
    assert_eq!(
        queries::delivery_leg_targets::cancel_superseded_for_delivery(&pool, delivery_id, now)
            .await
            .expect("执行主备接管失败"),
        1
    );
    assert_eq!(
        queries::delivery_leg_targets::cancel_superseded_for_delivery(&pool, delivery_id, now)
            .await
            .expect("重复执行主备接管失败"),
        0
    );
    assert_eq!(
        queries::wechat_pending::cancel_superseded_for_delivery(&pool, delivery_id, now)
            .await
            .expect("取消待补发失败"),
        1
    );
    let cancelled: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, error_code, error_message, cancel_reason \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(wechat_target_ids[0])
    .fetch_one(&pool)
    .await
    .expect("读取接管后的微信 target 失败");
    assert_eq!(
        cancelled,
        (
            "cancelled".to_string(),
            Some("-2".to_string()),
            Some("微信上下文已失效".to_string()),
            Some("superseded_by_provider".to_string()),
        )
    );
    let unchanged: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, error_code FROM delivery_leg_targets WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(wechat_target_ids[1])
    .bind(wechat_target_ids[2])
    .fetch_all(&pool)
    .await
    .expect("读取非接管 target 失败");
    assert_eq!(
        unchanged,
        vec![
            ("failed".to_string(), Some("context_missing".to_string())),
            ("failed".to_string(), Some("network".to_string())),
        ]
    );
    let pending_state: (String, Option<String>) = sqlx::query_as(
        "SELECT status, cancel_reason FROM wechat_pending_outbox WHERE delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取取消后的待补发失败");
    assert_eq!(
        pending_state,
        (
            "cancelled".to_string(),
            Some("superseded_by_provider".to_string())
        )
    );
    let detail = queries::delivery_leg_targets::list_detail_for_delivery(&pool, delivery_id)
        .await
        .expect("读取接管后详情失败");
    assert!(
        detail
            .iter()
            .find(|(target, ..)| target.id == wechat_target_ids[0])
            .is_some_and(|(.., pending)| pending.is_none())
    );

    let state = make_app_state(&pool, &format!("key-{suffix}")).await;
    let fallback_job = DeliveryLegJob::new(
        delivery_id,
        fallback_leg,
        Provider::Qq,
        qq_account,
        owner,
        qq_target_ids,
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造备用 leg 任务失败");
    let outcome = execute_leg(&state, &fallback_job, true)
        .await
        .expect("汇总接管后的 delivery 失败");
    assert_eq!(outcome.delivered, 3);
    let status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询接管后 delivery 状态失败");
    assert_eq!(status, "delivered");
    let primary_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_legs WHERE id = ?")
            .bind(primary_leg)
            .fetch_one(&pool)
            .await
            .expect("查询主 leg 状态失败");
    assert_eq!(primary_status, "failed");
}

struct FailoverReplayFixture {
    state: Arc<AppState>,
    mock_qq: MockQq,
    owner: i64,
    qq_account: i64,
    delivery_id: i64,
    wechat_binding_a: i64,
    fallback_leg_id: i64,
    fallback_target_a: i64,
    fallback_target_b: i64,
    openid_b: String,
}

async fn seed_failover_replay_fixture(
    pool: &MySqlPool,
    key: &str,
    now: NaiveDateTime,
    suffix: &str,
) -> FailoverReplayFixture {
    let owner = insert_user(pool, suffix, now).await;
    let mock_qq = MockQq::start();
    let state = make_app_state(pool, key).await;
    let qq_account = seed_provider_account(pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(key)))
    .bind(&mock_qq.base_url)
    .bind(qq_account)
    .execute(pool)
    .await
    .expect("配置回放 QQ 账号失败");
    let wechat_account =
        seed_provider_account(pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET bot_token = ?, ilink_user_id = ?, login_state = 'active' \
         WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("bot-token", Some(key)))
    .bind(encrypt_secret("ilink-user", Some(key)))
    .bind(wechat_account)
    .execute(pool)
    .await
    .expect("配置回放微信账号失败");
    let recipient_a = insert_recipient(pool, owner, &format!("回放 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(pool, owner, &format!("回放 B-{suffix}"), now).await;
    let openid_a = format!("replay-qq-a-{suffix}");
    let openid_b = format!("replay-qq-b-{suffix}");
    let qq_binding_a = insert_binding(
        pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-qq-a"),
        now,
    )
    .await;
    let qq_binding_b = insert_binding(
        pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-qq-b"),
        now,
    )
    .await;
    for (binding_id, openid) in [(&qq_binding_a, &openid_a), (&qq_binding_b, &openid_b)] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(key)))
        .bind(hash_token(openid))
        .bind(*binding_id)
        .execute(pool)
        .await
        .expect("更新回放 QQ 绑定失败");
    }
    let wechat_binding_a = insert_binding(
        pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    insert_binding(
        pool,
        recipient_b,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-b"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("wechat_ilink"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-replay"),
            now,
        },
    )
    .await;
    queries::channel_targets::insert(
        pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建回放 B 通道目标失败");
    let delivery_id =
        ingest_message(&state, channel_id, &format!("msg-replay-{suffix}"), now).await;
    let primary_rows: Vec<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT t.id, t.recipient_id, t.channel_target_id FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         WHERE l.delivery_id = ? AND l.leg_role = 'primary' ORDER BY t.recipient_id",
    )
    .bind(delivery_id)
    .fetch_all(pool)
    .await
    .expect("查询回放主 target 失败");
    assert_eq!(primary_rows.len(), 2);
    let (primary_target_a, logical_a) = primary_rows
        .iter()
        .find(|(_, recipient_id, _)| *recipient_id == Some(recipient_a))
        .and_then(|(target_id, _, logical)| (*logical).map(|logical| (*target_id, logical)))
        .expect("缺少 A 的微信主 target");
    let (primary_target_b, logical_b) = primary_rows
        .iter()
        .find(|(_, recipient_id, _)| *recipient_id == Some(recipient_b))
        .and_then(|(target_id, _, logical)| (*logical).map(|logical| (*target_id, logical)))
        .expect("缺少 B 的微信主 target");
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'pending', error_code = '-2', \
         error_message = '微信上下文已失效' WHERE id = ?",
    )
    .bind(primary_target_a)
    .execute(pool)
    .await
    .expect("标记 A 微信上下文过期失败");
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'failed', error_code = 'network', \
         error_message = '网络错误' WHERE id = ?",
    )
    .bind(primary_target_b)
    .execute(pool)
    .await
    .expect("标记 B 微信失败失败");
    let store = WechatPendingStore::new(pool.clone(), Some(key.to_string()));
    assert!(matches!(
        store
            .stage_context_expired(primary_target_a, "业务消息", now.and_utc())
            .await
            .expect("A 进入待补发失败"),
        PendingStageResult::Staged { .. }
    ));
    let fallback_leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'fallback', 'pending', 'queued', 2, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(qq_account)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入回放 QQ 备用 leg 失败")
    .last_insert_id() as i64;
    let mut fallback_target_a = 0;
    let mut fallback_target_b = 0;
    for (logical_target_id, recipient_id, binding_id, openid, is_a) in [
        (logical_a, recipient_a, qq_binding_a, &openid_a, true),
        (logical_b, recipient_b, qq_binding_b, &openid_b, false),
    ] {
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
              recipient_binding_id, target_kind, platform_target, target_hash, target_label, \
              status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'recipient', ?, ?, ?, 'pending', ?, ?)",
        )
        .bind(delivery_id)
        .bind(fallback_leg_id)
        .bind(logical_target_id)
        .bind(recipient_id)
        .bind(binding_id)
        .bind(encrypt_secret(openid, Some(key)))
        .bind(hash_token(openid))
        .bind(if is_a { "QQ 备用 A" } else { "QQ 备用 B" })
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("插入回放 QQ 备用 target 失败")
        .last_insert_id() as i64;
        if is_a {
            fallback_target_a = target_id;
        } else {
            fallback_target_b = target_id;
        }
    }
    FailoverReplayFixture {
        state,
        mock_qq,
        owner,
        qq_account,
        delivery_id,
        wechat_binding_a,
        fallback_leg_id,
        fallback_target_a,
        fallback_target_b,
        openid_b,
    }
}

#[actix_web::test]
async fn wechat_replay_success_cancels_only_matching_qq_fallback_target() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([12u8; 32]);
    let fixture = seed_failover_replay_fixture(&pool, &key, now, &suffix).await;
    let store = WechatPendingStore::new(pool.clone(), Some(key.clone()));
    let report = store
        .replay_for_binding(
            fixture.wechat_binding_a,
            now.and_utc() + Duration::seconds(1),
            chrono::FixedOffset::east_opt(8 * 3600).expect("东八区偏移应有效"),
            |_request| std::future::ready(PendingReplayOutcome::Delivered),
        )
        .await
        .expect("微信待补发恢复失败");
    assert_eq!(report.delivered, 1);

    let fallback_rows: Vec<(i64, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, status, cancel_reason, error_message FROM delivery_leg_targets \
         WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(fixture.fallback_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询补发后的备用 target 失败");
    let fallback_a = fallback_rows
        .iter()
        .find(|(target_id, ..)| *target_id == fixture.fallback_target_a)
        .expect("缺少 A 备 target");
    assert_eq!(fallback_a.1, "cancelled");
    assert_eq!(fallback_a.2.as_deref(), Some("primary_delivered"));
    assert_eq!(fallback_a.3.as_deref(), Some("主通道已送达，取消备用发送"));
    let fallback_b = fallback_rows
        .iter()
        .find(|(target_id, ..)| *target_id == fixture.fallback_target_b)
        .expect("缺少 B 备 target");
    assert_eq!(fallback_b.1, "pending");

    let job = DeliveryLegJob::new(
        fixture.delivery_id,
        fixture.fallback_leg_id,
        Provider::Qq,
        fixture.qq_account,
        fixture.owner,
        vec![fixture.fallback_target_a, fixture.fallback_target_b],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造回放后的 QQ 备用任务失败");
    let outcome = execute_leg(&fixture.state, &job, true)
        .await
        .expect("执行回放后的 QQ 备用 leg 失败");
    assert_eq!(
        (
            outcome.total,
            outcome.delivered,
            outcome.failed,
            outcome.pending
        ),
        (2, 2, 0, 0)
    );
    let calls = fixture.mock_qq.calls();
    assert_eq!(calls.len(), 1, "仅未由微信送达的 B 应发送 QQ");
    assert_eq!(calls[0].target, format!("user:{}", fixture.openid_b));
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(fixture.delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询回放后 delivery 状态失败");
    assert_eq!(delivery_status, "delivered");
}

#[actix_web::test]
async fn failover_replay_inflight_defers_qq_fallback_and_cancels_after_success() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([13u8; 32]);
    let fixture = seed_failover_replay_fixture(&pool, &key, now, &suffix).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let replay_pool = pool.clone();
    let replay_key = key.clone();
    let replay_binding = fixture.wechat_binding_a;
    let replay_now = now.and_utc() + Duration::seconds(1);
    let entered_replay = entered.clone();
    let release_replay = release.clone();
    let replay_task = tokio::spawn(async move {
        let store = WechatPendingStore::new(replay_pool, Some(replay_key));
        store
            .replay_for_binding(
                replay_binding,
                replay_now,
                chrono::FixedOffset::east_opt(8 * 3600).expect("东八区偏移应有效"),
                move |_request| {
                    let entered = entered_replay.clone();
                    let release = release_replay.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        PendingReplayOutcome::Delivered
                    }
                },
            )
            .await
    });
    tokio::time::timeout(StdDuration::from_secs(5), entered.notified())
        .await
        .expect("等待微信补发领取超时");

    let job = DeliveryLegJob::new(
        fixture.delivery_id,
        fixture.fallback_leg_id,
        Provider::Qq,
        fixture.qq_account,
        fixture.owner,
        vec![fixture.fallback_target_a, fixture.fallback_target_b],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造并发回放的 QQ 备用任务失败");
    let outcome = execute_leg(&fixture.state, &job, false)
        .await
        .expect("并发执行 QQ 备用 leg 失败");
    assert!(outcome.any_retryable, "微信补发中的 target 应延后备用发送");
    let calls = fixture.mock_qq.calls();
    assert_eq!(calls.len(), 1, "并发期间只应发送未在补发的 B");
    assert_eq!(calls[0].target, format!("user:{}", fixture.openid_b));
    let fallback_a_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_leg_targets WHERE id = ?")
            .bind(fixture.fallback_target_a)
            .fetch_one(&pool)
            .await
            .expect("查询延后的 A 备用 target 失败");
    assert_eq!(fallback_a_status, "pending");

    release.notify_one();
    let replay_report = replay_task
        .await
        .expect("等待微信补发任务 panic")
        .expect("微信补发任务失败");
    assert_eq!(replay_report.delivered, 1);
    let fallback_a: (String, Option<String>) =
        sqlx::query_as("SELECT status, cancel_reason FROM delivery_leg_targets WHERE id = ?")
            .bind(fixture.fallback_target_a)
            .fetch_one(&pool)
            .await
            .expect("查询补发成功后的 A 备用 target 失败");
    assert_eq!(
        fallback_a,
        (
            "cancelled".to_string(),
            Some("primary_delivered".to_string())
        )
    );
    assert_eq!(fixture.mock_qq.calls().len(), 1);
}

#[tokio::test]
async fn pending_window_expiry_marks_target_and_outbox_expired() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("待补发 {suffix}"), now).await;
    insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-expire"),
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &key).await;
    let delivery_id =
        ingest_message(&state, channel_id, &format!("msg-expire-{suffix}"), now).await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id \
         WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询待补发 leg 失败");
    sqlx::query(
        "UPDATE delivery_leg_targets SET error_code = '-2', error_message = '微信上下文已失效' \
         WHERE id = ?",
    )
    .bind(target_id)
    .execute(&pool)
    .await
    .expect("标记上下文过期 target 失败");
    let store = WechatPendingStore::new(pool.clone(), Some(key));
    assert!(matches!(
        store
            .stage_context_expired(target_id, "待补发正文", now.and_utc())
            .await
            .expect("暂存待补发失败"),
        PendingStageResult::Staged { .. }
    ));
    sqlx::query("UPDATE wechat_pending_outbox SET expires_at = ? WHERE delivery_id = ?")
        .bind(now - Duration::seconds(1))
        .bind(delivery_id)
        .execute(&pool)
        .await
        .expect("提前待补发到期时间失败");
    assert_eq!(
        store.expire_due(now.and_utc()).await.expect("处理到期失败"),
        vec![delivery_id]
    );
    let target: (String, Option<String>, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, error_code, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期 target 失败");
    assert_eq!(target.0, "expired");
    assert_eq!(
        target.1.as_deref(),
        Some("-2"),
        "待补发过期保留原始 -2 错误码，供 QQ 转投提醒按 target 判定"
    );
    assert!(target.2.is_some());
    let reminder_targets =
        queries::delivery_leg_targets::list_pending_context_expired_for_delivery(
            &pool,
            delivery_id,
        )
        .await
        .expect("读取过期后的转投提醒目标失败");
    assert_eq!(reminder_targets.len(), 1);
    let pending: (String, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, completed_at FROM wechat_pending_outbox WHERE delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期待补发失败");
    assert_eq!(pending.0, "expired");
    assert!(pending.1.is_some());

    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::WechatIlink,
        wechat_account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "待补发正文".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造过期 leg 任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("汇总到期 delivery 失败");
    assert_eq!(outcome.failed, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询到期 delivery 状态失败");
    assert_eq!(status, "expired");
}

#[tokio::test]
async fn wechat_pending_replay_is_ordered_encrypted_and_cancelled_by_qq_success() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let fernet_key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("account-{suffix}"),
        now,
    )
    .await;
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, bot_token, login_state, created_at, updated_at) \
         VALUES (?, ?, 'enc1:bot-token', 'active', ?, ?)",
    )
    .bind(account)
    .bind(format!("wechat-bot-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信账号失败");
    let recipient = insert_recipient(&pool, owner, &format!("接收人-{suffix}"), now).await;
    let qq_account = insert_account(&pool, owner, "qq", &format!("QQ 账号-{suffix}"), now).await;
    let binding = insert_binding(
        &pool,
        recipient,
        account,
        "wechat_ilink",
        &suffix,
        now - Duration::hours(3),
    )
    .await;

    let mut target_ids = Vec::new();
    for index in 0..2 {
        let delivery_id = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
              content_text, content_len, status, total_targets, created_at, updated_at) \
             VALUES (?, ?, 'single', 'github', '消息测试', 'text', ?, 8, 'pending', 1, ?, ?)",
        )
        .bind(owner)
        .bind(format!("msg-pending-{suffix}-{index}"))
        .bind(format!("待补发消息 {index}"))
        .bind(now - Duration::hours(3 - i64::from(index)))
        .bind(now - Duration::hours(3 - i64::from(index)))
        .execute(&pool)
        .await
        .expect("插入待补发 delivery 失败")
        .last_insert_id() as i64;
        let leg_id = sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
              target_count, created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', ?, 'primary', 'pending', 1, ?, ?)",
        )
        .bind(delivery_id)
        .bind(owner)
        .bind(account)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入待补发 leg 失败")
        .last_insert_id() as i64;
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
              target_hash, target_label, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'recipient', ?, '接收人', 'pending', ?, ?)",
        )
        .bind(delivery_id)
        .bind(leg_id)
        .bind(recipient)
        .bind(binding)
        .bind(format!("target-hash-{suffix}-{index}"))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入待补发 target 失败")
        .last_insert_id() as i64;
        target_ids.push((delivery_id, target_id));
    }

    let store = WechatPendingStore::new(pool.clone(), Some(fernet_key));
    for (index, (_delivery_id, target_id)) in target_ids.iter().enumerate() {
        let staged = store
            .stage_context_expired(*target_id, &format!("待补发消息 {index}"), Utc::now())
            .await
            .expect("暂存待补发失败");
        assert!(matches!(staged, PendingStageResult::Staged { .. }));
    }
    let encrypted: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM wechat_pending_outbox WHERE recipient_binding_id = ? \
         ORDER BY original_created_at, id",
    )
    .bind(binding)
    .fetch_all(&pool)
    .await
    .expect("查询待补发密文失败");
    assert_eq!(encrypted.len(), 2);
    assert!(
        encrypted
            .iter()
            .all(|content| !content.contains("待补发消息"))
    );

    let mut bodies = Vec::new();
    let report = store
        .replay_for_binding(
            binding,
            Utc::now(),
            chrono::FixedOffset::east_opt(8).expect("东八区偏移应有效"),
            |request| {
                let request: PendingReplayRequest = request;
                bodies.push(request.body.clone());
                async { PendingReplayOutcome::Delivered }
            },
        )
        .await
        .expect("补发待补发消息失败");
    assert_eq!(report.delivered, 2);
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].starts_with("延迟送达（原始时间："));
    assert!(bodies[0].ends_with("\n待补发消息 0"));
    assert!(bodies[1].starts_with("延迟送达（原始时间："));
    assert!(bodies[1].ends_with("\n待补发消息 1"));

    let superseded_delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'parallel', 'github', '消息测试', 'text', '业务消息', 4, 'running', 2, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-superseded-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入已由 QQ 送达的 delivery 失败")
    .last_insert_id() as i64;
    let mut superseded_wechat_target_id = 0;
    for (provider, status) in [("qq", "delivered"), ("wechat_ilink", "pending")] {
        let leg_id = sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
              dispatch_state, target_count, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'parallel', ?, 'queued', 1, ?, ?)",
        )
        .bind(superseded_delivery_id)
        .bind(owner)
        .bind(provider)
        .bind(if provider == "qq" {
            qq_account
        } else {
            account
        })
        .bind(if provider == "qq" {
            "succeeded"
        } else {
            "pending"
        })
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入已由 QQ 送达的 leg 失败")
        .last_insert_id() as i64;
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
              target_hash, target_label, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'recipient', ?, '接收人', ?, ?, ?)",
        )
        .bind(superseded_delivery_id)
        .bind(leg_id)
        .bind(recipient)
        .bind((provider == "wechat_ilink").then_some(binding))
        .bind(format!("superseded-hash-{suffix}-{provider}"))
        .bind(status)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入已由 QQ 送达的 target 失败")
        .last_insert_id() as i64;
        if provider == "wechat_ilink" {
            superseded_wechat_target_id = target_id;
        }
    }
    let superseded = store
        .stage_context_expired(superseded_wechat_target_id, "业务消息", Utc::now())
        .await
        .expect("检查其他 provider 送达失败");
    assert_eq!(superseded, PendingStageResult::SupersededByProvider);
    let superseded_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(superseded_wechat_target_id)
    .fetch_one(&pool)
    .await
    .expect("统计被其他 provider 取代的待补发失败");
    assert_eq!(superseded_count, 0);
}

#[tokio::test]
async fn manual_retry_copies_only_failed_targets_and_is_idempotent() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = seed_provider_account(&pool, owner, "qq", &format!("账号-{suffix}"), now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, delivered_targets, failed_targets, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', '消息测试', 'text', '业务消息', 4, 'partial', 2, 1, 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-retry-source-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入重试来源失败")
    .last_insert_id() as i64;
    let source_leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, delivered_targets, failed_targets, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'failed', 'queued', 2, 1, 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入重试来源 leg 失败")
    .last_insert_id() as i64;
    let mut target_ids = Vec::new();
    for (index, status) in ["delivered", "failed"].iter().enumerate() {
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
              created_at, updated_at) \
             VALUES (?, ?, 'recipient', ?, '接收人', ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(source_leg_id)
        .bind(format!("retry-hash-{suffix}-{index}"))
        .bind(status)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入重试来源 target 失败")
        .last_insert_id() as i64;
        target_ids.push(target_id);
    }

    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let state = make_app_state(&pool, "unused-key").await;
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let uri = format!("/api/deliveries/{delivery_id}/retry");
    let key = format!("notice-retry-{suffix}");
    let request = |key: String| {
        actix_web::test::TestRequest::post()
            .uri(&uri)
            .insert_header(("Cookie", format!("sid={token}")))
            .set_json(serde_json::json!({"retry_idempotency_key": key}))
    };
    let first = request(key.clone()).send_request(&app).await;
    assert_eq!(first.status(), actix_web::http::StatusCode::CREATED);
    let first_body: serde_json::Value = actix_web::test::read_body_json(first).await;
    let retry_id = first_body["id"].as_i64().expect("缺少重试 delivery ID");
    assert_eq!(first_body["idempotent"], serde_json::json!(false));
    let second = request(key).send_request(&app).await;
    assert_eq!(second.status(), actix_web::http::StatusCode::OK);
    let second_body: serde_json::Value = actix_web::test::read_body_json(second).await;
    assert_eq!(second_body["id"], serde_json::json!(retry_id));
    assert_eq!(second_body["idempotent"], serde_json::json!(true));

    let retry_rows: (i32, i32) =
        sqlx::query_as("SELECT total_targets, delivered_targets FROM deliveries WHERE id = ?")
            .bind(retry_id)
            .fetch_one(&pool)
            .await
            .expect("查询重试 delivery 失败");
    assert_eq!(retry_rows, (1, 0));
    let retry_target: (i64, String) = sqlx::query_as(
        "SELECT delivery_leg_id, status FROM delivery_leg_targets WHERE delivery_id = ?",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试 target 失败");
    assert_eq!(retry_target.1, "pending");
    assert_ne!(retry_target.0, source_leg_id);
    let retry_dispatch: String =
        sqlx::query_scalar("SELECT dispatch_state FROM delivery_legs WHERE id = ?")
            .bind(retry_target.0)
            .fetch_one(&pool)
            .await
            .expect("查询重试 leg 派发状态失败");
    assert_eq!(
        retry_dispatch, "queued",
        "重试创建后应立即入队，而非等待补派"
    );
    let retry_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM delivery_leg_targets WHERE delivery_id = ?")
            .bind(retry_id)
            .fetch_one(&pool)
            .await
            .expect("统计重试 target 失败");
    assert_eq!(retry_count, 1);
}

#[actix_web::test]
async fn manual_retry_keeps_target_hash_and_worker_delivers_enqueued_job() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock = MockQq::start();
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置 QQ mock 账号失败");
    let recipient = insert_recipient(&pool, owner, &format!("重试接收人-{suffix}"), now).await;
    let openid = format!("retry-openid-{suffix}");
    let binding_id = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&openid, Some(&key)))
    .bind(hash_token(&openid))
    .bind(binding_id)
    .execute(&pool)
    .await
    .expect("更新 QQ 绑定身份失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", qq_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-retry"),
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-retry-worker-{suffix}"),
        now,
    )
    .await;
    let (
        source_leg_id,
        source_target_id,
        source_hash,
        source_platform_target,
        source_logical_target,
        source_binding_id,
    ): (i64, i64, String, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT l.id, t.id, t.target_hash, t.platform_target, t.channel_target_id, \
         t.recipient_binding_id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询来源 target 失败");
    assert_eq!(source_hash, hash_token(&openid));
    assert!(source_platform_target.is_some());
    assert!(source_logical_target.is_some());
    assert_eq!(source_binding_id, Some(binding_id));

    mock.fail(&format!("user:{openid}"));
    let source_job = DeliveryLegJob::new(
        delivery_id,
        source_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![source_target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造来源 leg 任务失败");
    // 前两次可能在读取上下文时失败，数据库的 leg 尝试次数为零也必须按队列末次收尾。
    qbotmessager::worker::push_delivery_leg(
        source_job,
        apalis::prelude::Data(state.clone()),
        apalis::prelude::Attempt::new_with_value(qbotmessager::services::queue::JOB_RETRIES + 1),
    )
    .await
    .expect("执行来源 leg 失败");
    let source_target_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_leg_targets WHERE id = ?")
            .bind(source_target_id)
            .fetch_one(&pool)
            .await
            .expect("查询来源 target 状态失败");
    assert_eq!(source_target_status, "failed");
    let source_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询来源 delivery 状态失败");
    assert_eq!(source_status, "failed");

    mock.clear_failures();
    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let reply = actix_web::test::TestRequest::post()
        .uri(&format!("/api/deliveries/{delivery_id}/retry"))
        .insert_header(("Cookie", format!("sid={token}")))
        .set_json(serde_json::json!({
            "retry_idempotency_key": format!("retry-worker-{suffix}")
        }))
        .send_request(&app)
        .await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CREATED);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    let retry_id = body["id"].as_i64().expect("缺少重试 delivery ID");

    let (retry_leg_id, provider, retry_account, leg_role, dispatch_state): (
        i64,
        String,
        Option<i64>,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT id, provider, delivery_account_id, leg_role, dispatch_state \
         FROM delivery_legs WHERE delivery_id = ?",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试 leg 失败");
    assert_eq!(provider, "qq");
    assert_eq!(retry_account, Some(qq_account));
    assert_eq!(leg_role, "primary");
    assert_eq!(dispatch_state, "queued");
    let (
        retry_target_id,
        retry_target_status,
        retry_hash,
        retry_platform_target,
        retry_recipient,
        retry_binding,
        retry_logical,
    ): RetryTargetRow = sqlx::query_as(
        "SELECT id, status, target_hash, platform_target, recipient_id, \
         recipient_binding_id, channel_target_id FROM delivery_leg_targets WHERE delivery_id = ?",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试 target 失败");
    assert_eq!(retry_target_status, "pending");
    assert_eq!(
        retry_hash, source_hash,
        "重试 target 必须复制源 target 的平台哈希"
    );
    assert_eq!(retry_platform_target, source_platform_target);
    assert_eq!(retry_recipient, Some(recipient));
    assert_eq!(retry_binding, Some(binding_id));
    assert_eq!(retry_logical, source_logical_target);
    assert_ne!(retry_leg_id, source_leg_id);

    let job_key = qbotmessager::services::queue::leg_dedupe_key(retry_id, retry_leg_id);
    let job_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT job FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(&job_key)
            .fetch_one(&pool)
            .await
            .expect("查询重试队列任务失败");
    let retry_job: DeliveryLegJob =
        serde_json::from_slice(&job_bytes).expect("队列任务必须是 DeliveryLegJob");
    assert_eq!(retry_job.delivery_id, retry_id);
    assert_eq!(retry_job.leg_id, retry_leg_id);
    assert_eq!(retry_job.provider, Provider::Qq);
    assert_eq!(retry_job.delivery_account_id, qq_account);
    assert_eq!(retry_job.target_ids, vec![retry_target_id]);
    assert_eq!(retry_job.content.text(), "业务消息");

    let calls_before = mock.calls().len();
    let outcome = execute_leg(&state, &retry_job, true)
        .await
        .expect("执行重试 leg 失败");
    assert_eq!(
        (
            outcome.total,
            outcome.delivered,
            outcome.pending,
            outcome.failed
        ),
        (1, 1, 0, 0)
    );
    let (retry_delivery_status, delivered_targets, failed_targets): (String, i32, i32) =
        sqlx::query_as(
            "SELECT status, delivered_targets, failed_targets FROM deliveries WHERE id = ?",
        )
        .bind(retry_id)
        .fetch_one(&pool)
        .await
        .expect("查询重试 delivery 状态失败");
    assert_eq!(retry_delivery_status, "delivered");
    assert_eq!((delivered_targets, failed_targets), (1, 0));
    let (final_status, final_error_code): (String, Option<String>) =
        sqlx::query_as("SELECT status, error_code FROM delivery_leg_targets WHERE id = ?")
            .bind(retry_target_id)
            .fetch_one(&pool)
            .await
            .expect("查询重试 target 终态失败");
    assert_eq!(final_status, "delivered");
    assert_eq!(final_error_code, None, "重试成功后不应残留 binding_changed");
    let calls = mock.calls();
    assert!(calls.len() > calls_before);
    assert_eq!(
        calls.last().map(|call| call.target.as_str()),
        Some(format!("user:{openid}").as_str())
    );
    sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
        .bind(&job_key)
        .execute(&pool)
        .await
        .expect("清理重试队列任务失败");
}

#[actix_web::test]
async fn manual_retry_skips_failover_group_already_delivered_by_fallback() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock = MockQq::start();
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置 QQ mock 账号失败");
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient_a = insert_recipient(&pool, owner, &format!("转投送达 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("无备用 B-{suffix}"), now).await;
    let openid_a = format!("failover-retry-openid-a-{suffix}");
    let openid_b = format!("failover-retry-openid-b-{suffix}");
    let qq_binding_a = insert_binding(
        &pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-qq-a"),
        now,
    )
    .await;
    let qq_binding_b = insert_binding(
        &pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-qq-b"),
        now,
    )
    .await;
    for (binding_id, openid) in [(qq_binding_a, &openid_a), (qq_binding_b, &openid_b)] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(binding_id)
        .execute(&pool)
        .await
        .expect("更新 QQ 绑定身份失败");
    }
    let wechat_binding_a = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&format!("wx-openid-a-{suffix}"), Some(&key)))
    .bind(hash_token(&format!("wx-openid-a-{suffix}")))
    .bind(wechat_binding_a)
    .execute(&pool)
    .await
    .expect("更新微信绑定身份失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-failover-retry"),
            now,
        },
    )
    .await;
    queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建 B 通道目标失败");
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-failover-retry-{suffix}"),
        now,
    )
    .await;
    let primary_leg_id: i64 = sqlx::query_scalar(
        "SELECT id FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'primary'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    let mut primary_target_a = None;
    let mut primary_target_b = None;
    let targets: Vec<PrimaryTargetRow> = sqlx::query_as(
        "SELECT id, recipient_id, channel_target_id, target_hash, platform_target \
         FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询主 leg targets 失败");
    for (target_id, recipient, logical_target, target_hash, platform_target) in targets {
        if recipient == Some(recipient_a) {
            primary_target_a = Some((target_id, logical_target, target_hash, platform_target));
        } else if recipient == Some(recipient_b) {
            primary_target_b = Some((target_id, logical_target, target_hash, platform_target));
        }
    }
    let (primary_target_a_id, logical_a, _, _) = primary_target_a.expect("缺少 A 主 target");
    let (primary_target_b_id, logical_b, hash_b, platform_target_b) =
        primary_target_b.expect("缺少 B 主 target");
    assert!(logical_a.is_some());
    assert!(logical_b.is_some());

    mock.fail(&format!("user:{openid_a}"));
    mock.fail(&format!("user:{openid_b}"));
    let primary_job = DeliveryLegJob::new(
        delivery_id,
        primary_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![primary_target_a_id, primary_target_b_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    execute_leg(&state, &primary_job, true)
        .await
        .expect("执行主 leg 失败");
    let primary_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_legs WHERE id = ?")
            .bind(primary_leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询主 leg 状态失败");
    assert_eq!(primary_status, "failed");
    let primary_target_statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询主 target 状态失败");
    assert_eq!(primary_target_statuses, vec!["failed", "failed"]);

    let (fallback_leg_id, fallback_status): (i64, String) = sqlx::query_as(
        "SELECT id, status FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 leg 失败");
    assert_eq!(fallback_status, "pending");
    let fallback_target: (Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT recipient_id, recipient_binding_id, status FROM delivery_leg_targets \
         WHERE delivery_leg_id = ?",
    )
    .bind(fallback_leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 target 失败");
    assert_eq!(
        fallback_target,
        (
            Some(recipient_a),
            Some(wechat_binding_a),
            "pending".to_string()
        )
    );
    let fallback_job_key =
        qbotmessager::services::queue::leg_dedupe_key(delivery_id, fallback_leg_id);
    // 模拟微信备用 leg 成功：A 的逻辑组已达到 Delivered，B 仍为 Failed。
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'delivered', sent_at = ?, completed_at = ? \
         WHERE delivery_leg_id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(fallback_leg_id)
    .execute(&pool)
    .await
    .expect("更新备用 target 成功失败");
    sqlx::query(
        "UPDATE delivery_legs SET status = 'succeeded', delivered_targets = 1 WHERE id = ?",
    )
    .bind(fallback_leg_id)
    .execute(&pool)
    .await
    .expect("更新备用 leg 成功失败");
    sqlx::query(
        "UPDATE deliveries SET status = 'partial', total_targets = 2, delivered_targets = 1, \
         failed_targets = 1 WHERE id = ?",
    )
    .bind(delivery_id)
    .execute(&pool)
    .await
    .expect("更新来源 delivery 汇总失败");

    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let retry_key = format!("retry-failover-{suffix}");
    let send_retry = || {
        actix_web::test::TestRequest::post()
            .uri(&format!("/api/deliveries/{delivery_id}/retry"))
            .insert_header(("Cookie", format!("sid={token}")))
            .set_json(serde_json::json!({"retry_idempotency_key": retry_key}))
    };
    let reply = send_retry().send_request(&app).await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CREATED);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    let retry_id = body["id"].as_i64().expect("缺少重试 delivery ID");
    let repeated = send_retry().send_request(&app).await;
    assert_eq!(repeated.status(), actix_web::http::StatusCode::OK);
    let repeated_body: serde_json::Value = actix_web::test::read_body_json(repeated).await;
    assert_eq!(repeated_body["id"], serde_json::json!(retry_id));
    assert_eq!(repeated_body["idempotent"], serde_json::json!(true));

    let retry_targets: Vec<RetryTargetsRow> = sqlx::query_as(
        "SELECT t.id, l.id, l.provider, t.target_hash, t.platform_target, t.recipient_id, \
         t.recipient_binding_id, t.channel_target_id FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id WHERE t.delivery_id = ?",
    )
    .bind(retry_id)
    .fetch_all(&pool)
    .await
    .expect("查询重试 target 失败");
    assert_eq!(retry_targets.len(), 1, "已由备用侧送达的 A 不应被重试");
    let (
        retry_target_id,
        retry_leg_id,
        retry_provider,
        retry_hash,
        retry_platform_target,
        retry_recipient,
        retry_binding,
        retry_logical,
    ) = &retry_targets[0];
    assert_eq!(retry_provider, "qq");
    assert_eq!(*retry_hash, hash_b, "重试 B 必须复制源 target 的平台哈希");
    assert_eq!(retry_platform_target, &platform_target_b);
    assert_eq!(*retry_recipient, Some(recipient_b));
    assert_eq!(*retry_binding, Some(qq_binding_b));
    assert_eq!(retry_logical, &logical_b);
    let (retry_account, dispatch_state): (Option<i64>, String) = sqlx::query_as(
        "SELECT delivery_account_id, dispatch_state FROM delivery_legs WHERE id = ?",
    )
    .bind(retry_leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试 leg 失败");
    assert_eq!(retry_account, Some(qq_account));
    assert_eq!(dispatch_state, "queued");

    let retry_job_key = qbotmessager::services::queue::leg_dedupe_key(retry_id, *retry_leg_id);
    let job_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT job FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(&retry_job_key)
            .fetch_one(&pool)
            .await
            .expect("查询重试队列任务失败");
    let retry_job: DeliveryLegJob =
        serde_json::from_slice(&job_bytes).expect("队列任务必须是 DeliveryLegJob");
    assert_eq!(retry_job.delivery_id, retry_id);
    assert_eq!(retry_job.target_ids, vec![*retry_target_id]);

    mock.clear_failures();
    let outcome = execute_leg(&state, &retry_job, true)
        .await
        .expect("执行重试 leg 失败");
    assert_eq!(
        (outcome.total, outcome.delivered, outcome.failed),
        (1, 1, 0)
    );
    let retry_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(retry_id)
        .fetch_one(&pool)
        .await
        .expect("查询重试 delivery 状态失败");
    assert_eq!(retry_status, "delivered");
    for key in [&retry_job_key, &fallback_job_key] {
        sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(key)
            .execute(&pool)
            .await
            .expect("清理队列任务失败");
    }
}

#[actix_web::test]
async fn manual_retry_failover_both_failed_retries_primary_only() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([9u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock = MockQq::start();
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置 QQ mock 账号失败");
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient_a = insert_recipient(&pool, owner, &format!("转投送达 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("无备用 B-{suffix}"), now).await;
    let openid_a = format!("failover-retry-openid-a-{suffix}");
    let openid_b = format!("failover-retry-openid-b-{suffix}");
    let qq_binding_a = insert_binding(
        &pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-qq-a"),
        now,
    )
    .await;
    let qq_binding_b = insert_binding(
        &pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-qq-b"),
        now,
    )
    .await;
    for (binding_id, openid) in [(qq_binding_a, &openid_a), (qq_binding_b, &openid_b)] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(binding_id)
        .execute(&pool)
        .await
        .expect("更新 QQ 绑定身份失败");
    }
    let wechat_binding_a = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&format!("wx-openid-a-{suffix}"), Some(&key)))
    .bind(hash_token(&format!("wx-openid-a-{suffix}")))
    .bind(wechat_binding_a)
    .execute(&pool)
    .await
    .expect("更新微信绑定身份失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-failover-retry"),
            now,
        },
    )
    .await;
    queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建 B 通道目标失败");
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-failover-retry-{suffix}"),
        now,
    )
    .await;
    let primary_leg_id: i64 = sqlx::query_scalar(
        "SELECT id FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'primary'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    let mut primary_target_a = None;
    let mut primary_target_b = None;
    let targets: Vec<PrimaryTargetRow> = sqlx::query_as(
        "SELECT id, recipient_id, channel_target_id, target_hash, platform_target \
         FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询主 leg targets 失败");
    for (target_id, recipient, logical_target, target_hash, platform_target) in targets {
        if recipient == Some(recipient_a) {
            primary_target_a = Some((target_id, logical_target, target_hash, platform_target));
        } else if recipient == Some(recipient_b) {
            primary_target_b = Some((target_id, logical_target, target_hash, platform_target));
        }
    }
    let (primary_target_a_id, logical_a, hash_a, platform_target_a) =
        primary_target_a.expect("缺少 A 主 target");
    let (primary_target_b_id, logical_b, hash_b, platform_target_b) =
        primary_target_b.expect("缺少 B 主 target");
    assert!(logical_a.is_some());
    assert!(logical_b.is_some());

    mock.fail(&format!("user:{openid_a}"));
    mock.fail(&format!("user:{openid_b}"));
    let primary_job = DeliveryLegJob::new(
        delivery_id,
        primary_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![primary_target_a_id, primary_target_b_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    execute_leg(&state, &primary_job, true)
        .await
        .expect("执行主 leg 失败");
    let primary_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_legs WHERE id = ?")
            .bind(primary_leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询主 leg 状态失败");
    assert_eq!(primary_status, "failed");
    let primary_target_statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询主 target 状态失败");
    assert_eq!(primary_target_statuses, vec!["failed", "failed"]);

    let (fallback_leg_id, fallback_status): (i64, String) = sqlx::query_as(
        "SELECT id, status FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 leg 失败");
    assert_eq!(fallback_status, "pending");
    let fallback_target: (Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT recipient_id, recipient_binding_id, status FROM delivery_leg_targets \
         WHERE delivery_leg_id = ?",
    )
    .bind(fallback_leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 target 失败");
    assert_eq!(
        fallback_target,
        (
            Some(recipient_a),
            Some(wechat_binding_a),
            "pending".to_string()
        )
    );
    let fallback_job_key =
        qbotmessager::services::queue::leg_dedupe_key(delivery_id, fallback_leg_id);
    // 模拟微信备用 leg 也失败：主备两侧均为 Failed，重试只能走主 leg。
    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'failed', error_code = 'mock_failed', \
         error_message = 'mock failed', completed_at = ? WHERE delivery_leg_id = ?",
    )
    .bind(now)
    .bind(fallback_leg_id)
    .execute(&pool)
    .await
    .expect("更新备用 target 失败状态失败");
    sqlx::query("UPDATE delivery_legs SET status = 'failed', failed_targets = 1 WHERE id = ?")
        .bind(fallback_leg_id)
        .execute(&pool)
        .await
        .expect("更新备用 leg 失败状态失败");
    sqlx::query(
        "UPDATE deliveries SET status = 'failed', total_targets = 2, delivered_targets = 0, \
         failed_targets = 2 WHERE id = ?",
    )
    .bind(delivery_id)
    .execute(&pool)
    .await
    .expect("更新来源 delivery 汇总失败");

    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let retry_key = format!("retry-failover-{suffix}");
    let send_retry = || {
        actix_web::test::TestRequest::post()
            .uri(&format!("/api/deliveries/{delivery_id}/retry"))
            .insert_header(("Cookie", format!("sid={token}")))
            .set_json(serde_json::json!({"retry_idempotency_key": retry_key}))
    };
    let reply = send_retry().send_request(&app).await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CREATED);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    let retry_id = body["id"].as_i64().expect("缺少重试 delivery ID");
    let repeated = send_retry().send_request(&app).await;
    assert_eq!(repeated.status(), actix_web::http::StatusCode::OK);
    let repeated_body: serde_json::Value = actix_web::test::read_body_json(repeated).await;
    assert_eq!(repeated_body["id"], serde_json::json!(retry_id));
    assert_eq!(repeated_body["idempotent"], serde_json::json!(true));

    let (retry_total_targets, retry_status): (i32, String) =
        sqlx::query_as("SELECT total_targets, status FROM deliveries WHERE id = ?")
            .bind(retry_id)
            .fetch_one(&pool)
            .await
            .expect("查询重试 delivery 汇总失败");
    assert_eq!(retry_total_targets, 2, "total_targets 应按逻辑接收人计数");
    assert_eq!(retry_status, "pending");
    let retry_legs: Vec<(i64, String, String, i32, String)> = sqlx::query_as(
        "SELECT id, provider, leg_role, target_count, dispatch_state \
         FROM delivery_legs WHERE delivery_id = ? ORDER BY id",
    )
    .bind(retry_id)
    .fetch_all(&pool)
    .await
    .expect("查询重试 legs 失败");
    assert_eq!(retry_legs.len(), 1, "主备都失败的重试只应创建主 leg");
    let (retry_leg_id, retry_provider, retry_role, retry_target_count, dispatch_state) =
        &retry_legs[0];
    assert_eq!(retry_provider, "qq");
    assert_eq!(retry_role, "primary");
    assert_eq!(*retry_target_count, 2);
    assert_eq!(dispatch_state, "queued");

    let retry_targets: Vec<RetryTargetsRow> = sqlx::query_as(
        "SELECT t.id, l.id, l.provider, t.target_hash, t.platform_target, t.recipient_id, \
         t.recipient_binding_id, t.channel_target_id FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id WHERE t.delivery_id = ? ORDER BY t.id",
    )
    .bind(retry_id)
    .fetch_all(&pool)
    .await
    .expect("查询重试 target 失败");
    assert_eq!(retry_targets.len(), 2);
    let mut retry_recipients = Vec::new();
    for (
        retry_target_id,
        retry_target_leg_id,
        retry_target_provider,
        retry_hash,
        retry_platform_target,
        retry_recipient,
        retry_binding,
        retry_logical,
    ) in &retry_targets
    {
        assert_eq!(retry_target_leg_id, retry_leg_id);
        assert_eq!(retry_target_provider, "qq");
        retry_recipients.push(*retry_recipient);
        if *retry_recipient == Some(recipient_a) {
            assert_eq!(retry_hash, &hash_a);
            assert_eq!(retry_platform_target, &platform_target_a);
            assert_eq!(*retry_binding, Some(qq_binding_a));
            assert_eq!(retry_logical, &logical_a);
        } else {
            assert_eq!(*retry_recipient, Some(recipient_b));
            assert_eq!(retry_hash, &hash_b);
            assert_eq!(retry_platform_target, &platform_target_b);
            assert_eq!(*retry_binding, Some(qq_binding_b));
            assert_eq!(retry_logical, &logical_b);
        }
        let _ = retry_target_id;
    }
    retry_recipients.sort();
    assert_eq!(retry_recipients, vec![Some(recipient_a), Some(recipient_b)]);

    let retry_job_key = qbotmessager::services::queue::leg_dedupe_key(retry_id, *retry_leg_id);
    let job_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT job FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(&retry_job_key)
            .fetch_one(&pool)
            .await
            .expect("查询重试队列任务失败");
    let retry_job: DeliveryLegJob =
        serde_json::from_slice(&job_bytes).expect("队列任务必须是 DeliveryLegJob");
    assert_eq!(retry_job.delivery_id, retry_id);
    let mut job_targets = retry_job.target_ids.clone();
    job_targets.sort_unstable();
    assert_eq!(job_targets.len(), 2);
    let queued_legs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_legs WHERE delivery_id = ? AND dispatch_state = 'queued'",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("统计已入队重试 leg 失败");
    assert_eq!(queued_legs, 1);

    // 主 leg 重试再次失败后，由备份快照生成备用 leg，而不是重试时一并派发。
    let outcome = execute_leg(&state, &retry_job, true)
        .await
        .expect("执行重试主 leg 失败");
    assert_eq!(
        (outcome.total, outcome.delivered, outcome.failed),
        (2, 0, 1)
    );
    let (retry_fallback_leg_id, retry_fallback_provider, retry_fallback_status): (
        i64,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT id, provider, status FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试备用 leg 失败");
    assert_eq!(retry_fallback_provider, "wechat_ilink");
    assert_eq!(retry_fallback_status, "pending");
    let retry_fallback_target: (Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT recipient_id, recipient_binding_id, status FROM delivery_leg_targets \
         WHERE delivery_leg_id = ?",
    )
    .bind(retry_fallback_leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试备用 target 失败");
    assert_eq!(
        retry_fallback_target,
        (
            Some(recipient_a),
            Some(wechat_binding_a),
            "pending".to_string()
        )
    );
    let retry_fallback_job_key =
        qbotmessager::services::queue::leg_dedupe_key(retry_id, retry_fallback_leg_id);
    let retry_fallback_job: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&retry_fallback_job_key)
    .fetch_one(&pool)
    .await
    .expect("查询重试备用队列任务失败");
    assert_eq!(retry_fallback_job, 1);
    for key in [&retry_job_key, &retry_fallback_job_key, &fallback_job_key] {
        sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(key)
            .execute(&pool)
            .await
            .expect("清理队列任务失败");
    }
}

#[tokio::test]
async fn manual_retry_error_branches_are_conflicts_without_new_delivery() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let state = make_app_state(&pool, &format!("key-{suffix}")).await;
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;

    let post_retry = |delivery_id: i64, key: String| {
        actix_web::test::TestRequest::post()
            .uri(&format!("/api/deliveries/{delivery_id}/retry"))
            .insert_header(("Cookie", format!("sid={token}")))
            .set_json(serde_json::json!({"retry_idempotency_key": key}))
    };

    // 分支一：状态为 partial 但没有失败或过期 target。
    let no_failed_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, content_text, \
          content_len, status, total_targets, delivered_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', '测试', 'text', '正文', 2, 'partial', 1, 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retry-no-failed-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入无失败 target 来源失败")
    .last_insert_id() as i64;
    let no_failed_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, delivered_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'succeeded', 'queued', 1, 1, ?, ?, ?)",
    )
    .bind(no_failed_delivery)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入无失败 target leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'delivered', ?, ?)",
    )
    .bind(no_failed_delivery)
    .bind(no_failed_leg)
    .bind(format!("retry-none-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入无失败 target 失败");
    let reply = post_retry(no_failed_delivery, format!("retry-no-failed-{suffix}"))
        .send_request(&app)
        .await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CONFLICT);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("没有失败或过期的 target 可重试")),
        "无失败 target 文案不符：{body}"
    );

    // 分支二：来源正文已清理。
    let cleared_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, content_text, \
          content_len, status, total_targets, failed_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', '测试', 'text', NULL, 2, 'failed', 1, 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retry-cleared-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入正文已清理来源失败")
    .last_insert_id() as i64;
    let cleared_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, failed_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'failed', 'queued', 1, 1, ?, ?, ?)",
    )
    .bind(cleared_delivery)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入正文已清理 leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'failed', ?, ?, ?)",
    )
    .bind(cleared_delivery)
    .bind(cleared_leg)
    .bind(format!("retry-cleared-target-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入正文已清理 target 失败");
    let reply = post_retry(cleared_delivery, format!("retry-cleared-{suffix}"))
        .send_request(&app)
        .await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CONFLICT);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("来源正文已清理")),
        "正文已清理文案不符：{body}"
    );
    let cleared_retry_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE retry_of_delivery_id = ?",
    )
    .bind(cleared_delivery)
    .fetch_one(&pool)
    .await
    .expect("统计正文已清理重试结果失败");
    assert_eq!(cleared_retry_count, 0);

    // 分支三：来源 leg 的投递账号已删除（delivery_account_id 置空）。
    let deleted_account_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, content_text, \
          content_len, status, total_targets, failed_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', '测试', 'text', '正文', 2, 'failed', 1, 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retry-account-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入账号已删除来源失败")
    .last_insert_id() as i64;
    let deleted_account_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, failed_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'qq', NULL, 'primary', 'failed', 'queued', 1, 1, ?, ?, ?)",
    )
    .bind(deleted_account_delivery)
    .bind(owner)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入账号已删除 leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'failed', ?, ?, ?)",
    )
    .bind(deleted_account_delivery)
    .bind(deleted_account_leg)
    .bind(format!("retry-account-target-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入账号已删除 target 失败");
    let reply = post_retry(deleted_account_delivery, format!("retry-account-{suffix}"))
        .send_request(&app)
        .await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CONFLICT);
    let body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("来源账号已删除")),
        "来源账号已删除文案不符：{body}"
    );
    let deleted_account_retry_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE retry_of_delivery_id = ?",
    )
    .bind(deleted_account_delivery)
    .fetch_one(&pool)
    .await
    .expect("统计账号已删除重试结果失败");
    assert_eq!(deleted_account_retry_count, 0);
}

#[tokio::test]
async fn dispatch_recovery_uses_stable_leg_key_once() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    sqlx::query(
        "UPDATE delivery_legs SET dispatch_state = 'queued' \
         WHERE dispatch_state IN ('ready', 'failed')",
    )
    .execute(&pool)
    .await
    .expect("隔离补派夹具失败");
    let owner = insert_user(&pool, &suffix, now).await;
    let account = seed_provider_account(&pool, owner, "qq", &suffix, now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '消息测试', 'text', '补派消息', 4, 'pending', 1, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-dispatch-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'ready', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("dispatch-hash-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 target 失败");
    let state = make_app_state(&pool, "unused-key").await;
    sqlx::query("UPDATE push_topology SET shards = 1 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("设置补派分片拓扑失败");

    let first = queue_ops::redispatch_ready_legs(&state, 10)
        .await
        .expect("首次补派失败");
    assert_eq!(
        first,
        queue_ops::RecoveryReport {
            dispatched: 1,
            skipped: 0,
            failed: 0,
        }
    );
    sqlx::query("UPDATE delivery_legs SET dispatch_state = 'ready' WHERE id = ?")
        .bind(leg_id)
        .execute(&pool)
        .await
        .expect("重置补派状态失败");
    let again = queue_ops::redispatch_ready_legs(&state, 10)
        .await
        .expect("重复补派失败");
    assert_eq!(
        again,
        queue_ops::RecoveryReport {
            dispatched: 1,
            skipped: 0,
            failed: 0,
        }
    );
    let key = qbotmessager::services::queue::leg_dedupe_key(delivery_id, leg_id);
    let job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE idempotency_key = ?")
        .bind(&key)
        .fetch_one(&pool)
        .await
        .expect("统计补派任务失败");
    assert_eq!(job_count, 1);
    let dispatch_state: String =
        sqlx::query_scalar("SELECT dispatch_state FROM delivery_legs WHERE id = ?")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询补派状态失败");
    assert_eq!(dispatch_state, "queued");
}

#[tokio::test]
async fn dispatch_recovery_rotates_skipped_and_failed_legs() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    sqlx::query(
        "UPDATE delivery_legs SET dispatch_state = 'queued' \
         WHERE dispatch_state IN ('ready', 'failed')",
    )
    .execute(&pool)
    .await
    .expect("隔离补派夹具失败");
    let owner = insert_user(&pool, &suffix, now).await;
    let account = seed_provider_account(&pool, owner, "qq", &suffix, now).await;
    let cases = [
        ("skip", Some(account), None::<&str>),
        ("fail", None, None),
        ("valid", Some(account), Some("pending")),
    ];
    let mut legs = Vec::new();
    for (label, delivery_account_id, target_status) in cases {
        let delivery_id = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
              content_text, content_len, status, total_targets, created_at, updated_at) \
             VALUES (?, ?, 'single', 'github', '消息测试', 'text', '补派消息', 4, 'pending', 1, ?, ?)",
        )
        .bind(owner)
        .bind(format!("msg-dispatch-{label}-{suffix}"))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入补派 delivery 失败")
        .last_insert_id() as i64;
        let leg_id = sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
              dispatch_state, target_count, created_at, updated_at) \
             VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'ready', 1, ?, ?)",
        )
        .bind(delivery_id)
        .bind(owner)
        .bind(delivery_account_id)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入补派 leg 失败")
        .last_insert_id() as i64;
        if let Some(target_status) = target_status {
            sqlx::query(
                "INSERT INTO delivery_leg_targets \
                 (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
                  created_at, updated_at) \
                 VALUES (?, ?, 'recipient', ?, '接收人', ?, ?, ?)",
            )
            .bind(delivery_id)
            .bind(leg_id)
            .bind(format!("dispatch-hash-{label}-{suffix}"))
            .bind(target_status)
            .bind(now)
            .bind(now)
            .execute(&pool)
            .await
            .expect("插入补派 target 失败");
        }
        legs.push((delivery_id, leg_id));
    }
    let state = make_app_state(&pool, "unused-key").await;
    sqlx::query("UPDATE push_topology SET shards = 1 WHERE id = 1")
        .execute(&pool)
        .await
        .expect("设置补派分片拓扑失败");

    let first = queue_ops::redispatch_ready_legs(&state, 1)
        .await
        .expect("跳过 leg 补派失败");
    assert_eq!(
        first,
        queue_ops::RecoveryReport {
            dispatched: 0,
            skipped: 1,
            failed: 0,
        }
    );
    let skipped_attempt: (i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT dispatch_attempts, last_dispatched_at FROM delivery_legs WHERE id = ?",
    )
    .bind(legs[0].1)
    .fetch_one(&pool)
    .await
    .expect("查询跳过 leg 派发状态失败");
    assert_eq!(skipped_attempt.0, 1);
    assert!(skipped_attempt.1.is_some());

    let second = queue_ops::redispatch_ready_legs(&state, 1)
        .await
        .expect("失败 leg 补派失败");
    assert_eq!(
        second,
        queue_ops::RecoveryReport {
            dispatched: 0,
            skipped: 0,
            failed: 1,
        }
    );
    let failed_leg: (String, i32) =
        sqlx::query_as("SELECT dispatch_state, dispatch_attempts FROM delivery_legs WHERE id = ?")
            .bind(legs[1].1)
            .fetch_one(&pool)
            .await
            .expect("查询失败 leg 派发状态失败");
    assert_eq!(failed_leg, ("failed".to_string(), 1));

    let third = queue_ops::redispatch_ready_legs(&state, 1)
        .await
        .expect("后续 leg 补派失败");
    assert_eq!(
        third,
        queue_ops::RecoveryReport {
            dispatched: 1,
            skipped: 0,
            failed: 0,
        }
    );
    let (delivery_id, leg_id) = legs[2];
    let dispatch_state: String =
        sqlx::query_scalar("SELECT dispatch_state FROM delivery_legs WHERE id = ?")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询后续 leg 派发状态失败");
    assert_eq!(dispatch_state, "queued");
    let key = qbotmessager::services::queue::leg_dedupe_key(delivery_id, leg_id);
    let job_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .expect("统计补派任务失败");
    assert_eq!(job_count, 1);

    sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
        .bind(&key)
        .execute(&pool)
        .await
        .expect("清理补派任务失败");
    for (delivery_id, _) in legs {
        sqlx::query("DELETE FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .execute(&pool)
            .await
            .expect("清理补派 delivery 失败");
    }
}

#[tokio::test]
async fn identity_account_recipient_and_binding_lifecycle() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([11u8; 32]);
    let owner = insert_user(&pool, &format!("{suffix}-owner"), now).await;
    let other = insert_user(&pool, &format!("{suffix}-other"), now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let other_user = queries::users::find_by_id(&pool, other)
        .await
        .expect("查询其他用户失败")
        .expect("其他用户不存在");
    let state = make_app_state(&pool, &key).await;
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let other_ctx = IdentityActor {
        user: &other_user,
        ip: None,
    };

    let appid = format!("identity-qq-{suffix}");
    let qq_account = identity::create_account(
        &state,
        ctx,
        NewAccount {
            name: &format!("身份账号-{suffix}"),
            provider: Some("qq"),
            enabled: true,
            qq_appid: Some(&appid),
            qq_app_secret: Some("identity-secret"),
            qq_host: Some("https://api.bot.qq.com"),
        },
    )
    .await
    .expect("创建 QQ 投递账号失败");
    assert_eq!(qq_account.qq_appid.as_deref(), Some(appid.as_str()));
    assert_eq!(qq_account.qq_app_secret_masked.as_deref(), Some("********"));
    let stored: String =
        sqlx::query_scalar("SELECT qq_app_secret FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(qq_account.account.id)
            .fetch_one(&pool)
            .await
            .expect("读取 QQ AppSecret 失败");
    assert!(stored.starts_with("enc1:"));
    assert_eq!(
        decrypt_secret(&stored, Some(&key)).expect("解密 AppSecret 失败"),
        "identity-secret"
    );

    let duplicate = identity::create_account(
        &state,
        ctx,
        NewAccount {
            name: &format!("重复账号-{suffix}"),
            provider: Some("qq"),
            enabled: true,
            qq_appid: Some(&appid),
            qq_app_secret: Some("other-secret"),
            qq_host: Some("https://api.bot.qq.com"),
        },
    )
    .await
    .expect_err("同一 AppID 应被拒绝");
    assert_eq!(duplicate.detail(), "该 AppID 已绑定到您的其他投递账号");

    let enabled_accounts = identity::enabled_qq_accounts_by_app_id(&pool, &appid)
        .await
        .expect("查询启用 QQ 账号失败");
    assert_eq!(enabled_accounts.len(), 1);
    assert_eq!(enabled_accounts[0].1.id, qq_account.account.id);

    let denied = identity::owned_account(&state, &other_user, qq_account.account.id)
        .await
        .expect_err("其他用户不应访问该账号");
    assert_eq!(denied.detail(), "投递账号不存在");
    let update_denied = identity::update_account(
        &state,
        other_ctx,
        qq_account.account.id,
        identity::AccountPatch {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .expect_err("其他用户不应修改该账号");
    assert_eq!(update_denied.detail(), "投递账号不存在");

    let recipient = identity::create_recipient(&state, ctx, &format!("身份接收人-{suffix}"), true)
        .await
        .expect("创建接收人失败");
    let recipient_id = recipient.recipient.id;
    let other_recipient =
        identity::create_recipient(&state, other_ctx, &format!("其他接收人-{suffix}"), true)
            .await
            .expect("创建其他接收人失败");
    let denied_recipient = identity::owned_recipient(&state, &other_user, recipient_id)
        .await
        .expect_err("其他用户不应访问该接收人");
    assert_eq!(denied_recipient.detail(), "接收人不存在");

    let wechat = identity::create_account(
        &state,
        ctx,
        NewAccount {
            name: &format!("微信身份账号-{suffix}"),
            provider: Some("wechat_ilink"),
            enabled: true,
            qq_appid: None,
            qq_app_secret: None,
            qq_host: None,
        },
    )
    .await
    .expect("创建微信投递账号失败");
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, login_state, \
          created_at, updated_at) \
         VALUES (?, ?, NULL, ?, 'active', ?, ?)",
    )
    .bind(wechat.account.id)
    .bind(format!("identity-bot-{suffix}"))
    .bind(encrypt_secret("identity-token", Some(&key)))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("写入微信账号凭据失败");

    let issued =
        identity::create_binding_session(&state, ctx, recipient_id, "wechat", wechat.account.id)
            .await
            .expect("创建微信绑定会话失败");
    assert_eq!(issued.provider, "wechat_ilink");
    assert_eq!(issued.code.chars().count(), 8);
    assert!(issued.url.is_none());
    let stored_hash: String =
        sqlx::query_scalar("SELECT code_hash FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session_id)
            .fetch_one(&pool)
            .await
            .expect("查询绑定码哈希失败");
    assert_eq!(stored_hash, hash_token(&issued.code));
    let session =
        identity::get_binding_session(&state, &owner_user, recipient_id, issued.session_id)
            .await
            .expect("读取绑定会话失败");
    assert_eq!(session.session.status, "pending");
    let cross_session =
        identity::get_binding_session(&state, &other_user, recipient_id, issued.session_id)
            .await
            .expect_err("其他用户不应读取绑定会话");
    assert_eq!(cross_session.detail(), "接收人不存在");

    let qq_code = qbotmessager::services::qq_bind::generate_code();
    let qq_session = queries::recipient_bind_sessions::insert(
        &pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &hash_token(&qq_code),
            created_by: owner,
            recipient_id,
            delivery_account_id: qq_account.account.id,
            provider: "qq",
            created_at: now,
            updated_at: now,
            expires_at: now + Duration::minutes(5),
        },
    )
    .await
    .expect("插入 QQ 绑定会话失败");
    let openid = format!("openid-{suffix}");
    let invalid_openid = consume_recipient_bind_code(
        &pool,
        qq_account.account.id,
        "qq",
        &qq_code,
        "bad/openid",
        Some(&key),
        now,
    )
    .await
    .expect("消费非法 QQ 平台身份失败");
    assert_eq!(
        invalid_openid,
        RecipientBindOutcome::Unavailable,
        "非法 QQ openid 在落库前应被拒绝"
    );
    let still_pending_after_invalid: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(qq_session)
            .fetch_one(&pool)
            .await
            .expect("查询非法身份后的绑定会话状态失败");
    assert_eq!(still_pending_after_invalid, "pending");

    let invalid_wechat = consume_recipient_bind_code(
        &pool,
        wechat.account.id,
        "wechat_ilink",
        &issued.code,
        "bad\nuser",
        Some(&key),
        now,
    )
    .await
    .expect("消费非法微信平台身份失败");
    assert_eq!(
        invalid_wechat,
        RecipientBindOutcome::Unavailable,
        "含控制字符的微信 UserId 在落库前应被拒绝"
    );
    let wrong_account = consume_recipient_bind_code(
        &pool,
        wechat.account.id,
        "qq",
        &qq_code,
        &openid,
        Some(&key),
        now,
    )
    .await
    .expect("跨账号消费绑定码失败");
    assert_eq!(wrong_account, RecipientBindOutcome::Unavailable);
    let still_pending: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(qq_session)
            .fetch_one(&pool)
            .await
            .expect("查询绑定会话状态失败");
    assert_eq!(still_pending, "pending");

    let padded_openid = format!("  {openid}  ");
    let bound = consume_recipient_bind_code(
        &pool,
        qq_account.account.id,
        "qq",
        &qq_code,
        &padded_openid,
        Some(&key),
        now,
    )
    .await
    .expect("消费 QQ 绑定码失败");
    let RecipientBindOutcome::Bound { binding_id } = bound else {
        panic!("首次消费应完成绑定");
    };
    let (cipher, hash): (String, String) = sqlx::query_as(
        "SELECT platform_user_id, platform_user_hash FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&pool)
    .await
    .expect("读取绑定记录失败");
    assert!(cipher.starts_with("enc1:"));
    assert_eq!(decrypt_secret(&cipher, Some(&key)).unwrap(), openid);
    assert_eq!(hash, hash_token(&openid));

    let idempotent = consume_recipient_bind_code(
        &pool,
        qq_account.account.id,
        "qq",
        &qq_code,
        &openid,
        Some(&key),
        now,
    )
    .await
    .expect("重复消费绑定码失败");
    assert_eq!(
        idempotent,
        RecipientBindOutcome::AlreadyBound { binding_id }
    );

    let conflict_recipient =
        identity::create_recipient(&state, ctx, &format!("冲突接收人-{suffix}"), true)
            .await
            .expect("创建冲突接收人失败");
    let conflict_code = qbotmessager::services::qq_bind::generate_code();
    let conflict_session = queries::recipient_bind_sessions::insert(
        &pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &hash_token(&conflict_code),
            created_by: owner,
            recipient_id: conflict_recipient.recipient.id,
            delivery_account_id: qq_account.account.id,
            provider: "qq",
            created_at: now,
            updated_at: now,
            expires_at: now + Duration::minutes(5),
        },
    )
    .await
    .expect("插入冲突绑定会话失败");
    let conflict = consume_recipient_bind_code(
        &pool,
        qq_account.account.id,
        "qq",
        &conflict_code,
        &openid,
        Some(&key),
        now,
    )
    .await
    .expect("消费冲突绑定码失败");
    assert_eq!(conflict, RecipientBindOutcome::Conflict);
    let conflict_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(conflict_session)
            .fetch_one(&pool)
            .await
            .expect("查询冲突会话状态失败");
    assert_eq!(conflict_status, "conflict");

    let owner_mismatch_code = qbotmessager::services::qq_bind::generate_code();
    let owner_mismatch_session = queries::recipient_bind_sessions::insert(
        &pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &hash_token(&owner_mismatch_code),
            created_by: other,
            recipient_id: other_recipient.recipient.id,
            delivery_account_id: qq_account.account.id,
            provider: "qq",
            created_at: now,
            updated_at: now,
            expires_at: now + Duration::minutes(5),
        },
    )
    .await
    .expect("插入跨所有者绑定会话失败");
    let owner_mismatch = consume_recipient_bind_code(
        &pool,
        qq_account.account.id,
        "qq",
        &owner_mismatch_code,
        &format!("other-openid-{suffix}"),
        Some(&key),
        now,
    )
    .await
    .expect("消费跨所有者绑定码失败");
    assert_eq!(owner_mismatch, RecipientBindOutcome::Unavailable);
    let owner_mismatch_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(owner_mismatch_session)
            .fetch_one(&pool)
            .await
            .expect("查询跨所有者会话状态失败");
    assert_eq!(owner_mismatch_status, "pending");
}

#[tokio::test]
async fn plugin_channel_counts_follow_channel_owner() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &format!("{suffix}-count-owner"), now).await;
    let other = insert_user(&pool, &format!("{suffix}-count-other"), now).await;
    for (index, hook_type, user_id) in [
        (0, "dingtalk", owner),
        (1, "dingtalk", owner),
        (2, "github", owner),
        (3, "dingtalk", other),
    ] {
        queries::channels::insert(
            &pool,
            &queries::channels::NewChannel {
                owner_user_id: user_id,
                hook_type,
                push_source: "通道计数测试",
                webhook_token_hash: &hash_token(&format!("count-token-{suffix}-{index}")),
                enabled: true,
                extra: None,
                mode: "single",
                primary_provider: None,
                wechat_pending_ttl_seconds: 3600,
                created_at: now,
            },
        )
        .await
        .expect("插入通道计数测试通道失败");
    }
    let counts = queries::plugins::channel_counts_for_owner(&pool, owner)
        .await
        .expect("查询 owner 通道计数失败");
    assert_eq!(counts.get("dingtalk"), Some(&2));
    assert_eq!(counts.get("github"), Some(&1));
    let other_counts = queries::plugins::channel_counts_for_owner(&pool, other)
        .await
        .expect("查询其他 owner 通道计数失败");
    assert_eq!(other_counts.get("dingtalk"), Some(&1));
    assert_eq!(other_counts.get("github"), None);
}

#[tokio::test]
async fn runner_blocks_channel_owner_mismatch() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &format!("{suffix}-runner-owner"), now).await;
    let intruder = insert_user(&pool, &format!("{suffix}-runner-intruder"), now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &suffix, now).await;
    let recipient =
        insert_recipient(&pool, owner, &format!("runner-recipient-{suffix}"), now).await;
    insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-runner"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", qq_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-runner"),
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, "unused-key").await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-owner-mismatch-{suffix}"),
        now,
    )
    .await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询 leg 与 target 失败");
    sqlx::query("UPDATE channels SET owner_user_id = ? WHERE id = ?")
        .bind(intruder)
        .bind(channel_id)
        .execute(&pool)
        .await
        .expect("模拟通道归属变更失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造 leg 任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行 leg 失败");
    assert_eq!(outcome.failed, 1);
    assert_eq!(outcome.delivered, 0);
    let target: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, error_code, error_message FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 target 结果失败");
    assert_eq!(
        target,
        (
            "failed".to_string(),
            Some("owner_mismatch".to_string()),
            Some("推送通道归属已变更".to_string())
        )
    );
}

#[tokio::test]
async fn account_deidentify_clears_identifiers_and_keeps_timeline() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("account-{suffix}"),
        now,
    )
    .await;
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, login_state, created_at, \
          updated_at) \
         VALUES (?, ?, 'enc1:owner-secret', 'enc1:bot-token-secret', 'active', ?, ?)",
    )
    .bind(account)
    .bind(format!("bot-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信账号凭据失败");
    let recipient = insert_recipient(&pool, owner, &format!("recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "wechat_ilink", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "wechat_ilink",
        &format!("deidentify-account-{suffix}"),
        &suffix,
        now,
    )
    .await;
    sqlx::query("UPDATE deliveries SET content_markdown = ? WHERE id = ?")
        .bind("保留的 Markdown 正文")
        .bind(seed.delivery_id)
        .execute(&pool)
        .await
        .expect("设置 delivery Markdown 失败");
    sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, delivery_account_id, qrcode, qrcode_url, status, ilink_bot_id, \
          ilink_user_id, bot_token, last_error_message, created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, 'https://example.invalid/qr', 'confirmed', ?, 'enc1:owner-secret', \
                 'enc1:bot-token-secret', 'old error with owner', ?, ?, ?)",
    )
    .bind(owner)
    .bind(account)
    .bind(format!("qrcode-{suffix}"))
    .bind(format!("bot-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now + Duration::minutes(5))
    .execute(&pool)
    .await
    .expect("插入登录会话失败");

    let mut tx = pool.begin().await.expect("开启事务失败");
    let report = deidentify_account_history(&mut tx, account, now)
        .await
        .expect("账号历史去标识化失败");
    assert_eq!(
        report,
        qbotmessager::services::delivery::deidentify::DeidentifyReport {
            targets: 1,
            pending: 1,
            login_sessions: 1,
        }
    );
    sqlx::query("DELETE FROM delivery_accounts WHERE id = ?")
        .bind(account)
        .execute(&mut *tx)
        .await
        .expect("删除投递账号失败");
    tx.commit().await.expect("提交去标识化事务失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM wechat_ilink_accounts WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );

    let delivery: (
        String,
        i32,
        NaiveDateTime,
        Option<NaiveDateTime>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status, delivered_targets, created_at, completed_at, content_text, \
                content_markdown FROM deliveries WHERE id = ?",
    )
    .bind(seed.delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取 delivery 时间线失败");
    assert_eq!(delivery.0, "delivered");
    assert_eq!(delivery.1, 1);
    assert_eq!(delivery.2, seed.created_at);
    assert_eq!(delivery.3, Some(seed.completed_at));
    assert_eq!(delivery.4.as_deref(), Some("保留的消息正文"));
    assert_eq!(delivery.5.as_deref(), Some("保留的 Markdown 正文"));

    let leg: (Option<i64>, String, NaiveDateTime, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT delivery_account_id, status, created_at, completed_at \
         FROM delivery_legs WHERE id = ?",
    )
    .bind(seed.leg_id)
    .fetch_one(&pool)
    .await
    .expect("读取 leg 时间线失败");
    assert_eq!(
        leg,
        (
            None,
            "succeeded".to_string(),
            seed.created_at,
            Some(seed.completed_at)
        )
    );

    let target: TargetTimelineRow = sqlx::query_as(
        "SELECT platform_target, recipient_binding_id, target_label, status, error_message, \
                sent_at, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 target 时间线失败");
    assert_eq!(target.0, None);
    assert_eq!(target.1, None);
    assert_eq!(target.2, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.3, "delivered");
    assert_eq!(target.4, None);
    assert_eq!(target.5, Some(seed.sent_at));
    assert_eq!(target.6, Some(seed.completed_at));
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].status, "delivered");
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);

    let pending: (
        String,
        String,
        Option<String>,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT content, status, cancel_reason, completed_at, original_created_at \
             FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(pending.0, "");
    assert_eq!(pending.1, "cancelled");
    assert_eq!(pending.2.as_deref(), Some("delivery_unavailable"));
    assert!(pending.3.is_some());
    assert_eq!(pending.4, seed.created_at);

    let login: AccountDeidentifyLoginRow = sqlx::query_as(
        "SELECT qrcode, qrcode_url, ilink_bot_id, ilink_user_id, bot_token, last_error_message \
         FROM wechat_login_sessions WHERE delivery_account_id IS NULL AND owner_user_id = ?",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .expect("读取登录会话失败");
    assert_eq!(login, (String::new(), None, None, None, None, None));
}

#[tokio::test]
async fn recipient_deidentify_clears_bindings_and_keeps_delivery_readable() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("qq-account-{suffix}"), now).await;
    sqlx::query(
        "INSERT INTO qq_accounts \
         (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (?, ?, 'enc1:qq-secret', 'https://api.bot.qq.com', ?, ?)",
    )
    .bind(account)
    .bind(format!("appid-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 QQ 账号凭据失败");
    let recipient = insert_recipient(&pool, owner, &format!("qq-recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "qq", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "qq",
        &format!("deidentify-recipient-{suffix}"),
        &suffix,
        now,
    )
    .await;
    let notice_id = insert_redaction_notice(
        &pool,
        owner,
        recipient,
        binding,
        seed.delivery_id,
        &suffix,
        now,
    )
    .await;

    let mut tx = pool.begin().await.expect("开启事务失败");
    let report = deidentify_recipient_history(&mut tx, recipient, now)
        .await
        .expect("接收人历史去标识化失败");
    assert_eq!(
        report,
        qbotmessager::services::delivery::deidentify::DeidentifyReport {
            targets: 1,
            pending: 1,
            login_sessions: 0,
        }
    );
    sqlx::query("DELETE FROM recipients WHERE id = ?")
        .bind(recipient)
        .execute(&mut *tx)
        .await
        .expect("删除接收人失败");
    tx.commit().await.expect("提交去标识化事务失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE recipient_id = ?",
            recipient,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        1,
        "删除接收人不应删除投递账号"
    );

    let target: DeidentifiedTargetRow = sqlx::query_as(
        "SELECT recipient_id, platform_target, recipient_binding_id, target_label, status, \
                sent_at, completed_at, target_hash FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 target 失败");
    assert_eq!(target.0, None);
    assert_eq!(target.1, None);
    assert_eq!(target.2, None);
    assert_eq!(target.3, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.4, "delivered");
    assert_eq!(target.5, Some(seed.sent_at));
    assert_eq!(target.6, Some(seed.completed_at));
    assert_eq!(target.7, format!("redacted-{}", seed.target_id));
    let delivery = queries::deliveries::find_by_id(&pool, seed.delivery_id)
        .await
        .expect("查询 delivery 失败")
        .expect("删除接收人后历史 delivery 仍应保留");
    assert_eq!(delivery.content_text.as_deref(), Some("保留的消息正文"));
    assert!(delivery.payload.is_some());
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);
    assert_eq!(
        timeline[0].target_hash,
        format!("redacted-{}", seed.target_id)
    );

    let pending: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(
        pending,
        (
            String::new(),
            "cancelled".to_string(),
            Some("binding_removed".to_string())
        )
    );
    let notice: (Option<String>, String, Option<String>, String) = sqlx::query_as(
        "SELECT token_hash, body, error_message, dedupe_key FROM delivery_notices WHERE id = ?",
    )
    .bind(notice_id)
    .fetch_one(&pool)
    .await
    .expect("读取通知失败");
    assert_eq!(
        notice,
        (
            None,
            String::new(),
            None,
            format!("redacted-notice-{notice_id}")
        )
    );
}

#[tokio::test]
async fn delete_account_via_identity_deidentifies_history_and_keeps_delivery_readable() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([12u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let state = make_app_state(&pool, &key).await;
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let account = seed_provider_account(&pool, owner, "wechat_ilink", &suffix, now).await;
    let recipient = insert_recipient(&pool, owner, &format!("recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "wechat_ilink", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "wechat_ilink",
        &format!("delete-account-{suffix}"),
        &suffix,
        now,
    )
    .await;
    let login_session_id = sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, delivery_account_id, qrcode, qrcode_url, status, ilink_bot_id, \
          ilink_user_id, bot_token, last_error_message, created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, 'https://example.invalid/qr', 'confirmed', ?, 'enc1:owner-secret', \
                 'enc1:bot-token-secret', 'old error with owner', ?, ?, ?)",
    )
    .bind(owner)
    .bind(account)
    .bind(format!("qrcode-{suffix}"))
    .bind(format!("bot-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now + Duration::minutes(5))
    .execute(&pool)
    .await
    .expect("插入登录会话失败")
    .last_insert_id() as i64;
    let notice_id = insert_redaction_notice(
        &pool,
        owner,
        recipient,
        binding,
        seed.delivery_id,
        &suffix,
        now,
    )
    .await;

    identity::delete_account(&state, ctx, account)
        .await
        .expect("通过身份领域删除投递账号失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM wechat_ilink_accounts WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipients WHERE id = ?",
            recipient,
        )
        .await,
        1,
        "删除投递账号应保留逻辑接收人"
    );

    let target = delivery_leg_targets::find_by_id(&pool, seed.target_id)
        .await
        .expect("读取 target 失败")
        .expect("删除账号后历史 target 应保留");
    assert_eq!(target.recipient_id, Some(recipient));
    assert_eq!(target.recipient_binding_id, None);
    assert_eq!(target.platform_target, None);
    assert_eq!(target.error_message, None);
    assert_eq!(target.target_label, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.status, "delivered");
    assert_eq!(target.sent_at, Some(seed.sent_at));
    assert_eq!(target.completed_at, Some(seed.completed_at));
    assert_eq!(target.target_hash, format!("redacted-{}", seed.target_id));

    let delivery = queries::deliveries::find_by_id(&pool, seed.delivery_id)
        .await
        .expect("查询 delivery 失败")
        .expect("删除账号后历史 delivery 仍应可读");
    assert_eq!(delivery.status, "delivered");
    assert_eq!(delivery.delivered_targets, 1);
    assert_eq!(delivery.created_at, seed.created_at);
    assert_eq!(delivery.completed_at, Some(seed.completed_at));
    assert_eq!(delivery.content_text.as_deref(), Some("保留的消息正文"));
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].id, seed.target_id);
    assert_eq!(timeline[0].status, "delivered");
    assert_eq!(timeline[0].platform_target, None);
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);
    assert_eq!(timeline[0].sent_at, Some(seed.sent_at));
    assert_eq!(timeline[0].completed_at, Some(seed.completed_at));

    let pending: (String, String, Option<String>, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT content, status, cancel_reason, completed_at FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(pending.0, "");
    assert_eq!(pending.1, "cancelled");
    assert_eq!(pending.2.as_deref(), Some("delivery_unavailable"));
    assert!(pending.3.is_some());

    let login: AccountDeleteLoginRow = sqlx::query_as(
        "SELECT qrcode, qrcode_url, ilink_bot_id, ilink_user_id, bot_token, \
                last_error_message, delivery_account_id \
             FROM wechat_login_sessions WHERE id = ?",
    )
    .bind(login_session_id)
    .fetch_one(&pool)
    .await
    .expect("读取登录会话失败");
    assert_eq!(login, (String::new(), None, None, None, None, None, None));
    let notice: (Option<String>, String, Option<String>, String) = sqlx::query_as(
        "SELECT token_hash, body, error_message, dedupe_key FROM delivery_notices WHERE id = ?",
    )
    .bind(notice_id)
    .fetch_one(&pool)
    .await
    .expect("读取通知失败");
    assert_eq!(
        notice,
        (
            None,
            String::new(),
            None,
            format!("redacted-notice-{notice_id}")
        )
    );
}

#[tokio::test]
async fn delete_recipient_via_identity_deidentifies_history_and_keeps_delivery_readable() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([13u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let state = make_app_state(&pool, &key).await;
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("qq-recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "qq", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "qq",
        &format!("delete-recipient-{suffix}"),
        &suffix,
        now,
    )
    .await;
    let notice_id = insert_redaction_notice(
        &pool,
        owner,
        recipient,
        binding,
        seed.delivery_id,
        &suffix,
        now,
    )
    .await;

    identity::delete_recipient(&state, ctx, recipient)
        .await
        .expect("通过身份领域删除接收人失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipients WHERE id = ?",
            recipient,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE recipient_id = ?",
            recipient,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        1,
        "删除接收人不应删除投递账号"
    );

    let target = delivery_leg_targets::find_by_id(&pool, seed.target_id)
        .await
        .expect("读取 target 失败")
        .expect("删除接收人后历史 target 应保留");
    assert_eq!(target.recipient_id, None);
    assert_eq!(target.recipient_binding_id, None);
    assert_eq!(target.platform_target, None);
    assert_eq!(target.error_message, None);
    assert_eq!(target.target_label, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.status, "delivered");
    assert_eq!(target.sent_at, Some(seed.sent_at));
    assert_eq!(target.completed_at, Some(seed.completed_at));
    assert_eq!(target.target_hash, format!("redacted-{}", seed.target_id));

    let delivery = queries::deliveries::find_by_id(&pool, seed.delivery_id)
        .await
        .expect("查询 delivery 失败")
        .expect("删除接收人后历史 delivery 仍应可读");
    assert_eq!(delivery.status, "delivered");
    assert_eq!(delivery.delivered_targets, 1);
    assert_eq!(delivery.created_at, seed.created_at);
    assert_eq!(delivery.completed_at, Some(seed.completed_at));
    assert_eq!(delivery.content_text.as_deref(), Some("保留的消息正文"));
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].id, seed.target_id);
    assert_eq!(timeline[0].status, "delivered");
    assert_eq!(timeline[0].platform_target, None);
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);
    assert_eq!(timeline[0].sent_at, Some(seed.sent_at));
    assert_eq!(timeline[0].completed_at, Some(seed.completed_at));

    let pending: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(
        pending,
        (
            String::new(),
            "cancelled".to_string(),
            Some("binding_removed".to_string())
        )
    );
    let notice: (Option<String>, String, Option<String>, String) = sqlx::query_as(
        "SELECT token_hash, body, error_message, dedupe_key FROM delivery_notices WHERE id = ?",
    )
    .bind(notice_id)
    .fetch_one(&pool)
    .await
    .expect("读取通知失败");
    assert_eq!(
        notice,
        (
            None,
            String::new(),
            None,
            format!("redacted-notice-{notice_id}")
        )
    );
}

#[tokio::test]
async fn delete_binding_deidentifies_single_platform_history_and_clears_pending() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([14u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let state = make_app_state(&pool, &key).await;
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("recipient-{suffix}"), now).await;
    let wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_seed = seed_delivery(
        &pool,
        owner,
        wechat_account,
        recipient,
        wechat_binding,
        "wechat_ilink",
        &format!("unbind-wechat-{suffix}"),
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let qq_seed = seed_delivery(
        &pool,
        owner,
        qq_account,
        recipient,
        qq_binding,
        "qq",
        &format!("unbind-qq-{suffix}"),
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let wechat_notice = insert_redaction_notice(
        &pool,
        owner,
        recipient,
        wechat_binding,
        wechat_seed.delivery_id,
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let qq_notice = insert_redaction_notice(
        &pool,
        owner,
        recipient,
        qq_binding,
        qq_seed.delivery_id,
        &format!("{suffix}-qq"),
        now,
    )
    .await;

    identity::delete_binding(&state, ctx, recipient, "wechat_ilink", wechat_account)
        .await
        .expect("解绑微信平台失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE recipient_id = ? AND provider = 'wechat_ilink'",
            recipient,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE id = ?",
            qq_binding,
        )
        .await,
        1,
        "解绑单个平台不应删除其他绑定"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipients WHERE id = ?",
            recipient,
        )
        .await,
        1
    );

    let wechat_target = delivery_leg_targets::find_by_id(&pool, wechat_seed.target_id)
        .await
        .expect("读取微信 target 失败")
        .expect("解绑后历史 target 应保留");
    assert_eq!(wechat_target.platform_target, None);
    assert_eq!(wechat_target.recipient_binding_id, None);
    assert_eq!(wechat_target.error_message, None);
    assert_eq!(
        wechat_target.target_hash,
        format!("redacted-{}", wechat_seed.target_id)
    );
    assert_eq!(
        wechat_target.target_label,
        format!("目标-{suffix}-wx"),
        "逻辑接收人仍存在时保留其展示名称"
    );
    let wechat_delivery = queries::deliveries::find_by_id(&pool, wechat_seed.delivery_id)
        .await
        .expect("查询微信 delivery 失败")
        .expect("解绑后历史 delivery 应可读");
    assert_eq!(
        wechat_delivery.content_text.as_deref(),
        Some("保留的消息正文")
    );

    let wechat_pending: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(wechat_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取微信待补发失败");
    assert_eq!(
        wechat_pending,
        (
            String::new(),
            "cancelled".to_string(),
            Some("binding_removed".to_string())
        )
    );

    let qq_target = delivery_leg_targets::find_by_id(&pool, qq_seed.target_id)
        .await
        .expect("读取 QQ target 失败")
        .expect("其他平台 target 应保留");
    assert_eq!(
        qq_target.platform_target.as_deref(),
        Some(format!("enc1:target-{suffix}-qq").as_str())
    );
    assert_eq!(qq_target.recipient_binding_id, Some(qq_binding));
    assert_eq!(qq_target.target_hash, format!("target-hash-{suffix}-qq"));
    assert_eq!(
        qq_target.error_message.as_deref(),
        Some(format!("old error with platform user {suffix}-qq").as_str())
    );
    let qq_pending: (String, String) = sqlx::query_as(
        "SELECT content, status FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(qq_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 QQ 待补发失败");
    assert_eq!(qq_pending.0, format!("enc1:pending-{suffix}-qq"));
    assert_eq!(qq_pending.1, "active");

    let wechat_notice_row: (Option<String>, String, Option<String>, String) = sqlx::query_as(
        "SELECT token_hash, body, error_message, dedupe_key FROM delivery_notices WHERE id = ?",
    )
    .bind(wechat_notice)
    .fetch_one(&pool)
    .await
    .expect("读取微信通知失败");
    assert_eq!(
        wechat_notice_row,
        (
            None,
            String::new(),
            None,
            format!("redacted-notice-{wechat_notice}")
        )
    );
    let qq_notice_row: (Option<String>, String, String) =
        sqlx::query_as("SELECT token_hash, body, dedupe_key FROM delivery_notices WHERE id = ?")
            .bind(qq_notice)
            .fetch_one(&pool)
            .await
            .expect("读取 QQ 通知失败");
    assert_eq!(
        qq_notice_row,
        (
            Some(format!("token-hash-{suffix}-qq")),
            "请尽快回复以刷新上下文".to_string(),
            format!("pre_expiry:{qq_binding}:token-hash-{suffix}-qq")
        )
    );
}

#[tokio::test]
async fn delete_binding_cancels_orphaned_pending_and_replaying_outbox() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([15u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let state = make_app_state(&pool, &key).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let other_account = seed_provider_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("{suffix}-wx-other"),
        now,
    )
    .await;
    let recipient =
        insert_recipient(&pool, owner, &format!("orphan-recipient-{suffix}"), now).await;
    let other_recipient =
        insert_recipient(&pool, owner, &format!("other-recipient-{suffix}"), now).await;
    let _wechat_binding = insert_binding(
        &pool,
        recipient,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let other_binding = insert_binding(
        &pool,
        recipient,
        other_account,
        "wechat_ilink",
        &format!("{suffix}-wo"),
        now,
    )
    .await;
    let other_recipient_binding = insert_binding(
        &pool,
        other_recipient,
        other_account,
        "wechat_ilink",
        &format!("{suffix}-o2"),
        now,
    )
    .await;

    let pending_seed = seed_delivery(
        &pool,
        owner,
        other_account,
        recipient,
        other_binding,
        "wechat_ilink",
        &format!("orphan-pending-{suffix}"),
        &format!("{suffix}-p"),
        now,
    )
    .await;
    let replaying_seed = seed_delivery(
        &pool,
        owner,
        other_account,
        recipient,
        other_binding,
        "wechat_ilink",
        &format!("orphan-replaying-{suffix}"),
        &format!("{suffix}-r"),
        now,
    )
    .await;
    let expired_seed = seed_delivery(
        &pool,
        owner,
        other_account,
        recipient,
        other_binding,
        "wechat_ilink",
        &format!("orphan-expired-{suffix}"),
        &format!("{suffix}-e"),
        now,
    )
    .await;
    let other_seed = seed_delivery(
        &pool,
        owner,
        other_account,
        other_recipient,
        other_recipient_binding,
        "wechat_ilink",
        &format!("orphan-other-{suffix}"),
        &format!("{suffix}-o"),
        now,
    )
    .await;

    for (target_id, status, replay_attempts) in [
        (pending_seed.target_id, "pending", 0),
        (replaying_seed.target_id, "replaying", 1),
        (expired_seed.target_id, "expired", 0),
        (other_seed.target_id, "pending", 0),
    ] {
        sqlx::query(
            "UPDATE wechat_pending_outbox SET recipient_binding_id = NULL, status = ?, \
             replay_attempts = ? WHERE delivery_leg_target_id = ?",
        )
        .bind(status)
        .bind(replay_attempts)
        .bind(target_id)
        .execute(&pool)
        .await
        .expect("构造孤儿待补发失败");
    }

    identity::delete_binding(&state, ctx, recipient, "wechat_ilink", wechat_account)
        .await
        .expect("解绑微信平台失败");

    let pending_row: (String, String, Option<String>, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT content, status, cancel_reason, completed_at FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(pending_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("查询孤儿 pending 行失败");
    assert_eq!(pending_row.0, "", "取消孤儿 pending 必须同时清空密文正文");
    assert_eq!(pending_row.1, "cancelled");
    assert_eq!(pending_row.2.as_deref(), Some("binding_removed"));
    assert!(pending_row.3.is_some());
    let replaying_row: (String, String, Option<String>, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT content, status, cancel_reason, completed_at FROM wechat_pending_outbox \
             WHERE delivery_leg_target_id = ?",
    )
    .bind(replaying_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("查询孤儿 replaying 行失败");
    assert_eq!(
        replaying_row.0, "",
        "取消孤儿 replaying 必须同时清空密文正文"
    );
    assert_eq!(replaying_row.1, "cancelled");
    assert_eq!(replaying_row.2.as_deref(), Some("binding_removed"));
    assert!(replaying_row.3.is_some());
    let expired_row: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(expired_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("查询孤儿 expired 行失败");
    assert_eq!(expired_row.0, format!("enc1:pending-{suffix}-e"));
    assert_eq!(expired_row.1, "expired");
    assert_eq!(expired_row.2, None);
    let other_row: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(other_seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("查询其他接收人待补发行失败");
    assert_eq!(other_row.0, format!("enc1:pending-{suffix}-o"));
    assert_eq!(other_row.1, "pending");
    assert_eq!(other_row.2, None);
}

#[tokio::test]
async fn expired_queue_job_marks_targets_expired_without_attempts() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("过期账号-{suffix}"), now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '过期测试', 'push', '过期消息', 4, 'pending', 1, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-expired-job-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入过期任务 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'queued', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入过期任务 leg 失败")
    .last_insert_id() as i64;
    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("expired-target-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入过期任务 target 失败")
    .last_insert_id() as i64;
    let state = make_app_state(&pool, "unused-key").await;
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "过期消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp() - 1000,
    )
    .expect("构造过期任务失败");

    let outcome = execute_leg(&state, &job, false)
        .await
        .expect("执行过期任务失败");
    assert_eq!(
        outcome,
        qbotmessager::services::delivery::runner::LegRunOutcome {
            total: 1,
            delivered: 0,
            failed: 1,
            pending: 0,
            any_retryable: false,
            login_expired: false,
        }
    );
    let target: (
        String,
        Option<String>,
        Option<String>,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, error_code, error_message, attempts, completed_at, updated_at \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期 target 失败");
    assert_eq!(target.0, "expired");
    assert_eq!(target.1.as_deref(), Some("expired"));
    assert_eq!(target.2.as_deref(), Some("任务已过期"));
    assert_eq!(target.3, 0);
    assert_eq!(target.4, Some(target.5), "过期 target 必须写入完成时间");
    let leg: ExpiredLegSummaryRow = sqlx::query_as(
        "SELECT status, attempt_count, target_count, delivered_targets, failed_targets, \
                pending_targets, error_code, error_message, completed_at \
         FROM delivery_legs WHERE id = ?",
    )
    .bind(leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期 leg 失败");
    assert_eq!(
        leg,
        (
            "failed".to_string(),
            0,
            1,
            0,
            1,
            0,
            Some("expired".to_string()),
            Some("任务已过期".to_string()),
            leg.8
        ),
        "过期分支不得增加 leg 尝试次数"
    );
    assert!(leg.8.is_some(), "终态 leg 必须写入 completed_at");
    let delivery: (
        String,
        i32,
        i32,
        i32,
        i32,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets, \
                expired_targets, completed_at, updated_at FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期 delivery 失败");
    assert_eq!(delivery.0, "expired");
    assert_eq!(
        (delivery.1, delivery.2, delivery.3, delivery.4, delivery.5),
        (1, 0, 0, 0, 1)
    );
    assert!(delivery.6.is_some(), "过期 delivery 必须写入 completed_at");
}

#[allow(clippy::too_many_arguments)]
async fn seed_pending_single_leg(
    pool: &MySqlPool,
    owner: i64,
    account: i64,
    now: NaiveDateTime,
    suffix: &str,
    label: &str,
) -> (i64, i64, i64) {
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '过期测试', 'push', '过期消息', 4, 'pending', 1, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-{label}-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入过期测试 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'queued', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入过期测试 leg 失败")
    .last_insert_id() as i64;
    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '接收人', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("{label}-target-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入过期测试 target 失败")
    .last_insert_id() as i64;
    (delivery_id, leg_id, target_id)
}

#[tokio::test]
async fn expired_job_with_delivered_and_pending_targets_aggregates_partial() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("过期多目标-{suffix}"), now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '过期测试', 'push', '过期消息', 4, 'pending', 2, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-expired-mixed-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入多目标 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'queued', 2, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入多目标 leg 失败")
    .last_insert_id() as i64;
    let delivered_sent_at = now - Duration::minutes(8);
    let delivered_completed_at = now - Duration::minutes(7);
    let delivered_updated_at = now - Duration::minutes(6);
    let delivered_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          attempts, provider_request_id, sent_at, completed_at, created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '已送达', 'delivered', 1, 'msg-delivered', ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("expired-mixed-delivered-{suffix}"))
    .bind(delivered_sent_at)
    .bind(delivered_completed_at)
    .bind(now - Duration::minutes(9))
    .bind(delivered_updated_at)
    .execute(&pool)
    .await
    .expect("插入已送达 target 失败")
    .last_insert_id() as i64;
    let pending_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '待投', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("expired-mixed-pending-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入待投 target 失败")
    .last_insert_id() as i64;
    let state = make_app_state(&pool, "unused-key").await;
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        account,
        owner,
        vec![delivered_id, pending_id],
        RenderedLegContent {
            msg_type: 0,
            content: "过期消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp() - 1000,
    )
    .expect("构造过期多目标任务失败");

    let outcome = execute_leg(&state, &job, false)
        .await
        .expect("执行过期多目标任务失败");
    assert_eq!(
        (
            outcome.total,
            outcome.delivered,
            outcome.failed,
            outcome.pending
        ),
        (2, 1, 1, 0)
    );
    assert!(!outcome.any_retryable);

    let delivered: (
        String,
        i32,
        Option<String>,
        Option<NaiveDateTime>,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, attempts, provider_request_id, sent_at, completed_at, updated_at \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(delivered_id)
    .fetch_one(&pool)
    .await
    .expect("查询已送达 target 失败");
    assert_eq!(
        delivered,
        (
            "delivered".to_string(),
            1,
            Some("msg-delivered".to_string()),
            Some(delivered_sent_at),
            Some(delivered_completed_at),
            delivered_updated_at,
        ),
        "过期处理不得改写已送达 target"
    );
    let pending: (String, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempts, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(pending_id)
    .fetch_one(&pool)
    .await
    .expect("查询待投 target 失败");
    assert_eq!(pending.0, "expired");
    assert_eq!(pending.1, 0);
    assert!(pending.2.is_some());

    let leg: (String, i32, i32, i32, i32, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempt_count, target_count, delivered_targets, failed_targets, \
                pending_targets, completed_at FROM delivery_legs WHERE id = ?",
    )
    .bind(leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询多目标 leg 失败");
    assert_eq!(leg.0, "failed");
    assert_eq!((leg.1, leg.2, leg.3, leg.4, leg.5), (0, 2, 1, 1, 0));
    assert!(leg.6.is_some());
    let delivery: (String, i32, i32, i32, i32, i32, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets, \
                expired_targets, cancelled_targets, completed_at FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询多目标 delivery 失败");
    assert_eq!(delivery.0, "partial");
    assert_eq!(
        (
            delivery.1, delivery.2, delivery.3, delivery.4, delivery.5, delivery.6
        ),
        (2, 1, 0, 0, 1, 0)
    );
    assert!(delivery.7.is_some());
}

#[tokio::test]
async fn purge_expired_queued_job_expires_mixed_targets_and_aggregates() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("队列过期混合-{suffix}"), now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '过期队列测试', 'push', '过期消息', 4, 'pending', 3, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-purge-mixed-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入混合过期 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'pending', 'queued', 3, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入混合过期 leg 失败")
    .last_insert_id() as i64;
    let delivered_sent_at = now - Duration::minutes(8);
    let delivered_completed_at = now - Duration::minutes(7);
    let delivered_updated_at = now - Duration::minutes(6);
    let delivered_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          attempts, provider_request_id, sent_at, completed_at, created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '已送达', 'delivered', 1, 'msg-delivered', ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("purge-expired-delivered-{suffix}"))
    .bind(delivered_sent_at)
    .bind(delivered_completed_at)
    .bind(now - Duration::minutes(9))
    .bind(delivered_updated_at)
    .execute(&pool)
    .await
    .expect("插入已送达 target 失败")
    .last_insert_id() as i64;
    let pending_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '待投', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("purge-expired-pending-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入待投 target 失败")
    .last_insert_id() as i64;
    let running_updated_at = now - Duration::minutes(5);
    let running_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          attempts, created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '执行中', 'running', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("purge-expired-running-{suffix}"))
    .bind(now - Duration::minutes(6))
    .bind(running_updated_at)
    .execute(&pool)
    .await
    .expect("插入执行中 target 失败")
    .last_insert_id() as i64;
    let _state = make_app_state(&pool, "unused-key").await;
    let queued_at = now - Duration::seconds(1000);
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        account,
        owner,
        vec![pending_id, running_id],
        RenderedLegContent {
            msg_type: 0,
            content: "过期消息".to_string(),
            markdown: None,
        },
        queued_at.and_utc().timestamp(),
    )
    .expect("构造过期队列任务失败");
    let job_key = qbotmessager::services::queue::leg_dedupe_key(delivery_id, leg_id);
    let job_id = format!("expired-queued-{}", &suffix[..21]);
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (?, ?, 'push', 'Queued', 0, 1, ?, ?)",
    )
    .bind(serde_json::to_vec(&job).expect("序列化过期队列任务失败"))
    .bind(&job_id)
    .bind(queued_at)
    .bind(&job_key)
    .execute(&pool)
    .await
    .expect("插入过期队列任务失败");

    let removed = qbotmessager::services::queue::purge_expired_pending(&pool, 1)
        .await
        .expect("清理过期队列任务失败");
    assert!(removed >= 1);
    let job_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&job_key)
    .fetch_one(&pool)
    .await
    .expect("查询过期队列任务失败");
    assert_eq!(job_rows, 0, "过期队列行必须在汇总后删除");

    let delivered: (
        String,
        i32,
        Option<String>,
        Option<NaiveDateTime>,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, attempts, provider_request_id, sent_at, completed_at, updated_at \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(delivered_id)
    .fetch_one(&pool)
    .await
    .expect("查询已送达 target 失败");
    assert_eq!(
        delivered,
        (
            "delivered".to_string(),
            1,
            Some("msg-delivered".to_string()),
            Some(delivered_sent_at),
            Some(delivered_completed_at),
            delivered_updated_at,
        ),
        "队列过期处理不得改写已送达 target"
    );
    let pending: (
        String,
        Option<String>,
        Option<String>,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, error_code, error_message, attempts, completed_at, updated_at \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(pending_id)
    .fetch_one(&pool)
    .await
    .expect("查询待投 target 失败");
    assert_eq!(pending.0, "expired");
    assert_eq!(pending.1.as_deref(), Some("expired"));
    assert_eq!(pending.2.as_deref(), Some("任务已过期"));
    assert_eq!(pending.3, 0);
    assert_eq!(pending.4, Some(pending.5));
    let running: (String, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempts, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(running_id)
    .fetch_one(&pool)
    .await
    .expect("查询执行中 target 失败");
    assert_eq!(running.0, "expired");
    assert_eq!(running.1, 1, "过期处理不得累加既有尝试次数");
    assert!(running.2.is_some());

    let leg: ExpiredLegSummaryRow = sqlx::query_as(
        "SELECT status, attempt_count, target_count, delivered_targets, failed_targets, \
                pending_targets, error_code, error_message, completed_at \
         FROM delivery_legs WHERE id = ?",
    )
    .bind(leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询过期 leg 失败");
    assert_eq!(
        leg,
        (
            "failed".to_string(),
            0,
            3,
            1,
            2,
            0,
            Some("expired".to_string()),
            Some("任务已过期".to_string()),
            leg.8
        )
    );
    assert!(leg.8.is_some());
    let delivery: (String, i32, i32, i32, i32, i32, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets, \
                expired_targets, cancelled_targets, completed_at FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询混合过期 delivery 失败");
    assert_eq!(delivery.0, "partial");
    assert_eq!(
        (
            delivery.1, delivery.2, delivery.3, delivery.4, delivery.5, delivery.6
        ),
        (3, 1, 0, 0, 2, 0)
    );
    assert!(delivery.7.is_some());
}

#[tokio::test]
async fn concurrent_purges_and_runner_expiry_keep_consistent_state() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("并发过期-{suffix}"), now).await;
    let state = make_app_state(&pool, "unused-key").await;
    let (delivery_id, leg_id, target_id) =
        seed_pending_single_leg(&pool, owner, account, now, &suffix, "race-expired").await;
    let queued_at = now - Duration::seconds(1000);
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "并发过期消息".to_string(),
            markdown: None,
        },
        queued_at.and_utc().timestamp(),
    )
    .expect("构造并发过期任务失败");
    let job_key = qbotmessager::services::queue::leg_dedupe_key(delivery_id, leg_id);
    let job_id = format!("expired-race-{}", &suffix[..23]);
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (?, ?, 'push', 'Pending', 0, 1, ?, ?)",
    )
    .bind(serde_json::to_vec(&job).expect("序列化并发过期任务失败"))
    .bind(&job_id)
    .bind(queued_at)
    .bind(&job_key)
    .execute(&pool)
    .await
    .expect("插入并发过期队列任务失败");

    let (first, second, outcome) = tokio::join!(
        qbotmessager::services::queue::purge_expired_pending(&pool, 1),
        qbotmessager::services::queue::purge_expired_pending(&pool, 1),
        execute_leg(&state, &job, false),
    );
    let first = first.expect("第一路过期清理失败");
    let second = second.expect("第二路过期清理失败");
    assert!(first + second >= 1, "并发清理应至少删除一条过期队列任务");
    let outcome = outcome.expect("并发执行过期任务失败");
    assert!(!outcome.any_retryable);
    assert_eq!(outcome.pending, 0);
    let job_rows: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&job_key)
    .fetch_one(&pool)
    .await
    .expect("查询并发过期任务失败");
    assert_eq!(job_rows, 0);

    let target: (String, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempts, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("查询并发过期 target 失败");
    assert_eq!(target.0, "expired");
    assert_eq!(target.1, 0);
    assert!(target.2.is_some());
    let leg: (String, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempt_count, completed_at FROM delivery_legs WHERE id = ?",
    )
    .bind(leg_id)
    .fetch_one(&pool)
    .await
    .expect("查询并发过期 leg 失败");
    assert_eq!(leg.0, "failed");
    assert_eq!(leg.1, 0);
    assert!(leg.2.is_some());
    let delivery: (String, i32, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, expired_targets, completed_at FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .fetch_one(&pool)
            .await
            .expect("查询并发过期 delivery 失败");
    assert_eq!(delivery.0, "expired");
    assert_eq!(delivery.1, 1);
    assert!(delivery.2.is_some());
}

#[tokio::test]
async fn job_with_missing_enqueued_at_expires_before_execution() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("缺入队时间-{suffix}"), now).await;
    let (delivery_id, leg_id, target_id) =
        seed_pending_single_leg(&pool, owner, account, now, &suffix, "missing-enqueued").await;
    let state = make_app_state(&pool, "unused-key").await;
    let job: DeliveryLegJob = serde_json::from_value(serde_json::json!({
        "job_version": 1,
        "delivery_id": delivery_id,
        "leg_id": leg_id,
        "provider": "qq",
        "delivery_account_id": account,
        "owner_user_id": owner,
        "target_ids": [target_id],
        "content": {"msg_type": 0, "content": "旧任务缺少入队时间"}
    }))
    .expect("缺少 enqueued_at 的当前版本任务应可反序列化");
    assert_eq!(job.enqueued_at, 0);
    assert!(job.is_current());
    assert!(job.is_expired(now.and_utc().timestamp(), 900));

    let outcome = execute_leg(&state, &job, false)
        .await
        .expect("执行缺少入队时间的任务失败");
    assert_eq!(
        (
            outcome.total,
            outcome.delivered,
            outcome.failed,
            outcome.pending
        ),
        (1, 0, 1, 0)
    );
    assert!(!outcome.any_retryable);
    let target: (String, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, attempts, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("查询缺少入队时间 target 失败");
    assert_eq!(target.0, "expired");
    assert_eq!(target.1, 0, "缺失入队时间的任务不得计入发送尝试");
    assert!(target.2.is_some());
    let leg: (String, i32) =
        sqlx::query_as("SELECT status, attempt_count FROM delivery_legs WHERE id = ?")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询缺少入队时间 leg 失败");
    assert_eq!(leg, ("failed".to_string(), 0));
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询缺少入队时间 delivery 失败");
    assert_eq!(delivery_status, "expired");
}

#[tokio::test]
async fn worker_rejects_wrong_job_version_without_touching_database() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("旧版本-{suffix}"), now).await;
    let (delivery_id, leg_id, target_id) =
        seed_pending_single_leg(&pool, owner, account, now, &suffix, "wrong-version").await;
    let state = make_app_state(&pool, "unused-key").await;
    for job_version in [0_u8, 2_u8] {
        let mut job = DeliveryLegJob::new(
            delivery_id,
            leg_id,
            Provider::Qq,
            account,
            owner,
            vec![target_id],
            RenderedLegContent {
                msg_type: 0,
                content: "非当前版本任务".to_string(),
                markdown: None,
            },
            now.and_utc().timestamp(),
        )
        .expect("构造版本任务失败");
        job.job_version = job_version;
        assert!(!job.is_current());
        let err = qbotmessager::worker::push_delivery_leg(
            job,
            apalis::prelude::Data(state.clone()),
            apalis::prelude::Attempt::new_with_value(1),
        )
        .await
        .expect_err("worker 必须拒绝非当前版本任务");
        assert!(
            err.to_string().contains("投递任务版本不兼容"),
            "job_version={job_version} 错误信息不符：{err}"
        );
        let delivery: (String, NaiveDateTime) =
            sqlx::query_as("SELECT status, updated_at FROM deliveries WHERE id = ?")
                .bind(delivery_id)
                .fetch_one(&pool)
                .await
                .expect("查询 delivery 失败");
        assert_eq!(delivery, ("pending".to_string(), now));
        let leg: (String, i32, Option<NaiveDateTime>, NaiveDateTime) = sqlx::query_as(
            "SELECT status, attempt_count, started_at, updated_at FROM delivery_legs WHERE id = ?",
        )
        .bind(leg_id)
        .fetch_one(&pool)
        .await
        .expect("查询 leg 失败");
        assert_eq!(
            leg,
            ("pending".to_string(), 0, None, now),
            "job_version={job_version} 拒绝前后不得改写 leg"
        );
        let target: (String, i32, NaiveDateTime) = sqlx::query_as(
            "SELECT status, attempts, updated_at FROM delivery_leg_targets WHERE id = ?",
        )
        .bind(target_id)
        .fetch_one(&pool)
        .await
        .expect("查询 target 失败");
        assert_eq!(
            target,
            ("pending".to_string(), 0, now),
            "job_version={job_version} 拒绝前后不得改写 target"
        );
    }
}

#[tokio::test]
async fn binding_deidentify_clears_terminal_outbox_and_is_idempotent() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("边界接收人-{suffix}"), now).await;
    let binding = insert_binding(
        &pool,
        recipient,
        account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let terminal_completed_at = now - Duration::minutes(20);
    let terminal_updated_at = now - Duration::minutes(10);

    // none 表示 seed_delivery 生成的 pending 状态，其余是终态 outbox。
    let cases = [
        ("pending", "none", None),
        ("replayed", "replayed", Some("replayed_ok")),
        ("delivered", "delivered", None),
        ("expired", "expired", Some("window_closed")),
        ("cancelled", "cancelled", Some("manual")),
    ];
    let mut seeds = Vec::new();
    for (label, status, cancel_reason) in cases {
        let seed = seed_delivery(
            &pool,
            owner,
            account,
            recipient,
            binding,
            "wechat_ilink",
            &format!("deidentify-boundary-{label}-{suffix}"),
            &format!("{suffix}-{label}"),
            now,
        )
        .await;
        let payload = serde_json::json!({"label": label, "body": "保留 payload"});
        let markdown = format!("保留 Markdown-{label}");
        sqlx::query(
            "UPDATE deliveries SET payload = ?, content_text = ?, content_markdown = ? WHERE id = ?",
        )
        .bind(&payload)
        .bind(format!("保留正文-{label}"))
        .bind(&markdown)
        .bind(seed.delivery_id)
        .execute(&pool)
        .await
        .expect("写入 delivery 保留正文失败");
        if status != "none" {
            sqlx::query(
                "UPDATE wechat_pending_outbox SET status = ?, cancel_reason = ?, \
                 completed_at = ?, updated_at = ? WHERE delivery_leg_target_id = ?",
            )
            .bind(status)
            .bind(cancel_reason)
            .bind(terminal_completed_at)
            .bind(terminal_updated_at)
            .bind(seed.target_id)
            .execute(&pool)
            .await
            .expect("构造终态 outbox 失败");
        }
        seeds.push((label.to_string(), status.to_string(), seed));
    }

    let mut tx = pool.begin().await.expect("开启事务失败");
    let report =
        deidentify_binding_history(&mut tx, binding, recipient, account, "wechat_ilink", now)
            .await
            .expect("解绑历史去标识化失败");
    tx.commit().await.expect("提交事务失败");
    assert_eq!(
        report,
        DeidentifyReport {
            targets: 5,
            pending: 5,
            login_sessions: 0,
        }
    );

    let mut tx = pool.begin().await.expect("开启事务失败");
    let second =
        deidentify_binding_history(&mut tx, binding, recipient, account, "wechat_ilink", now)
            .await
            .expect("重复去标识化失败");
    tx.commit().await.expect("提交事务失败");
    assert_eq!(
        second,
        DeidentifyReport::default(),
        "重复去标识化必须无副作用"
    );

    for (label, status, seed) in &seeds {
        let outbox: (
            String,
            String,
            Option<String>,
            Option<NaiveDateTime>,
            NaiveDateTime,
        ) = sqlx::query_as(
            "SELECT content, status, cancel_reason, completed_at, updated_at \
             FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
        )
        .bind(seed.target_id)
        .fetch_one(&pool)
        .await
        .expect("查询 outbox 失败");
        assert_eq!(outbox.0, "", "{label} 正文必须清空");
        if *status == "none" {
            assert_eq!(outbox.1, "cancelled", "{label}");
            assert_eq!(outbox.2.as_deref(), Some("binding_removed"), "{label}");
            assert!(outbox.3.is_some(), "{label} 未完成状态必须补完成时间");
            assert_eq!(outbox.4, now, "{label} 未完成状态必须刷新 updated_at");
        } else {
            assert_eq!(&outbox.1, status, "{label} 终态必须保留");
            let expected_reason = match label.as_str() {
                "replayed" => Some("replayed_ok"),
                "expired" => Some("window_closed"),
                "cancelled" => Some("manual"),
                _ => None,
            };
            assert_eq!(outbox.2.as_deref(), expected_reason, "{label}");
            assert_eq!(outbox.3, Some(terminal_completed_at), "{label}");
            assert_eq!(
                outbox.4, terminal_updated_at,
                "{label} 终态 updated_at 不得改写"
            );
        }

        let delivery: (
            String,
            Option<serde_json::Value>,
            Option<String>,
            Option<String>,
            NaiveDateTime,
            Option<NaiveDateTime>,
        ) = sqlx::query_as(
            "SELECT status, payload, content_text, content_markdown, created_at, completed_at \
             FROM deliveries WHERE id = ?",
        )
        .bind(seed.delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询 delivery 失败");
        assert_eq!(delivery.0, "delivered", "{label}");
        assert_eq!(
            delivery.1,
            Some(serde_json::json!({"label": label, "body": "保留 payload"})),
            "{label} delivery payload 必须保留到保留期治理"
        );
        assert_eq!(delivery.2, Some(format!("保留正文-{label}")), "{label}");
        assert_eq!(
            delivery.3,
            Some(format!("保留 Markdown-{label}")),
            "{label}"
        );
        assert_eq!(delivery.4, seed.created_at, "{label}");
        assert_eq!(delivery.5, Some(seed.completed_at), "{label}");

        let leg: (String, NaiveDateTime, Option<NaiveDateTime>) = sqlx::query_as(
            "SELECT status, created_at, completed_at FROM delivery_legs WHERE id = ?",
        )
        .bind(seed.leg_id)
        .fetch_one(&pool)
        .await
        .expect("查询 leg 失败");
        assert_eq!(
            leg,
            (
                "succeeded".to_string(),
                seed.created_at,
                Some(seed.completed_at)
            ),
            "{label} leg 时间线必须保留"
        );

        let target: TargetTimelineRow = sqlx::query_as(
            "SELECT platform_target, recipient_binding_id, target_label, status, error_message, \
                    sent_at, completed_at FROM delivery_leg_targets WHERE id = ?",
        )
        .bind(seed.target_id)
        .fetch_one(&pool)
        .await
        .expect("查询 target 失败");
        assert_eq!(target.0, None, "{label}");
        assert_eq!(target.1, None, "{label}");
        assert_eq!(
            target.2,
            format!("目标-{suffix}-{label}"),
            "{label} 逻辑接收人仍存在时保留展示名称"
        );
        assert_eq!(target.3, "delivered", "{label}");
        assert_eq!(target.4, None, "{label}");
        assert_eq!(target.5, Some(seed.sent_at), "{label}");
        assert_eq!(target.6, Some(seed.completed_at), "{label}");
    }
}

#[tokio::test]
async fn failover_failed_recipient_without_fallback_binding_creates_no_fallback_leg() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("无备用绑定-{suffix}"), now).await;
    insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient,
            suffix: &suffix,
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &format!("unused-{suffix}")).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-no-fallback-{suffix}"),
        now,
    )
    .await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(qq_account)
        .execute(&pool)
        .await
        .expect("停用主账号失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行主 leg 失败");
    assert_eq!(outcome.failed, 1);
    let fallback_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("统计备用 leg 失败");
    assert_eq!(
        fallback_count, 0,
        "失败接收人没有备用绑定时不得创建无目标的备用 leg"
    );
}

#[tokio::test]
async fn failover_fallback_uses_creation_snapshot_after_channel_and_binding_changes() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([16u8; 32]);
    let owner = insert_user(&pool, &format!("{suffix}-snap"), now).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    let wx_old = seed_provider_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("{suffix}-wx-old"),
        now,
    )
    .await;
    let wx_new = seed_provider_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("{suffix}-wx-new"),
        now,
    )
    .await;
    let label_a = format!("旧接收人A-{suffix}");
    let label_b = format!("旧接收人B-{suffix}");
    let recipient_a = insert_recipient(&pool, owner, &label_a, now).await;
    let recipient_b = insert_recipient(&pool, owner, &label_b, now).await;
    let recipient_c = insert_recipient(&pool, owner, &format!("后加接收人C-{suffix}"), now).await;
    for (recipient, suffix_part) in [
        (recipient_a, format!("{suffix}-qq-a")),
        (recipient_b, format!("{suffix}-qq-b")),
    ] {
        insert_binding(&pool, recipient, qq_account, "qq", &suffix_part, now).await;
    }
    let old_wx_a = format!("wx-old-a-{suffix}");
    let old_wx_b = format!("wx-old-b-{suffix}");
    let new_wx_a = format!("wx-new-a-{suffix}");
    let old_cipher_a = encrypt_secret(&old_wx_a, Some(&key));
    let old_cipher_b = encrypt_secret(&old_wx_b, Some(&key));
    let binding_a = insert_binding(
        &pool,
        recipient_a,
        wx_old,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    let binding_b = insert_binding(
        &pool,
        recipient_b,
        wx_old,
        "wechat_ilink",
        &format!("{suffix}-wx-b"),
        now,
    )
    .await;
    for (binding_id, cipher, identity) in [
        (binding_a, old_cipher_a.clone(), old_wx_a.as_str()),
        (binding_b, old_cipher_b.clone(), old_wx_b.as_str()),
    ] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(cipher)
        .bind(hash_token(identity))
        .bind(binding_id)
        .execute(&pool)
        .await
        .expect("更新旧微信绑定身份失败");
    }
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wx_old)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-snap"),
            now,
        },
    )
    .await;
    let logical_b = queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建 B 通道目标失败");
    let logical_a: i64 = sqlx::query_scalar(
        "SELECT id FROM channel_targets WHERE channel_id = ? AND recipient_id = ?",
    )
    .bind(channel_id)
    .bind(recipient_a)
    .fetch_one(&pool)
    .await
    .expect("查询 A 通道目标失败");
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-fallback-snapshot-{suffix}"),
        now,
    )
    .await;
    let snapshot_before: serde_json::Value =
        queries::deliveries::find_fallback_snapshot(&pool, delivery_id)
            .await
            .expect("读取备用快照失败")
            .expect("failover delivery 必须持久化备用快照");
    assert_eq!(
        snapshot_before["delivery_account_id"],
        serde_json::json!(wx_old)
    );
    let snapshot_targets = snapshot_before["targets"]
        .as_array()
        .expect("备用快照缺少 targets");
    assert_eq!(snapshot_targets.len(), 2);

    // 创建后修改通道备用账号、通道目标、接收人名称与绑定身份。
    sqlx::query(
        "UPDATE channel_destinations SET delivery_account_id = ? \
         WHERE channel_id = ? AND provider = 'wechat_ilink'",
    )
    .bind(wx_new)
    .bind(channel_id)
    .execute(&pool)
    .await
    .expect("修改通道备用账号失败");
    queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_c),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("新增 C 通道目标失败");
    for (recipient_id, name) in [
        (recipient_a, format!("新接收人A-{suffix}")),
        (recipient_b, format!("新接收人B-{suffix}")),
    ] {
        sqlx::query("UPDATE recipients SET name = ? WHERE id = ?")
            .bind(name)
            .bind(recipient_id)
            .execute(&pool)
            .await
            .expect("修改接收人名称失败");
    }
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&new_wx_a, Some(&key)))
    .bind(hash_token(&new_wx_a))
    .bind(binding_a)
    .execute(&pool)
    .await
    .expect("轮换 A 微信绑定身份失败");

    let (primary_leg_id, primary_target_ids): (i64, Vec<i64>) = {
        let leg_id: i64 = sqlx::query_scalar(
            "SELECT id FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'primary'",
        )
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询主 leg 失败");
        let target_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
        )
        .bind(leg_id)
        .fetch_all(&pool)
        .await
        .expect("查询主 leg targets 失败");
        (leg_id, target_ids)
    };
    assert_eq!(primary_target_ids.len(), 2);
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(qq_account)
        .execute(&pool)
        .await
        .expect("停用主账号失败");
    let primary_job = DeliveryLegJob::new(
        delivery_id,
        primary_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        primary_target_ids,
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    execute_leg(&state, &primary_job, true)
        .await
        .expect("执行主 leg 失败");

    let fallback_leg: (i64, String, String, i32) = sqlx::query_as(
        "SELECT id, provider, status, target_count FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 leg 失败");
    assert_eq!(fallback_leg.1, "wechat_ilink");
    assert_eq!(fallback_leg.2, "pending");
    assert_eq!(fallback_leg.3, 2);
    let fallback_account: Option<i64> =
        sqlx::query_scalar("SELECT delivery_account_id FROM delivery_legs WHERE id = ?")
            .bind(fallback_leg.0)
            .fetch_one(&pool)
            .await
            .expect("查询备用 leg 账号失败");
    assert_eq!(
        fallback_account,
        Some(wx_old),
        "备用 leg 必须使用创建时快照中的备用账号，而非修改后的通道账号"
    );

    let mut fallback_targets: Vec<FallbackTargetRow> = sqlx::query_as(
        "SELECT recipient_id, recipient_binding_id, channel_target_id, platform_target, \
         target_hash, target_label FROM delivery_leg_targets WHERE delivery_leg_id = ? \
         ORDER BY recipient_id",
    )
    .bind(fallback_leg.0)
    .fetch_all(&pool)
    .await
    .expect("查询备用 targets 失败");
    fallback_targets.sort_by_key(|row| row.0);
    assert_eq!(fallback_targets.len(), 2);
    assert_eq!(fallback_targets[0].0, Some(recipient_a));
    assert_eq!(fallback_targets[0].1, Some(binding_a));
    assert_eq!(fallback_targets[0].2, Some(logical_a));
    assert_eq!(fallback_targets[0].3, old_cipher_a);
    assert_eq!(fallback_targets[0].4, hash_token(&old_wx_a));
    assert_eq!(fallback_targets[0].5, label_a);
    assert_eq!(fallback_targets[1].0, Some(recipient_b));
    assert_eq!(fallback_targets[1].1, Some(binding_b));
    assert_eq!(fallback_targets[1].2, Some(logical_b));
    assert_eq!(fallback_targets[1].3, old_cipher_b);
    assert_eq!(fallback_targets[1].4, hash_token(&old_wx_b));
    assert_eq!(fallback_targets[1].5, label_b);
    let fallback_c_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_leg_targets WHERE delivery_leg_id = ? \
         AND recipient_id = ?",
    )
    .bind(fallback_leg.0)
    .bind(recipient_c)
    .fetch_one(&pool)
    .await
    .expect("统计 C 备用 target 失败");
    assert_eq!(
        fallback_c_count, 0,
        "后加入通道的接收人不应出现在旧 delivery"
    );
    let snapshot_after: serde_json::Value =
        queries::deliveries::find_fallback_snapshot(&pool, delivery_id)
            .await
            .expect("读取修改后的备用快照失败")
            .expect("备用快照不可丢失");
    assert_eq!(snapshot_after, snapshot_before);
    let fallback_job_key =
        qbotmessager::services::queue::leg_dedupe_key(delivery_id, fallback_leg.0);
    sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
        .bind(&fallback_job_key)
        .execute(&pool)
        .await
        .expect("清理备用队列任务失败");
}

#[actix_web::test]
async fn failover_all_success_creates_not_needed_fallback_leg() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([17u8; 32]);
    let owner = insert_user(&pool, &format!("{suffix}-allok"), now).await;
    let mock = MockQq::start();
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置 QQ mock 账号失败");
    let wx_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    let recipient = insert_recipient(&pool, owner, &format!("全成功接收人-{suffix}"), now).await;
    let openid = format!("allok-openid-{suffix}");
    let qq_binding = insert_binding(
        &pool,
        recipient,
        qq_account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&openid, Some(&key)))
    .bind(hash_token(&openid))
    .bind(qq_binding)
    .execute(&pool)
    .await
    .expect("更新 QQ 绑定身份失败");
    let wx_binding = insert_binding(
        &pool,
        recipient,
        wx_account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    let wx_identity = format!("allok-wx-{suffix}");
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&wx_identity, Some(&key)))
    .bind(hash_token(&wx_identity))
    .bind(wx_binding)
    .execute(&pool)
    .await
    .expect("更新微信绑定身份失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wx_account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-allok"),
            now,
        },
    )
    .await;
    let state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(&state, channel_id, &format!("msg-allok-{suffix}"), now).await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询主 leg 失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "业务消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造主 leg 任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行主 leg 失败");
    assert_eq!(
        (outcome.total, outcome.delivered, outcome.failed),
        (1, 1, 0)
    );
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询 delivery 状态失败");
    assert_eq!(delivery_status, "delivered");
    let fallback: (String, String, i32, Option<i64>) = sqlx::query_as(
        "SELECT leg_role, status, target_count, delivery_account_id FROM delivery_legs \
         WHERE delivery_id = ? AND leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询备用 leg 失败");
    assert_eq!(
        fallback,
        (
            "fallback".to_string(),
            "not_needed".to_string(),
            0,
            Some(wx_account)
        )
    );
    let fallback_target_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         WHERE l.delivery_id = ? AND l.leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("统计备用 target 失败");
    assert_eq!(fallback_target_count, 0);
}

#[tokio::test]
async fn alert_state_changes_send_once_and_p2_stays_in_app() {
    let _delivery_guard = DELIVERY_TEST_MUTEX.lock().await;
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    insert_active_admin(&pool, &suffix, now).await;

    let p0 = AlertSignal::new(
        Severity::P0,
        "test_p0",
        format!("test-p0-{suffix}"),
        "P0 测试告警",
        "P0 正文",
        None,
    );
    let fired = record_firing(&pool, &p0, now)
        .await
        .expect("写入 P0 告警失败");
    assert_eq!(fired.transition, AlertTransition::Firing);
    assert!(fired.email_due);

    let calls = Arc::new(AtomicUsize::new(0));
    let report = notify_alert(&pool, &fired, now, |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("发送 P0 告警失败");
    assert!(report.recipients >= 1);
    assert_eq!(report.sent, report.recipients);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let ongoing = record_firing(&pool, &p0, now + Duration::minutes(1))
        .await
        .expect("刷新 P0 告警失败");
    assert_eq!(ongoing.transition, AlertTransition::Ongoing);
    assert!(!ongoing.email_due);
    let duplicate = notify_alert(&pool, &ongoing, now + Duration::minutes(1), |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("重复告警不应发送");
    assert_eq!(duplicate.recipients, 0);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let recovered = record_recovery(&pool, &p0.dedupe_key, now + Duration::minutes(2))
        .await
        .expect("恢复 P0 告警失败")
        .expect("P0 应存在");
    assert_eq!(recovered.transition, AlertTransition::Recovered);
    assert!(recovered.email_due);
    let recovery_report = notify_alert(
        &pool,
        &recovered,
        now + Duration::minutes(2),
        |_, _, _| async { Ok(()) },
    )
    .await
    .expect("发送恢复邮件失败");
    assert_eq!(recovery_report.sent, recovery_report.recipients);
    assert!(
        record_recovery(&pool, &p0.dedupe_key, now + Duration::minutes(3))
            .await
            .expect("重复恢复查询失败")
            .is_none()
    );

    let p2 = AlertSignal::new(
        Severity::P2,
        "test_p2",
        format!("test-p2-{suffix}"),
        "P2 测试告警",
        "P2 正文",
        None,
    );
    let p2_outcome = record_firing(&pool, &p2, now)
        .await
        .expect("写入 P2 告警失败");
    assert!(!p2_outcome.email_due);
    let p2_report = notify_alert(&pool, &p2_outcome, now, |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("P2 不应发送邮件");
    assert_eq!(p2_report.recipients, 0);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let alert: (String, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, last_notified_at FROM system_alerts WHERE dedupe_key = ?")
            .bind(&p0.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取 P0 告警失败");
    assert_eq!(alert.0, "resolved");
    assert!(alert.1.is_some());
}

#[tokio::test]
async fn p1_email_waits_cools_down_and_failure_keeps_alert_firing() {
    let _delivery_guard = DELIVERY_TEST_MUTEX.lock().await;
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    insert_active_admin(&pool, &suffix, now).await;
    let signal = AlertSignal::new(
        Severity::P1,
        "test_p1",
        format!("test-p1-{suffix}"),
        "P1 测试告警",
        "P1 正文",
        None,
    );

    let first = record_firing(&pool, &signal, now)
        .await
        .expect("写入 P1 告警失败");
    assert!(!first.email_due);
    let before_delay = record_firing(&pool, &signal, now + Duration::minutes(14))
        .await
        .expect("刷新 P1 告警失败");
    assert!(!before_delay.email_due);
    let due = record_firing(&pool, &signal, now + Duration::minutes(15))
        .await
        .expect("P1 到达 15 分钟失败");
    assert!(due.email_due);

    let failed = notify_alert(&pool, &due, now + Duration::minutes(15), |_, _, _| async {
        Err(MailError::SendFailed)
    })
    .await
    .expect("邮件失败不应回滚告警");
    assert!(failed.recipients >= 1);
    assert_eq!(failed.failed, failed.recipients);

    let alert: (String, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, last_notified_at FROM system_alerts WHERE dedupe_key = ?")
            .bind(&signal.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取 P1 告警失败");
    assert_eq!(alert.0, "firing");
    assert!(alert.1.is_some(), "失败邮件也应记录尝试时间");

    let cooling = record_firing(&pool, &signal, now + Duration::minutes(44))
        .await
        .expect("刷新 P1 冷却告警失败");
    assert!(!cooling.email_due, "30 分钟冷却内不重复发送");
    let cooled = record_firing(&pool, &signal, now + Duration::minutes(45))
        .await
        .expect("P1 冷却到期失败");
    assert!(cooled.email_due, "冷却 30 分钟后允许再次提醒");

    let recovered = record_recovery(&pool, &signal.dedupe_key, now + Duration::minutes(46))
        .await
        .expect("恢复 P1 告警失败")
        .expect("P1 应存在");
    assert!(!recovered.email_due, "P1 恢复只更新站内状态");
}

#[tokio::test]
async fn alert_sync_raises_once_and_resolves_missing_managed_signal() {
    let _delivery_guard = DELIVERY_TEST_MUTEX.lock().await;
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let signal = AlertSignal::new(
        Severity::P1,
        TYPE_PENDING_BACKLOG,
        format!("alert-sync-{suffix}"),
        "同步判据测试",
        "仅用于验证自动触发与恢复",
        None,
    );

    let raised = sync_alerts(&pool, vec![signal.clone()], now, |_, _, _| async {
        Ok::<(), MailError>(())
    })
    .await
    .expect("同步新消息失败");
    assert_eq!(raised.raised, 1);
    let ongoing = sync_alerts(
        &pool,
        vec![signal.clone()],
        now + Duration::minutes(1),
        |_, _, _| async { Ok::<(), MailError>(()) },
    )
    .await
    .expect("刷新持续告警失败");
    assert_eq!(ongoing.raised, 0);

    let resolved = sync_alerts(
        &pool,
        Vec::new(),
        now + Duration::minutes(2),
        |_, _, _| async { Ok::<(), MailError>(()) },
    )
    .await
    .expect("同步告警恢复失败");
    assert!(resolved.resolved >= 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM system_alerts WHERE dedupe_key = ?")
            .bind(&signal.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取同步告警状态失败");
    assert_eq!(status, "resolved");
}

#[tokio::test]
async fn alert_recipients_include_active_owner_and_admins_exclude_disabled() {
    let _delivery_guard = DELIVERY_TEST_MUTEX.lock().await;
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();

    // 唯一所有者约束：先把其他用例遗留的所有者降为管理员再插入本轮所有者。
    sqlx::query("UPDATE users SET role = 'admin' WHERE role = 'owner'")
        .execute(&pool)
        .await
        .expect("降级既有所有者失败");
    let (_, owner_email) =
        insert_role_user(&pool, &format!("owner-{suffix}"), "owner", "active", now).await;
    let (_, admin_email) =
        insert_role_user(&pool, &format!("admin-{suffix}"), "admin", "active", now).await;
    let (_, disabled_email) = insert_role_user(
        &pool,
        &format!("disabled-admin-{suffix}"),
        "admin",
        "disabled",
        now,
    )
    .await;

    let signal = AlertSignal::new(
        Severity::P0,
        "test_recipients",
        format!("test-recipients-{suffix}"),
        "收件人测试告警",
        "收件人测试正文",
        None,
    );
    let outcome = record_firing(&pool, &signal, now)
        .await
        .expect("写入收件人测试告警失败");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let report = notify_alert(&pool, &outcome, now, move |recipient, _, _| {
        captured.lock().unwrap().push(recipient);
        async { Ok(()) }
    })
    .await
    .expect("发送收件人测试告警失败");
    let recipients = seen.lock().unwrap().clone();
    assert_eq!(report.recipients, recipients.len());
    assert_eq!(report.sent, report.recipients);
    assert!(recipients.contains(&owner_email), "启用所有者应收到告警");
    assert!(recipients.contains(&admin_email), "启用管理员应收到告警");
    assert!(
        !recipients.contains(&disabled_email),
        "停用管理员不应收到告警"
    );
}

#[tokio::test]
async fn alert_collector_reads_accounts_pending_and_delivery_messages() {
    let _delivery_guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let stalled_account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("poller-stalled-{suffix}"),
        now,
    )
    .await;
    let expired_account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("login-expired-{suffix}"),
        now,
    )
    .await;
    for (account_id, label, login_state, last_success_at) in [
        (
            stalled_account,
            "stalled",
            "active",
            Some(now - Duration::minutes(5)),
        ),
        (expired_account, "expired", "login_expired", None),
    ] {
        sqlx::query(
            "INSERT INTO wechat_ilink_accounts \
             (delivery_account_id, ilink_bot_id, bot_token, poller_state, login_state, \
              last_success_poll_at, created_at, updated_at) \
             VALUES (?, ?, 'enc1:bot-token', 'running', ?, ?, ?, ?)",
        )
        .bind(account_id)
        .bind(format!("bot-{label}-{suffix}"))
        .bind(login_state)
        .bind(last_success_at)
        .bind(now - Duration::minutes(10))
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入微信账号健康数据失败");
    }

    let mut fallback_delivery_ids = Vec::new();
    for index in 0..10 {
        let status = if index < 3 { "failed" } else { "delivered" };
        let delivery_id = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
              content_len, status, total_targets, created_at, updated_at, completed_at) \
             VALUES (?, ?, 'single', 'github', 'msg-window', 'push', 1, ?, 1, ?, ?, ?)",
        )
        .bind(owner)
        .bind(format!("msg-window-{index}-{suffix}"))
        .bind(status)
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入窗口 delivery 失败")
        .last_insert_id() as i64;
        if index < 6 {
            fallback_delivery_ids.push(delivery_id);
        }
    }
    for delivery_id in fallback_delivery_ids {
        sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, \
              target_count, created_at, updated_at, completed_at) \
             VALUES (?, ?, 'qq', 'fallback', 'failed', 'queued', 1, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(owner)
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入 fallback leg 失败");
    }

    let wechat_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, total_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'msg-target', 'push', 1, 'partial', 20, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-target-{suffix}"))
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 target delivery 失败")
    .last_insert_id() as i64;
    let wechat_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, target_count, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'wechat_ilink', 'parallel', 'failed', 'queued', 20, ?, ?, ?)",
    )
    .bind(wechat_delivery)
    .bind(owner)
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 leg 失败")
    .last_insert_id() as i64;
    let mut first_target = None;
    for index in 0..20 {
        let target = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
              created_at, updated_at, sent_at, completed_at) \
             VALUES (?, ?, 'recipient', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(wechat_delivery)
        .bind(wechat_leg)
        .bind(format!("target-hash-{index}-{suffix}"))
        .bind(format!("target-{index}"))
        .bind(if index < 3 {
            "delivered_unconfirmed"
        } else {
            "delivered"
        })
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入微信 target 失败")
        .last_insert_id() as i64;
        first_target.get_or_insert(target);
    }
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
          expires_at, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'enc1:pending', ?, ?, 'active', ?, ?)",
    )
    .bind(wechat_delivery)
    .bind(wechat_leg)
    .bind(first_target.expect("至少有一个 target"))
    .bind(now - Duration::minutes(31))
    .bind(now + Duration::hours(1))
    .bind(now - Duration::minutes(31))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入积压 pending 失败");

    let snapshot = collect_snapshot(&pool, &[], now)
        .await
        .expect("采集告警快照失败");
    assert!(snapshot.database_ok);
    assert_eq!(snapshot.expected_workers, 0);
    assert_eq!(snapshot.alive_workers, 0);
    assert_eq!(
        snapshot
            .wechat_accounts
            .iter()
            .find(|account| account.account_id == stalled_account)
            .map(|account| (account.polling, account.login_expired)),
        Some((true, false))
    );
    assert_eq!(
        snapshot
            .wechat_accounts
            .iter()
            .find(|account| account.account_id == expired_account)
            .map(|account| (account.polling, account.login_expired)),
        Some((false, true))
    );
    assert!(
        snapshot
            .oldest_pending_at
            .is_some_and(|oldest| oldest <= now - Duration::minutes(31))
    );
    assert!(snapshot.terminal_deliveries >= 10);
    assert!(snapshot.failed_deliveries >= 3);
    assert!(snapshot.fallback_deliveries >= 6);
    assert!(snapshot.wechat_terminal_targets >= 20);
    assert!(snapshot.wechat_unconfirmed_targets >= 3);

    let not_needed_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, total_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'msg-not-needed', 'push', 1, 'delivered', 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-not-needed-{suffix}"))
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入未使用 fallback 的 delivery 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, \
          target_count, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'wechat_ilink', 'fallback', 'not_needed', 'queued', 0, ?, ?, ?)",
    )
    .bind(not_needed_delivery)
    .bind(owner)
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 not_needed fallback leg 失败");
    let after_not_needed = collect_snapshot(&pool, &[], now)
        .await
        .expect("采集 not_needed 快照失败");
    assert_eq!(
        after_not_needed.fallback_deliveries, snapshot.fallback_deliveries,
        "not_needed fallback 不应计入使用率"
    );

    let types = evaluate_snapshot(&snapshot, now)
        .into_iter()
        .map(|signal| signal.alert_type)
        .collect::<Vec<_>>();
    assert!(types.contains(&TYPE_LOGIN_EXPIRED.to_string()));
    assert!(types.contains(&TYPE_POLLER_STALLED.to_string()));
    assert!(types.contains(&TYPE_PENDING_BACKLOG.to_string()));
}

/// QQ 分享链接与发消息共用账号级限流器：连续两次生成必须经过最小发送间隔。
#[actix_web::test]
async fn qq_binding_share_link_respects_account_rate_limiter() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([13u8; 32]);
    let owner = insert_user(&pool, &format!("{suffix}-qqlink"), now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let state = make_app_state(&pool, &key).await;
    let mock = MockQq::start();
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let account = identity::create_account(
        &state,
        ctx,
        NewAccount {
            name: &format!("分享链接账号-{suffix}"),
            provider: Some("qq"),
            enabled: true,
            qq_appid: Some(&format!("sharelink-{suffix}")),
            qq_app_secret: Some("share-secret"),
            qq_host: Some("https://api.bot.qq.com"),
        },
    )
    .await
    .expect("创建 QQ 投递账号失败");
    sqlx::query("UPDATE qq_accounts SET qq_host = ? WHERE delivery_account_id = ?")
        .bind(&mock.base_url)
        .bind(account.account.id)
        .execute(&pool)
        .await
        .expect("配置 QQ mock 地址失败");
    let first_recipient =
        identity::create_recipient(&state, ctx, &format!("分享链接 A-{suffix}"), true)
            .await
            .expect("创建接收人 A 失败");
    let second_recipient =
        identity::create_recipient(&state, ctx, &format!("分享链接 B-{suffix}"), true)
            .await
            .expect("创建接收人 B 失败");

    let started = std::time::Instant::now();
    let first = identity::create_binding_session(
        &state,
        ctx,
        first_recipient.recipient.id,
        "qq",
        account.account.id,
    )
    .await
    .expect("创建第一个 QQ 绑定会话失败");
    assert!(
        first
            .url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
    );
    let second = identity::create_binding_session(
        &state,
        ctx,
        second_recipient.recipient.id,
        "qq",
        account.account.id,
    )
    .await
    .expect("创建第二个 QQ 绑定会话失败");
    assert!(second.url.is_some());
    let elapsed = started.elapsed();
    // 默认最小发送间隔 0.21s；未接入限流时两次本地请求通常远小于 150ms。
    assert!(
        elapsed >= StdDuration::from_millis(150),
        "连续生成分享链接未经过账号限流：{elapsed:?}"
    );
    let link_calls = mock
        .calls()
        .into_iter()
        .filter(|call| call.target == "generate_url_link")
        .count();
    assert_eq!(link_calls, 2);
}

async fn fault_pool_with_short_lock_wait() -> MySqlPool {
    MySqlPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(StdDuration::from_secs(15))
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET SESSION lock_wait_timeout = 1")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&database_url())
        .await
        .expect("连接故障注入测试池失败")
}

async fn acquire_table_lock(lock_sql: &'static str) -> MySqlConnection {
    let mut conn = MySqlConnection::connect(&database_url())
        .await
        .expect("连接锁持有连接失败");
    sqlx::raw_sql(lock_sql)
        .execute(&mut conn)
        .await
        .expect("锁定故障注入表失败");
    conn
}

async fn release_table_lock(mut conn: MySqlConnection) {
    sqlx::raw_sql("UNLOCK TABLES")
        .execute(&mut conn)
        .await
        .expect("释放故障注入表锁失败");
    conn.close().await.expect("关闭锁持有连接失败");
}

async fn assert_target_pending_without_attempts(pool: &MySqlPool, target_id: i64) {
    let target: FaultTargetRow = sqlx::query_as(
        "SELECT status, attempts, error_code, error_message, provider_request_id, \
                sent_at, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(pool)
    .await
    .expect("查询故障后 target 失败");
    assert_eq!(
        target,
        ("pending".to_string(), 0, None, None, None, None, None),
        "prepare_sender 数据库失败不得把 target 标记成功或消耗发送尝试"
    );
}

async fn assert_leg_attempt_recorded_without_aggregation(pool: &MySqlPool, leg_id: i64) {
    let leg: (String, i32, Option<NaiveDateTime>, Option<String>) = sqlx::query_as(
        "SELECT status, attempt_count, started_at, error_code FROM delivery_legs WHERE id = ?",
    )
    .bind(leg_id)
    .fetch_one(pool)
    .await
    .expect("查询故障后 leg 失败");
    assert_eq!(
        leg.0, "running",
        "prepare_sender 数据库失败后 leg 保持运行态等待重试"
    );
    assert_eq!(leg.1, 1, "mark_running 已记录本次队列尝试");
    assert!(leg.2.is_some(), "mark_running 应写入 started_at");
    assert_eq!(leg.3, None, "数据库异常不应写入终态 error_code");
}

#[tokio::test]
async fn prepare_sender_qq_database_failure_is_retryable_without_target_success() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([21u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind("https://api.bot.qq.com")
    .bind(account)
    .execute(&pool)
    .await
    .expect("配置 QQ 故障测试账号失败");
    let recipient = insert_recipient(&pool, owner, &format!("故障 QQ 接收人-{suffix}"), now).await;
    let openid = format!("fault-qq-openid-{suffix}");
    let binding = insert_binding(
        &pool,
        recipient,
        account,
        "qq",
        &format!("{suffix}-qq"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&openid, Some(&key)))
    .bind(hash_token(&openid))
    .bind(binding)
    .execute(&pool)
    .await
    .expect("更新 QQ 故障测试绑定失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("qq", account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-fault"),
            now,
        },
    )
    .await;
    let setup_state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &setup_state,
        channel_id,
        &format!("msg-qq-fault-{suffix}"),
        now,
    )
    .await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询 QQ 故障 target 失败");
    let delivery_before: (
        String,
        i32,
        i32,
        i32,
        i32,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets, \
                expired_targets, completed_at, updated_at FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取 QQ 故障前 delivery 失败");

    let fault_pool = fault_pool_with_short_lock_wait().await;
    let fault_state = make_app_state(&fault_pool, &key).await;
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::Qq,
        account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "故障注入".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造 QQ 故障任务失败");

    let lock_conn = acquire_table_lock("LOCK TABLES qq_accounts WRITE").await;
    let err = execute_leg(&fault_state, &job, false)
        .await
        .expect_err("prepare_sender 查询 QQ 账号遇到数据库锁等待超时应返回错误");
    release_table_lock(lock_conn).await;
    let RunError::Database(sqlx::Error::Database(db_err)) = &err else {
        panic!("期望 RunError::Database，实际 {err:?}");
    };
    assert_eq!(
        db_err
            .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
            .map(sqlx::mysql::MySqlDatabaseError::number),
        Some(1205),
        "应触发数据库锁等待超时而非其他失败：{err:?}"
    );
    assert_target_pending_without_attempts(&pool, target_id).await;
    assert_leg_attempt_recorded_without_aggregation(&pool, leg_id).await;
    let delivery_after: (
        String,
        i32,
        i32,
        i32,
        i32,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets, \
                expired_targets, completed_at, updated_at FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取 QQ 故障后 delivery 失败");
    assert_eq!(
        delivery_after, delivery_before,
        "prepare_sender 数据库异常不得聚合或终结 delivery"
    );
}

#[tokio::test]
async fn worker_wechat_prepare_sender_database_failure_is_retryable() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([22u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET bot_token = ?, ilink_user_id = ?, login_state = 'active' \
         WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("bot-token", Some(&key)))
    .bind(encrypt_secret("ilink-user", Some(&key)))
    .bind(account)
    .execute(&pool)
    .await
    .expect("配置微信故障测试账号失败");
    let recipient = insert_recipient(&pool, owner, &format!("故障微信接收人-{suffix}"), now).await;
    let wechat_user = format!("fault-wx-user-{suffix}");
    let binding = insert_binding(
        &pool,
        recipient,
        account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ?, \
         context_token = ?, context_token_hash = ?, context_token_captured_at = ? WHERE id = ?",
    )
    .bind(encrypt_secret(&wechat_user, Some(&key)))
    .bind(hash_token(&wechat_user))
    .bind(encrypt_secret("context-token", Some(&key)))
    .bind(hash_token("context-token"))
    .bind(now)
    .bind(binding)
    .execute(&pool)
    .await
    .expect("更新微信故障测试绑定失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("wechat_ilink", account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-fault"),
            now,
        },
    )
    .await;
    let setup_state = make_app_state(&pool, &key).await;
    let delivery_id = ingest_message(
        &setup_state,
        channel_id,
        &format!("msg-wx-fault-{suffix}"),
        now,
    )
    .await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询微信故障 target 失败");
    let fault_pool = fault_pool_with_short_lock_wait().await;
    let fault_state = make_app_state(&fault_pool, &key).await;
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::WechatIlink,
        account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "故障注入".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造微信故障任务失败");

    let lock_conn = acquire_table_lock("LOCK TABLES wechat_ilink_accounts WRITE").await;
    let err = qbotmessager::worker::push_delivery_leg(
        job,
        apalis::prelude::Data(fault_state.clone()),
        apalis::prelude::Attempt::new_with_value(1),
    )
    .await
    .expect_err("worker 应把 prepare_sender 数据库故障作为可重试错误返回");
    release_table_lock(lock_conn).await;
    let text = err.to_string();
    assert!(
        text.contains("执行投递 leg 失败"),
        "worker 错误应来自 execute_leg 传播：{text}"
    );
    assert!(
        text.contains("Lock wait timeout") || text.contains("1205"),
        "应触发数据库锁等待超时而非其他失败：{text}"
    );
    assert_target_pending_without_attempts(&pool, target_id).await;
    assert_leg_attempt_recorded_without_aggregation(&pool, leg_id).await;
    let pending_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("统计故障后待补发记录失败");
    assert_eq!(pending_count, 0, "prepare_sender 失败不得暂存待补发正文");
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询微信故障后 delivery 状态失败");
    assert_eq!(delivery_status, "pending");
}

#[test]
fn qq_send_outcome_extracts_provider_request_id_from_supported_fields() {
    let target = QqTarget::user("user-1");
    for (body, expected) in [
        (serde_json::json!({"id": "  msg-1  "}), Some("msg-1")),
        (serde_json::json!({"id": 42}), Some("42")),
        (serde_json::json!({"message_id": "mid-2"}), Some("mid-2")),
        (serde_json::json!({"msg_id": 7}), Some("7")),
        (serde_json::json!({"id": "   "}), None),
        (serde_json::json!({}), None),
    ] {
        let outcome = qq_send_outcome(Ok(body.clone()), &target);
        assert!(
            matches!(outcome, ProviderSendOutcome::Delivered { .. }),
            "成功响应必须映射为送达：{body}"
        );
        assert!(outcome.is_delivered(), "{body}");
        assert_eq!(
            outcome.provider_request_id(),
            expected,
            "响应字段提取不符：{body}"
        );
    }
}

#[tokio::test]
async fn wechat_provider_request_id_is_persisted_on_success_and_null_on_failure() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([23u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock = MockWechatSend::start();
    let http = wechat_mock_http_client(&mock);
    let state = make_app_state_with_http(&pool, &key, http).await;
    let account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET bot_token = ?, ilink_user_id = ?, login_state = 'active', \
         base_url = 'https://ilinkai.weixin.qq.com' WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("bot-token", Some(&key)))
    .bind(encrypt_secret("ilink-user", Some(&key)))
    .bind(account)
    .execute(&pool)
    .await
    .expect("配置微信发送账号失败");
    let recipient = insert_recipient(&pool, owner, &format!("微信发送接收人-{suffix}"), now).await;
    let wechat_user = format!("wx-provider-user-{suffix}");
    let binding = insert_binding(
        &pool,
        recipient,
        account,
        "wechat_ilink",
        &format!("{suffix}-wx"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ?, \
         context_token = ?, context_token_hash = ?, context_token_captured_at = ?, \
         context_token_stale_at = NULL WHERE id = ?",
    )
    .bind(encrypt_secret(&wechat_user, Some(&key)))
    .bind(hash_token(&wechat_user))
    .bind(encrypt_secret("context-token", Some(&key)))
    .bind(hash_token("context-token"))
    .bind(now)
    .bind(binding)
    .execute(&pool)
    .await
    .expect("更新微信发送绑定失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "single",
            primary_provider: None,
            destinations: &[("wechat_ilink", account)],
            recipient_id: recipient,
            suffix: &format!("{suffix}-wxsend"),
            now,
        },
    )
    .await;

    mock.push_response(
        200,
        serde_json::json!({"ret": 0, "message_id": " wx-msg-1 "}),
    );
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-wx-provider-ok-{suffix}"),
        now,
    )
    .await;
    let (leg_id, target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询微信成功 target 失败");
    let job = DeliveryLegJob::new(
        delivery_id,
        leg_id,
        Provider::WechatIlink,
        account,
        owner,
        vec![target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "成功消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造微信成功任务失败");
    let outcome = execute_leg(&state, &job, true)
        .await
        .expect("执行微信成功任务失败");
    assert_eq!(
        (outcome.total, outcome.delivered, outcome.failed),
        (1, 1, 0)
    );
    let target: (String, Option<String>, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, provider_request_id, attempts, completed_at \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(target_id)
    .fetch_one(&pool)
    .await
    .expect("查询微信成功 target 失败");
    assert_eq!(target.0, "delivered");
    assert_eq!(
        target.1.as_deref(),
        Some("wx-msg-1"),
        "微信 provider_request_id 必须持久化并去除首尾空白"
    );
    assert_eq!(target.2, 1);
    assert!(target.3.is_some());
    let delivery_status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .fetch_one(&pool)
        .await
        .expect("查询微信成功 delivery 状态失败");
    assert_eq!(delivery_status, "delivered");

    mock.push_response(500, serde_json::json!({"message": "mock send failure"}));
    let failed_delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-wx-provider-fail-{suffix}"),
        now,
    )
    .await;
    let (failed_leg_id, failed_target_id): (i64, i64) = sqlx::query_as(
        "SELECT l.id, t.id FROM delivery_legs l \
         JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id WHERE l.delivery_id = ?",
    )
    .bind(failed_delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询微信失败 target 失败");
    let failed_job = DeliveryLegJob::new(
        failed_delivery_id,
        failed_leg_id,
        Provider::WechatIlink,
        account,
        owner,
        vec![failed_target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "失败消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造微信失败任务失败");
    let failed_outcome = execute_leg(&state, &failed_job, true)
        .await
        .expect("执行微信失败任务失败");
    assert_eq!(
        (
            failed_outcome.total,
            failed_outcome.delivered,
            failed_outcome.failed
        ),
        (1, 0, 1)
    );
    let failed_target: (String, Option<String>, Option<String>, i32) = sqlx::query_as(
        "SELECT status, provider_request_id, error_code, attempts \
         FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(failed_target_id)
    .fetch_one(&pool)
    .await
    .expect("查询微信失败 target 失败");
    assert_eq!(failed_target.0, "failed");
    assert_eq!(
        failed_target.1, None,
        "发送失败时 provider_request_id 必须为空"
    );
    assert_eq!(failed_target.2.as_deref(), Some("Server"));
    assert_eq!(failed_target.3, 1);

    let calls = mock.calls();
    assert_eq!(calls.len(), 2, "成功与失败各应真实调用一次发送接口");
    assert_eq!(
        calls[0]["msg"]["to_user_id"],
        serde_json::json!(wechat_user)
    );
    assert_eq!(
        calls[0]["msg"]["item_list"][0]["text_item"]["text"],
        serde_json::json!("成功消息")
    );
    assert_eq!(
        calls[1]["msg"]["to_user_id"],
        serde_json::json!(wechat_user)
    );
    assert_eq!(
        calls[1]["msg"]["item_list"][0]["text_item"]["text"],
        serde_json::json!("失败消息")
    );
    for (delivery_id, leg_id) in [(delivery_id, leg_id), (failed_delivery_id, failed_leg_id)] {
        sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(qbotmessager::services::queue::leg_dedupe_key(
                delivery_id,
                leg_id,
            ))
            .execute(&pool)
            .await
            .expect("清理微信 provider_request_id 测试队列任务失败");
    }
}

#[actix_web::test]
async fn failover_mixed_recipients_executes_fallback_and_retries_only_remaining_target() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([24u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let mock_qq = MockQq::start();
    let mock_wechat = MockWechatSend::start();
    let http = wechat_mock_http_client(&mock_wechat);
    let state = make_app_state_with_http(&pool, &key, http).await;
    let qq_account = seed_provider_account(&pool, owner, "qq", &format!("{suffix}-qq"), now).await;
    sqlx::query(
        "UPDATE qq_accounts SET qq_app_secret = ?, qq_host = ? WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("qq-secret", Some(&key)))
    .bind(&mock_qq.base_url)
    .bind(qq_account)
    .execute(&pool)
    .await
    .expect("配置转投 QQ 账号失败");
    let wechat_account =
        seed_provider_account(&pool, owner, "wechat_ilink", &format!("{suffix}-wx"), now).await;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET bot_token = ?, ilink_user_id = ?, login_state = 'active', \
         base_url = 'https://ilinkai.weixin.qq.com' WHERE delivery_account_id = ?",
    )
    .bind(encrypt_secret("bot-token", Some(&key)))
    .bind(encrypt_secret("ilink-user", Some(&key)))
    .bind(wechat_account)
    .execute(&pool)
    .await
    .expect("配置转投微信账号失败");
    let recipient_a = insert_recipient(&pool, owner, &format!("混合转投 A-{suffix}"), now).await;
    let recipient_b = insert_recipient(&pool, owner, &format!("混合转投 B-{suffix}"), now).await;
    let qq_openid_a = format!("mixed-qq-a-{suffix}");
    let qq_openid_b = format!("mixed-qq-b-{suffix}");
    let qq_binding_a = insert_binding(
        &pool,
        recipient_a,
        qq_account,
        "qq",
        &format!("{suffix}-qq-a"),
        now,
    )
    .await;
    let qq_binding_b = insert_binding(
        &pool,
        recipient_b,
        qq_account,
        "qq",
        &format!("{suffix}-qq-b"),
        now,
    )
    .await;
    for (binding_id, openid) in [(&qq_binding_a, &qq_openid_a), (&qq_binding_b, &qq_openid_b)] {
        sqlx::query(
            "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ? \
             WHERE id = ?",
        )
        .bind(encrypt_secret(openid, Some(&key)))
        .bind(hash_token(openid))
        .bind(*binding_id)
        .execute(&pool)
        .await
        .expect("更新转投 QQ 绑定失败");
    }
    let wechat_user_a = format!("mixed-wx-a-{suffix}");
    let wechat_binding_a = insert_binding(
        &pool,
        recipient_a,
        wechat_account,
        "wechat_ilink",
        &format!("{suffix}-wx-a"),
        now,
    )
    .await;
    sqlx::query(
        "UPDATE recipient_bindings SET platform_user_id = ?, platform_user_hash = ?, \
         context_token = ?, context_token_hash = ?, context_token_captured_at = ?, \
         context_token_stale_at = NULL WHERE id = ?",
    )
    .bind(encrypt_secret(&wechat_user_a, Some(&key)))
    .bind(hash_token(&wechat_user_a))
    .bind(encrypt_secret("mixed-context-token", Some(&key)))
    .bind(hash_token("mixed-context-token"))
    .bind(now)
    .bind(wechat_binding_a)
    .execute(&pool)
    .await
    .expect("更新转投微信绑定失败");
    let channel_id = insert_channel(
        &pool,
        ChannelSeed {
            owner_user_id: owner,
            mode: "failover",
            primary_provider: Some("qq"),
            destinations: &[("qq", qq_account), ("wechat_ilink", wechat_account)],
            recipient_id: recipient_a,
            suffix: &format!("{suffix}-mixed"),
            now,
        },
    )
    .await;
    queries::channel_targets::insert(
        &pool,
        &queries::channel_targets::NewChannelTarget {
            channel_id,
            provider: "both",
            target_kind: "recipient",
            recipient_id: Some(recipient_b),
            qq_group_openid: None,
            created_at: now,
        },
    )
    .await
    .expect("创建 B 通道目标失败");
    let delivery_id = ingest_message(
        &state,
        channel_id,
        &format!("msg-mixed-failover-{suffix}"),
        now,
    )
    .await;
    let primary_leg_id: i64 = sqlx::query_scalar(
        "SELECT id FROM delivery_legs WHERE delivery_id = ? AND leg_role = 'primary'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询混合转投主 leg 失败");
    let primary_targets: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
        "SELECT id, recipient_id, target_hash FROM delivery_leg_targets \
         WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询混合转投主 target 失败");
    assert_eq!(primary_targets.len(), 2);
    let mut primary_target_a = 0;
    let mut primary_target_b = 0;
    let mut qq_hash_b = String::new();
    for (target_id, recipient, hash) in &primary_targets {
        if *recipient == Some(recipient_a) {
            primary_target_a = *target_id;
        } else if *recipient == Some(recipient_b) {
            primary_target_b = *target_id;
            qq_hash_b = hash.clone();
        }
    }
    assert!(primary_target_a > 0 && primary_target_b > 0);
    assert_eq!(qq_hash_b, hash_token(&qq_openid_b));

    mock_qq.fail(&format!("user:{qq_openid_a}"));
    mock_qq.fail(&format!("user:{qq_openid_b}"));
    let primary_job = DeliveryLegJob::new(
        delivery_id,
        primary_leg_id,
        Provider::Qq,
        qq_account,
        owner,
        vec![primary_target_a, primary_target_b],
        RenderedLegContent {
            msg_type: 0,
            content: "混合转投消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造混合转投主任务失败");
    let primary_outcome = execute_leg(&state, &primary_job, true)
        .await
        .expect("执行混合转投主 leg 失败");
    assert_eq!(
        (
            primary_outcome.total,
            primary_outcome.delivered,
            primary_outcome.failed,
            primary_outcome.pending
        ),
        (2, 0, 1, 1),
        "A 应等待备用 leg，B 应终态失败"
    );
    let primary_target_statuses: Vec<(Option<i64>, String)> = sqlx::query_as(
        "SELECT recipient_id, status FROM delivery_leg_targets \
         WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(primary_leg_id)
    .fetch_all(&pool)
    .await
    .expect("查询混合转投主 target 状态失败");
    assert_eq!(
        primary_target_statuses,
        vec![
            (Some(recipient_a), "failed".to_string()),
            (Some(recipient_b), "failed".to_string())
        ]
    );
    let fallback: (i64, String, i64, i64, String) = sqlx::query_as(
        "SELECT l.id, l.provider, l.delivery_account_id, t.id, t.status \
         FROM delivery_legs l JOIN delivery_leg_targets t ON t.delivery_leg_id = l.id \
         WHERE l.delivery_id = ? AND l.leg_role = 'fallback'",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询混合转投备用 leg 失败");
    assert_eq!(
        fallback,
        (
            fallback.0,
            "wechat_ilink".to_string(),
            wechat_account,
            fallback.3,
            "pending".to_string()
        )
    );
    let (fallback_leg_id, fallback_target_id) = (fallback.0, fallback.3);
    let fallback_recipient: Option<i64> =
        sqlx::query_scalar("SELECT recipient_id FROM delivery_leg_targets WHERE id = ?")
            .bind(fallback_target_id)
            .fetch_one(&pool)
            .await
            .expect("查询备用 target 接收人失败");
    assert_eq!(fallback_recipient, Some(recipient_a));
    let fallback_job_key =
        qbotmessager::services::queue::leg_dedupe_key(delivery_id, fallback_leg_id);

    mock_wechat.push_response(
        200,
        serde_json::json!({"ret": 0, "message_id": "wx-fallback-a"}),
    );
    let fallback_job = DeliveryLegJob::new(
        delivery_id,
        fallback_leg_id,
        Provider::WechatIlink,
        wechat_account,
        owner,
        vec![fallback_target_id],
        RenderedLegContent {
            msg_type: 0,
            content: "混合转投消息".to_string(),
            markdown: None,
        },
        now.and_utc().timestamp(),
    )
    .expect("构造混合转投备用任务失败");
    let fallback_outcome = execute_leg(&state, &fallback_job, true)
        .await
        .expect("执行混合转投备用 leg 失败");
    assert_eq!(
        (
            fallback_outcome.total,
            fallback_outcome.delivered,
            fallback_outcome.failed
        ),
        (2, 1, 1),
        "failover 组汇总应包含 A 的备用送达与 B 的主 leg 失败"
    );
    let fallback_target: (String, Option<String>) =
        sqlx::query_as("SELECT status, provider_request_id FROM delivery_leg_targets WHERE id = ?")
            .bind(fallback_target_id)
            .fetch_one(&pool)
            .await
            .expect("查询备用 target 结果失败");
    assert_eq!(
        fallback_target,
        ("delivered".to_string(), Some("wx-fallback-a".to_string()))
    );
    let source_delivery: (String, i32, i32, i32, i32) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets, pending_targets \
         FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询来源 delivery 失败");
    assert_eq!(
        source_delivery,
        ("partial".to_string(), 2, 1, 1, 0),
        "A 备用送达后来源 delivery 应部分成功"
    );
    let qq_target_a = format!("user:{qq_openid_a}");
    let qq_target_b = format!("user:{qq_openid_b}");
    let qq_calls = mock_qq.calls();
    let calls_a_before = qq_calls
        .iter()
        .filter(|call| call.target == qq_target_a)
        .count();
    let calls_b_before = qq_calls
        .iter()
        .filter(|call| call.target == qq_target_b)
        .count();
    assert!(calls_a_before >= 1 && calls_b_before >= 1);
    assert_eq!(
        qq_calls.len(),
        calls_a_before + calls_b_before,
        "主 leg 只应尝试发送 A 与 B"
    );
    let wechat_calls = mock_wechat.calls();
    assert_eq!(wechat_calls.len(), 1);
    assert_eq!(
        wechat_calls[0]["msg"]["to_user_id"],
        serde_json::json!(wechat_user_a)
    );

    let user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询用户失败")
        .expect("用户不存在");
    let token = sessions::create_session(&pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure),
    )
    .await;
    let retry_key = format!("retry-mixed-{suffix}");
    let reply = actix_web::test::TestRequest::post()
        .uri(&format!("/api/deliveries/{delivery_id}/retry"))
        .insert_header(("Cookie", format!("sid={token}")))
        .set_json(serde_json::json!({"retry_idempotency_key": retry_key}))
        .send_request(&app)
        .await;
    assert_eq!(reply.status(), actix_web::http::StatusCode::CREATED);
    let reply_body: serde_json::Value = actix_web::test::read_body_json(reply).await;
    let retry_id = reply_body["id"].as_i64().expect("缺少重试 delivery ID");
    let retry_delivery: (i32, String) =
        sqlx::query_as("SELECT total_targets, status FROM deliveries WHERE id = ?")
            .bind(retry_id)
            .fetch_one(&pool)
            .await
            .expect("查询重试 delivery 失败");
    assert_eq!(
        retry_delivery,
        (1, "pending".to_string()),
        "手动重试只能复制未被备用 leg 送达的 B"
    );
    let retry_legs: Vec<(i64, String, String, i32, String)> = sqlx::query_as(
        "SELECT id, provider, leg_role, target_count, dispatch_state \
         FROM delivery_legs WHERE delivery_id = ? ORDER BY id",
    )
    .bind(retry_id)
    .fetch_all(&pool)
    .await
    .expect("查询重试 legs 失败");
    assert_eq!(retry_legs.len(), 1);
    let (retry_leg_id, retry_provider, retry_role, retry_target_count, retry_dispatch) =
        &retry_legs[0];
    assert_eq!(retry_provider, "qq");
    assert_eq!(retry_role, "primary");
    assert_eq!(*retry_target_count, 1);
    assert_eq!(retry_dispatch, "queued");
    let retry_targets: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
        "SELECT id, recipient_id, target_hash FROM delivery_leg_targets \
         WHERE delivery_id = ? ORDER BY id",
    )
    .bind(retry_id)
    .fetch_all(&pool)
    .await
    .expect("查询重试 targets 失败");
    assert_eq!(
        retry_targets,
        vec![(retry_targets[0].0, Some(recipient_b), qq_hash_b)],
        "重试 target 必须是未被备用送达的 B 并保留原目标哈希"
    );
    let retry_target_id = retry_targets[0].0;
    let retry_job_key = qbotmessager::services::queue::leg_dedupe_key(retry_id, *retry_leg_id);
    let job_bytes: Vec<u8> =
        sqlx::query_scalar("SELECT job FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(&retry_job_key)
            .fetch_one(&pool)
            .await
            .expect("读取重试队列任务失败");
    let retry_job: DeliveryLegJob =
        serde_json::from_slice(&job_bytes).expect("重试队列任务必须是 DeliveryLegJob");
    assert_eq!(retry_job.delivery_id, retry_id);
    assert_eq!(retry_job.provider, Provider::Qq);
    assert_eq!(retry_job.target_ids, vec![retry_target_id]);

    mock_qq.clear_failures();
    let retry_outcome = execute_leg(&state, &retry_job, true)
        .await
        .expect("执行重试任务失败");
    assert_eq!(
        (
            retry_outcome.total,
            retry_outcome.delivered,
            retry_outcome.failed
        ),
        (1, 1, 0)
    );
    let retry_target: (String, Option<String>) =
        sqlx::query_as("SELECT status, provider_request_id FROM delivery_leg_targets WHERE id = ?")
            .bind(retry_target_id)
            .fetch_one(&pool)
            .await
            .expect("查询重试 target 结果失败");
    assert_eq!(
        retry_target,
        ("delivered".to_string(), Some("msg-stub".to_string()))
    );
    let retry_final: (String, i32, i32) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets FROM deliveries WHERE id = ?",
    )
    .bind(retry_id)
    .fetch_one(&pool)
    .await
    .expect("查询重试 delivery 最终状态失败");
    assert_eq!(retry_final, ("delivered".to_string(), 1, 1));

    let qq_calls = mock_qq.calls();
    let calls_a = qq_calls
        .iter()
        .filter(|call| call.target == qq_target_a)
        .count();
    let calls_b = qq_calls
        .iter()
        .filter(|call| call.target == qq_target_b)
        .count();
    assert_eq!(calls_a, calls_a_before, "已被备用 leg 送达的 A 不得重发 QQ");
    assert_eq!(calls_b, calls_b_before + 1, "B 应在重试时被再次发送并成功");
    assert_eq!(
        mock_wechat.calls().len(),
        1,
        "重试阶段不得再次调用微信备用发送"
    );
    let source_after_retry: (String, i32, i32, i32) = sqlx::query_as(
        "SELECT status, total_targets, delivered_targets, failed_targets FROM deliveries WHERE id = ?",
    )
    .bind(delivery_id)
    .fetch_one(&pool)
    .await
    .expect("查询来源 delivery 最终状态失败");
    assert_eq!(
        source_after_retry,
        ("partial".to_string(), 2, 1, 1),
        "重试成功不改变来源 delivery 汇总"
    );
    let primary_job_key =
        qbotmessager::services::queue::leg_dedupe_key(delivery_id, primary_leg_id);
    for key in [primary_job_key, fallback_job_key, retry_job_key] {
        sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
            .bind(key)
            .execute(&pool)
            .await
            .expect("清理转投测试队列任务失败");
    }
}

#[actix_web::test]
async fn stats_rates_handle_zero_denominator_and_all_failure_with_fallback() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let state = make_app_state(&pool, "unused-key").await;
    let app = actix_web::test::init_service(
        actix_web::App::new()
            .app_data(actix_web::web::Data::from(state.clone()))
            .configure(qbotmessager::api::configure),
    )
    .await;

    let zero_owner = insert_user(&pool, &format!("{suffix}-zero"), now).await;
    let zero_user = queries::users::find_by_id(&pool, zero_owner)
        .await
        .expect("查询零统计用户失败")
        .expect("零统计用户不存在");
    let zero_token = sessions::create_session(&pool, &zero_user, 72, None, None)
        .await
        .expect("创建零统计会话失败");
    let zero_reply = actix_web::test::TestRequest::get()
        .uri("/api/stats")
        .insert_header(("Cookie", format!("sid={zero_token}")))
        .send_request(&app)
        .await;
    assert_eq!(zero_reply.status(), actix_web::http::StatusCode::OK);
    let zero_stats: serde_json::Value = actix_web::test::read_body_json(zero_reply).await;
    assert_eq!(zero_stats["scope"], serde_json::json!("mine"));
    assert_eq!(zero_stats["today"]["total"], serde_json::json!(0));
    assert_eq!(zero_stats["today"]["success"], serde_json::json!(0));
    assert_eq!(zero_stats["success_rate"], serde_json::json!(0.0));
    assert_eq!(zero_stats["business"]["total"], serde_json::json!(0));
    assert_eq!(
        zero_stats["business"]["success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(zero_stats["operations"]["legs_total"], serde_json::json!(0));
    assert_eq!(
        zero_stats["operations"]["legs_success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        zero_stats["operations"]["targets_total"],
        serde_json::json!(0)
    );
    assert_eq!(
        zero_stats["operations"]["targets_success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        zero_stats["operations"]["fallback_count"],
        serde_json::json!(0)
    );
    assert_eq!(
        zero_stats["operations"]["fallback_succeeded"],
        serde_json::json!(0)
    );
    assert_eq!(
        zero_stats["operations"]["fallback_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        zero_stats["operations"]["unconfirmed_count"],
        serde_json::json!(0)
    );
    assert_eq!(
        zero_stats["operations"]["unconfirmed_rate"],
        serde_json::json!(0.0)
    );

    let fail_owner = insert_user(&pool, &format!("{suffix}-fail"), now).await;
    let fail_user = queries::users::find_by_id(&pool, fail_owner)
        .await
        .expect("查询全失败统计用户失败")
        .expect("全失败统计用户不存在");
    let fail_token = sessions::create_session(&pool, &fail_user, 72, None, None)
        .await
        .expect("创建全失败统计会话失败");
    let account = seed_provider_account(&pool, fail_owner, "qq", &suffix, now).await;
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, primary_provider, hook_type, push_source, \
          source_msgtype, content_text, content_len, status, total_targets, delivered_targets, \
          failed_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'failover', 'qq', 'github', '统计来源', 'push', '统计消息', 4, 'failed', \
                 1, 0, 1, ?, ?, ?)",
    )
    .bind(fail_owner)
    .bind(format!("msg-stats-fail-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入全失败统计 delivery 失败")
    .last_insert_id() as i64;
    let primary_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, failed_targets, error_code, error_message, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'qq', ?, 'primary', 'failed', 'queued', 1, 1, '500', '主 provider 失败', \
                 ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(fail_owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入统计主 leg 失败")
    .last_insert_id() as i64;
    let fallback_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, target_count, \
          failed_targets, error_code, error_message, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'wechat_ilink', 'fallback', 'failed', 'queued', 1, 1, 'Server', \
                 '备用 provider 失败', ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(fail_owner)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入统计备用 leg 失败")
    .last_insert_id() as i64;
    for (leg_id, label) in [(&primary_leg, "primary"), (&fallback_leg, "fallback")] {
        sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
              attempts, error_code, error_message, created_at, updated_at, completed_at) \
             VALUES (?, ?, 'recipient', ?, ?, 'failed', 1, '500', '目标发送失败', ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(*leg_id)
        .bind(format!("stats-target-{label}-{suffix}"))
        .bind(format!("统计目标-{label}"))
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入统计失败 target 失败");
    }

    let fail_reply = actix_web::test::TestRequest::get()
        .uri("/api/stats")
        .insert_header(("Cookie", format!("sid={fail_token}")))
        .send_request(&app)
        .await;
    assert_eq!(fail_reply.status(), actix_web::http::StatusCode::OK);
    let fail_stats: serde_json::Value = actix_web::test::read_body_json(fail_reply).await;
    assert_eq!(fail_stats["today"]["total"], serde_json::json!(1));
    assert_eq!(fail_stats["today"]["success"], serde_json::json!(0));
    assert_eq!(fail_stats["success_rate"], serde_json::json!(0.0));
    assert_eq!(fail_stats["business"]["total"], serde_json::json!(1));
    assert_eq!(fail_stats["business"]["failed"], serde_json::json!(1));
    assert_eq!(
        fail_stats["business"]["success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(fail_stats["operations"]["legs_total"], serde_json::json!(2));
    assert_eq!(
        fail_stats["operations"]["legs_succeeded"],
        serde_json::json!(0)
    );
    assert_eq!(
        fail_stats["operations"]["legs_failed"],
        serde_json::json!(2)
    );
    assert_eq!(
        fail_stats["operations"]["legs_skipped"],
        serde_json::json!(0)
    );
    assert_eq!(
        fail_stats["operations"]["legs_success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        fail_stats["operations"]["targets_total"],
        serde_json::json!(2)
    );
    assert_eq!(
        fail_stats["operations"]["targets_delivered"],
        serde_json::json!(0)
    );
    assert_eq!(
        fail_stats["operations"]["targets_failed"],
        serde_json::json!(2)
    );
    assert_eq!(
        fail_stats["operations"]["targets_success_rate"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        fail_stats["operations"]["fallback_count"],
        serde_json::json!(1)
    );
    assert_eq!(
        fail_stats["operations"]["fallback_succeeded"],
        serde_json::json!(0)
    );
    assert_eq!(
        fail_stats["operations"]["fallback_rate"],
        serde_json::json!(0.5)
    );
    assert_eq!(
        fail_stats["operations"]["unconfirmed_count"],
        serde_json::json!(0)
    );
    assert_eq!(
        fail_stats["operations"]["unconfirmed_rate"],
        serde_json::json!(0.0)
    );
}

#[tokio::test]
async fn qq_account_host_is_canonicalized_when_created_and_updated() {
    let _guard = DELIVERY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = URL_SAFE.encode([25u8; 32]);
    let owner = insert_user(&pool, &suffix, now).await;
    let owner_user = queries::users::find_by_id(&pool, owner)
        .await
        .expect("查询所有者失败")
        .expect("所有者不存在");
    let state = make_app_state(&pool, &key).await;
    let ctx = IdentityActor {
        user: &owner_user,
        ip: Some("127.0.0.1"),
    };
    let created = identity::create_account(
        &state,
        ctx,
        NewAccount {
            name: &format!("规范主机账号-{suffix}"),
            provider: Some("qq"),
            enabled: true,
            qq_appid: Some(&format!("canon-{suffix}")),
            qq_app_secret: Some("canon-secret"),
            qq_host: Some("  https://API.BOT.QQ.COM:443/  "),
        },
    )
    .await
    .expect("创建规范主机 QQ 账号失败");
    assert_eq!(
        created.qq_host.as_deref(),
        Some("https://api.bot.qq.com"),
        "创建账号时必须保存规范化 QQ Host"
    );
    let stored: String =
        sqlx::query_scalar("SELECT qq_host FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(created.account.id)
            .fetch_one(&pool)
            .await
            .expect("读取创建后的 QQ Host 失败");
    assert_eq!(stored, "https://api.bot.qq.com");

    sqlx::query(
        "UPDATE qq_accounts SET qq_host = 'https://API.BOT.QQ.COM:443/' \
                  WHERE delivery_account_id = ?",
    )
    .bind(created.account.id)
    .execute(&pool)
    .await
    .expect("模拟非规范历史 QQ Host 失败");
    let updated = identity::update_account(
        &state,
        ctx,
        created.account.id,
        identity::AccountPatch {
            qq_host: Some("https://API.BOT.QQ.COM/"),
            ..Default::default()
        },
    )
    .await
    .expect("更新规范主机 QQ 账号失败");
    assert_eq!(
        updated.qq_host.as_deref(),
        Some("https://api.bot.qq.com"),
        "更新账号时必须保存规范化 QQ Host"
    );
    let stored: String =
        sqlx::query_scalar("SELECT qq_host FROM qq_accounts WHERE delivery_account_id = ?")
            .bind(created.account.id)
            .fetch_one(&pool)
            .await
            .expect("读取更新后的 QQ Host 失败");
    assert_eq!(stored, "https://api.bot.qq.com");
}
