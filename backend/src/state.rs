//! 应用共享状态。
//!
//! Actix 各 worker 通过 `web::Data<AppState>` 共享同一份状态。默认单进程运行；
//! 可选的分片 worker 模式下每个进程只消费固定分片，进程内限流器仍按投递账号级
//! 生效（同一投递账号只落在一个分片，故不会跨进程共享频控）。

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use actix_web::HttpRequest;
use sqlx::MySqlPool;

use crate::config::{Config, IpCidr};
use crate::services::qq::QqClient;
use crate::services::queue::{PushQueue, SentGuard};
use crate::services::runtime_settings::{EMAIL_CODE_IP_WINDOW_SECONDS, RuntimeSettings};
use crate::services::throttle::{AttemptLimiter, IssueLimiter, LimiterRegistry};
use crate::services::wechat::WechatRuntime;

/// `X-Forwarded-For` 请求头。
const X_FORWARDED_FOR: &str = "x-forwarded-for";
/// `X-Forwarded-Proto` 请求头。
const X_FORWARDED_PROTO: &str = "x-forwarded-proto";

/// 应用共享状态。
pub struct AppState {
    /// MySQL 连接池。
    pub pool: MySqlPool,
    /// 环境变量配置（不可变）。
    pub config: Arc<Config>,
    /// 数据库内的运行期设置缓存。
    ///
    /// 管理端修改后用写锁更新；服务读取时持读锁，临界区很短。
    pub runtime: Arc<RwLock<RuntimeSettings>>,
    /// 共享的 HTTP 客户端（OAuth / GitHub / 通用出站请求）。
    pub http: reqwest::Client,
    /// 微信长轮询客户端；使用 45 秒独立超时。
    pub wechat_http: reqwest::Client,
    /// QQ 机器人客户端（token 缓存 + 发送）。
    pub qq: QqClient,
    /// 按机器人分配的 QQ 发送限流器。
    pub limiters: LimiterRegistry,
    /// 登录失败限流器。
    pub login_limiter: AttemptLimiter,
    /// 验证码发码限流器（按来源地址计数）。
    pub issue_limiter: IssueLimiter,
    /// 推送队列；`None` 表示未启用，Webhook 走同步发送。
    pub queue: Option<Arc<PushQueue>>,
    /// 推送幂等守卫
    pub sent_guard: SentGuard,
    /// 微信 iLink poller 注册表；`worker` 模式不启动任务。
    pub wechat: Arc<WechatRuntime>,
    /// 版本号，用于 `/healthz` 与 `/readyz`。
    pub version: String,
}

impl AppState {
    /// 构造共享状态。
    pub fn new(
        pool: MySqlPool,
        config: Arc<Config>,
        runtime: RuntimeSettings,
        http: reqwest::Client,
        queue: Option<Arc<PushQueue>>,
    ) -> Self {
        let limiters = LimiterRegistry::new(
            runtime.qq_qps(),
            runtime.qq_qpm(),
            runtime.qq_min_interval_duration(),
        );
        let login_limiter = AttemptLimiter::new(
            runtime.login_max_failures(),
            runtime.login_ip_max_failures(),
            runtime.login_window_seconds(),
        );
        let issue_limiter = IssueLimiter::new(
            runtime.email_code_ip_hourly_limit(),
            EMAIL_CODE_IP_WINDOW_SECONDS,
        );
        runtime.apply_side_effects(&limiters, &login_limiter, &issue_limiter);
        let wechat_http = crate::services::http::wechat_long_poll_client().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "构建微信长轮询客户端失败，回退普通出站客户端");
            http.clone()
        });
        let wechat = Arc::new(WechatRuntime::new(config.app_mode));

        Self {
            qq: QqClient::new(http.clone()),
            sent_guard: SentGuard::new(pool.clone()),
            pool,
            config,
            runtime: Arc::new(RwLock::new(runtime)),
            http,
            wechat_http,
            limiters,
            login_limiter,
            issue_limiter,
            queue,
            wechat,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// 读取运行期设置。
    pub fn settings(&self) -> RwLockReadGuard<'_, RuntimeSettings> {
        self.runtime
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 客户端 IP。
    ///
    /// 只有启用 `TRUST_PROXY` 且直连对端命中 `TRUSTED_PROXIES` 时才读取转发头；
    /// 外网直连伪造 `X-Forwarded-For` 不会影响来源限流。
    pub fn client_ip(&self, req: &HttpRequest) -> Option<String> {
        let peer = req.peer_addr().map(|addr| addr.ip().to_string());
        let proxy = self.proxy_trust(req);
        if let Some(client) = proxy.forwarded_client_ip(req.headers()) {
            return Some(client);
        }
        if proxy.enabled
            && !proxy.is_trusted()
            && let Some(peer) = peer.as_deref()
            && is_private_peer(peer)
        {
            warn_untrusted_private_proxy(peer);
        }
        peer
    }

    /// 直连对端是否属于可信代理 CIDR。
    pub fn trusted_proxy(&self, req: &HttpRequest) -> bool {
        self.proxy_trust(req).is_trusted()
    }

    /// 仅从可信代理读取 `X-Forwarded-Proto`，防止外网直连伪造 HTTPS。
    pub fn forwarded_https(&self, req: &HttpRequest) -> bool {
        self.proxy_trust(req).forwarded_https(req.headers())
    }

    /// 按当前运行期设置构造本次请求的代理信任判定。
    fn proxy_trust(&self, req: &HttpRequest) -> ProxyTrust {
        let settings = self.settings();
        ProxyTrust::from_settings(&settings, req)
    }

    /// 当前请求应使用的 Cookie `Secure` 属性。
    pub fn cookie_secure(&self, req: &HttpRequest) -> bool {
        self.settings().secure_cookies() || self.forwarded_https(req)
    }
}

/// 一次请求的代理信任判定结果。
struct ProxyTrust {
    enabled: bool,
    proxies: Vec<IpCidr>,
    peer: Option<IpAddr>,
}

impl ProxyTrust {
    fn from_settings(settings: &RuntimeSettings, req: &HttpRequest) -> Self {
        Self {
            enabled: settings.trust_proxy(),
            proxies: settings.trusted_proxy_cidrs(),
            peer: req.peer_addr().map(|addr| addr.ip()),
        }
    }

    fn is_trusted(&self) -> bool {
        self.enabled
            && self
                .peer
                .is_some_and(|peer| self.proxies.iter().any(|cidr| cidr.contains(peer)))
    }

    fn forwarded_client_ip(&self, headers: &actix_web::http::header::HeaderMap) -> Option<String> {
        if !self.is_trusted() {
            return None;
        }
        headers
            .get(X_FORWARDED_FOR)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn forwarded_https(&self, headers: &actix_web::http::header::HeaderMap) -> bool {
        self.is_trusted()
            && headers
                .get(X_FORWARDED_PROTO)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.rsplit(',').next())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
    }
}

/// 是否为私网 IPv4 地址（10/8、172.16/12、192.168/16）。
///
/// 容器与同宿反向代理的对端地址都落在这里，用它识别「请求其实经过了转发」的常见形态。
fn is_private_peer(ip: &str) -> bool {
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let octets = v4.octets();
            octets[0] == 10
                || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 168)
        }
        _ => false,
    }
}

/// 「未信任代理 + 私网对端」只告警一次。
///
/// `client_ip` 每个请求都会调用，重复告警会淹没日志；只看地址无法区分「前置反代没开」
/// 与「内网直连」，所以文案把 `TRUST_PROXY` 和两种可能都点出来。
fn warn_untrusted_private_proxy(peer: &str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        "请求来自私网地址 {peer}，但不在 TRUSTED_PROXIES：转发头将被忽略。\
         若前面有反向代理，请把代理 CIDR 加入 TRUSTED_PROXIES；若为内网直连可忽略此提示"
    );
}

#[cfg(test)]
mod tests {
    use super::{
        IpCidr, ProxyTrust, RuntimeSettings, X_FORWARDED_FOR, X_FORWARDED_PROTO, is_private_peer,
    };
    use actix_web::test::TestRequest;
    use std::net::SocketAddr;

    fn forged_proxy_request() -> actix_web::HttpRequest {
        TestRequest::default()
            .insert_header((X_FORWARDED_FOR, "203.0.113.9"))
            .insert_header((X_FORWARDED_PROTO, "https"))
            .to_http_request()
    }

    #[test]
    fn trusted_proxy_reads_forged_forward_headers() {
        let request = forged_proxy_request();
        let trust = ProxyTrust {
            enabled: true,
            proxies: vec![IpCidr::parse("127.0.0.0/8").unwrap()],
            peer: Some("127.0.0.1:60000".parse::<SocketAddr>().unwrap().ip()),
        };

        assert_eq!(
            trust.forwarded_client_ip(request.headers()),
            Some("203.0.113.9".to_string())
        );
        assert!(trust.forwarded_https(request.headers()));
    }

    #[test]
    fn untrusted_peer_ignores_forged_forward_headers() {
        let request = forged_proxy_request();
        let trust = ProxyTrust {
            enabled: true,
            proxies: vec![IpCidr::parse("127.0.0.0/8").unwrap()],
            peer: Some("8.8.8.8:60000".parse::<SocketAddr>().unwrap().ip()),
        };

        assert_eq!(trust.forwarded_client_ip(request.headers()), None);
        assert!(!trust.forwarded_https(request.headers()));
    }

    #[test]
    fn disabled_proxy_stays_closed_even_with_cidrs() {
        let request = forged_proxy_request();
        let trust = ProxyTrust {
            enabled: false,
            proxies: vec![IpCidr::parse("127.0.0.0/8").unwrap()],
            peer: Some("127.0.0.1:60000".parse::<SocketAddr>().unwrap().ip()),
        };

        assert!(!trust.is_trusted());
        assert_eq!(trust.forwarded_client_ip(request.headers()), None);
        assert!(!trust.forwarded_https(request.headers()));
    }

    #[test]
    fn proxy_trust_follows_runtime_settings_immediately() {
        let mut settings = RuntimeSettings::new(None);
        let request = TestRequest::default()
            .peer_addr("127.0.0.1:60000".parse().unwrap())
            .insert_header((X_FORWARDED_FOR, "203.0.113.9"))
            .insert_header((X_FORWARDED_PROTO, "https"))
            .to_http_request();

        assert!(!ProxyTrust::from_settings(&settings, &request).is_trusted());

        let raw: serde_json::Value = serde_json::from_str(r#"{"trust_proxy": true}"#).unwrap();
        let values = settings.validate(raw.as_object().unwrap()).unwrap();
        settings.apply(&values);
        let trust = ProxyTrust::from_settings(&settings, &request);
        assert!(trust.is_trusted(), "启用且列表为空时应信任回环默认列表");
        assert_eq!(
            trust.forwarded_client_ip(request.headers()),
            Some("203.0.113.9".to_string())
        );
        assert!(trust.forwarded_https(request.headers()));

        // 关闭信任时保留非空列表但不生效，转发头被忽略。
        let raw: serde_json::Value =
            serde_json::from_str(r#"{"trust_proxy": false, "trusted_proxies": "127.0.0.0/8"}"#)
                .unwrap();
        let values = settings.validate(raw.as_object().unwrap()).unwrap();
        settings.apply(&values);
        assert_eq!(settings.trusted_proxies(), "127.0.0.0/8");
        let trust = ProxyTrust::from_settings(&settings, &request);
        assert!(!trust.is_trusted());
        assert_eq!(trust.forwarded_client_ip(request.headers()), None);
        assert!(!trust.forwarded_https(request.headers()));
    }

    #[test]
    fn private_peer_ranges() {
        assert!(is_private_peer("10.1.2.3"));
        assert!(is_private_peer("172.16.0.1"));
        assert!(is_private_peer("172.31.255.254"));
        assert!(is_private_peer("192.168.1.1"));
        assert!(!is_private_peer("172.15.0.1"));
        assert!(!is_private_peer("172.32.0.1"));
        assert!(!is_private_peer("127.0.0.1"));
        assert!(!is_private_peer("8.8.8.8"));
        assert!(!is_private_peer("::1"));
    }
}
