//! 应用共享状态。
//!
//! Actix 各 worker 通过 `web::Data<AppState>` 共享同一份状态。默认单进程运行；
//! 可选的分片 worker 模式下每个进程只消费固定分片，进程内限流器仍按机器人账号级
//! 生效（同一机器人只落在一个分片，故不会跨进程共享频控）。

use std::sync::{Arc, RwLock, RwLockReadGuard};

use actix_web::HttpRequest;
use sqlx::MySqlPool;

use crate::config::Config;
use crate::services::qq::QqClient;
use crate::services::queue::{PushQueue, SentGuard};
use crate::services::runtime_settings::{EMAIL_CODE_IP_WINDOW_SECONDS, RuntimeSettings};
use crate::services::throttle::{AttemptLimiter, IssueLimiter, LimiterRegistry};

/// `X-Forwarded-For` 请求头。
const X_FORWARDED_FOR: &str = "x-forwarded-for";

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

        Self {
            qq: QqClient::new(http.clone()),
            sent_guard: SentGuard::new(pool.clone()),
            pool,
            config,
            runtime: Arc::new(RwLock::new(runtime)),
            http,
            limiters,
            login_limiter,
            issue_limiter,
            queue,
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
    /// `TRUST_PROXY=false`（默认）时取直连对端地址，忽略一切转发头
    /// （等价于旧 `web/proxy.ts` 剥离 `X-Forwarded-*` 的行为）；
    /// `TRUST_PROXY=true` 时取 `X-Forwarded-For` 最右侧一跳，缺失则退回直连地址。
    pub fn client_ip(&self, req: &HttpRequest) -> Option<String> {
        if self.config.trust_proxy
            && let Some(raw) = req
                .headers()
                .get(X_FORWARDED_FOR)
                .and_then(|value| value.to_str().ok())
            && let Some(last) = raw.rsplit(',').next()
        {
            let last = last.trim();
            if !last.is_empty() {
                return Some(last.to_string());
            }
        }
        req.peer_addr().map(|addr| addr.ip().to_string())
    }
}
