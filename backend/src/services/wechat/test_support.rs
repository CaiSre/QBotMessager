//! 微信协议本地 TCP mock，仅供单元测试。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::Once;
use std::sync::{Arc, Mutex};

use actix_web::{App, HttpRequest, HttpResponse, HttpServer, web};
use serde_json::{Value, json};
use tracing_subscriber::fmt::MakeWriter;

use super::client::ApiBase;

/// 捕获到的一次请求。
#[derive(Debug, Clone)]
pub struct CapturedRequest {
    /// HTTP 方法。
    pub method: String,
    /// 路径。
    pub path: String,
    /// 查询参数。
    pub query: HashMap<String, String>,
    /// 小写头名。
    pub headers: HashMap<String, String>,
    /// JSON 请求体。
    pub body: Value,
}

#[derive(Clone, Default)]
struct MockState {
    inner: Arc<Mutex<MockInner>>,
}

#[derive(Default)]
struct MockInner {
    qr: VecDeque<Value>,
    status: VecDeque<Value>,
    updates: VecDeque<Value>,
    send: VecDeque<Value>,
    requests: Vec<CapturedRequest>,
}

impl MockState {
    fn push(&self, queue: Queue, value: Value) {
        let mut inner = self.inner.lock().unwrap();
        match queue {
            Queue::Qr => inner.qr.push_back(value),
            Queue::Status => inner.status.push_back(value),
            Queue::Updates => inner.updates.push_back(value),
            Queue::Send => inner.send.push_back(value),
        }
    }

    fn pop(&self, queue: Queue) -> Value {
        let mut inner = self.inner.lock().unwrap();
        let value = match queue {
            Queue::Qr => inner.qr.pop_front(),
            Queue::Status => inner.status.pop_front(),
            Queue::Updates => inner.updates.pop_front(),
            Queue::Send => inner.send.pop_front(),
        };
        value.unwrap_or_else(|| json!({"ret": 500, "status": "wait"}))
    }

    fn capture(&self, request: &HttpRequest, body: Value) -> Value {
        let query = url::form_urlencoded::parse(request.query_string().as_bytes())
            .into_owned()
            .collect::<HashMap<_, _>>();
        let headers = request
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
            })
            .collect();
        let captured = CapturedRequest {
            method: request.method().as_str().to_string(),
            path: request.path().to_string(),
            query,
            headers,
            body: body.clone(),
        };
        self.inner.lock().unwrap().requests.push(captured);
        body
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.inner.lock().unwrap().requests.clone()
    }
}

#[derive(Clone, Copy)]
enum Queue {
    Qr,
    Status,
    Updates,
    Send,
}

async fn qr(state: web::Data<MockState>, request: HttpRequest, body: web::Bytes) -> HttpResponse {
    state.capture(&request, parse_body(&body));
    HttpResponse::Ok().json(state.pop(Queue::Qr))
}

async fn status(state: web::Data<MockState>, request: HttpRequest) -> HttpResponse {
    state.capture(&request, Value::Null);
    HttpResponse::Ok().json(state.pop(Queue::Status))
}

async fn updates(
    state: web::Data<MockState>,
    request: HttpRequest,
    body: web::Bytes,
) -> HttpResponse {
    state.capture(&request, parse_body(&body));
    HttpResponse::Ok().json(state.pop(Queue::Updates))
}

async fn send(state: web::Data<MockState>, request: HttpRequest, body: web::Bytes) -> HttpResponse {
    state.capture(&request, parse_body(&body));
    HttpResponse::Ok().json(state.pop(Queue::Send))
}

async fn redirect() -> HttpResponse {
    HttpResponse::Found()
        .insert_header(("Location", "/target"))
        .finish()
}

async fn target() -> HttpResponse {
    HttpResponse::Ok().json(json!({"ret": 0}))
}

fn parse_body(body: &[u8]) -> Value {
    if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body).unwrap_or(Value::Null)
    }
}

/// 本地 iLink mock。
pub struct MockWechat {
    base: ApiBase,
    state: MockState,
    handle: Option<actix_web::dev::ServerHandle>,
}

impl MockWechat {
    /// 启动一个随机端口的本地 HTTP mock。
    pub async fn start() -> Self {
        install_crypto_provider();
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定微信 mock 端口失败");
        let address = listener.local_addr().expect("读取微信 mock 地址失败");
        let state = MockState::default();
        let data = web::Data::new(state.clone());
        let server = HttpServer::new(move || {
            App::new()
                .app_data(data.clone())
                .route("/ilink/bot/get_bot_qrcode", web::post().to(qr))
                .route("/ilink/bot/get_qrcode_status", web::get().to(status))
                .route("/ilink/bot/getupdates", web::post().to(updates))
                .route("/ilink/bot/sendmessage", web::post().to(send))
                .route("/redirect", web::get().to(redirect))
                .route("/target", web::get().to(target))
        })
        .workers(1)
        .listen(listener)
        .expect("监听微信 mock 失败")
        .run();
        let handle = server.handle();
        tokio::spawn(server);
        Self {
            base: ApiBase::from_test_http(&format!("http://{address}")),
            state,
            handle: Some(handle),
        }
    }

    /// mock API 地址。
    pub fn api_base(&self) -> &ApiBase {
        &self.base
    }

    /// 重定向测试地址。
    pub fn redirect_url(&self) -> String {
        format!("{}/redirect", self.base.as_str())
    }

    /// 追加二维码响应。
    pub fn push_qr(&self, value: Value) {
        self.state.push(Queue::Qr, value);
    }

    /// 追加二维码状态响应。
    pub fn push_status(&self, value: Value) {
        self.state.push(Queue::Status, value);
    }

    /// 追加 getupdates 响应。
    pub fn push_updates(&self, value: Value) {
        self.state.push(Queue::Updates, value);
    }

    /// 追加发送响应。
    pub fn push_send(&self, value: Value) {
        self.state.push(Queue::Send, value);
    }

    /// 捕获的请求。
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.state.requests()
    }

    /// 停止 mock。
    pub async fn shutdown(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.stop(true).await;
        }
    }
}

/// 单元测试不走二进制入口，需要自行安装 reqwest 依赖的 rustls provider。
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// 捕获当前线程 tracing 输出，供脱敏断言使用。
#[derive(Clone, Default)]
pub struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// 已捕获的日志文本。
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// 当前线程的捕获目标；未设置时丢弃日志。
thread_local! {
    static ACTIVE_LOG_CAPTURE: RefCell<Option<CapturedLogs>> = const { RefCell::new(None) };
}

static INSTALL_CAPTURE: Once = Once::new();

struct CapturedLogsWriter(Option<CapturedLogs>);

impl std::io::Write for CapturedLogsWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if let Some(logs) = &self.0 {
            logs.0.lock().unwrap().extend_from_slice(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct ThreadLocalLogs;

impl<'a> MakeWriter<'a> for ThreadLocalLogs {
    type Writer = CapturedLogsWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapturedLogsWriter(ACTIVE_LOG_CAPTURE.with(|capture| capture.borrow().clone()))
    }
}

/// 当前线程捕获 guard；drop 后停止捕获。
pub struct CapturedLogsGuard;

impl Drop for CapturedLogsGuard {
    fn drop(&mut self) {
        ACTIVE_LOG_CAPTURE.with(|capture| {
            capture.borrow_mut().take();
        });
    }
}

/// 在当前线程启用捕获；必要时安装全局订阅器。
pub fn capture_logs() -> (CapturedLogs, CapturedLogsGuard) {
    INSTALL_CAPTURE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(ThreadLocalLogs)
            .finish();
        if tracing::subscriber::set_global_default(subscriber).is_ok() {
            tracing::callsite::rebuild_interest_cache();
        }
    });
    let logs = CapturedLogs::default();
    ACTIVE_LOG_CAPTURE.with(|capture| {
        *capture.borrow_mut() = Some(logs.clone());
    });
    (logs, CapturedLogsGuard)
}
