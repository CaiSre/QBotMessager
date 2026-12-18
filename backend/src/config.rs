//! 运行配置：环境变量 + 可选 `.env`。
//!
//! 只包含「仅来自环境变量」的项；
//! 其余运行期配置放在数据库 `system_settings` 表里，由运行时设置服务读取。

use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use thiserror::Error;

/// 静态资源目录默认值。
pub const DEFAULT_STATIC_DIR: &str = "./web/out";
/// 默认应用名。
pub const DEFAULT_APP_NAME: &str = "QBotMessager";
/// 默认会话 Cookie 名。
pub const DEFAULT_COOKIE_NAME: &str = "sid";
/// 默认允许的 QQ 接口主机白名单。
pub const DEFAULT_QQ_ALLOWED_HOSTS: &str = "api.bot.qq.com";
/// HTTP 监听端口默认值。
pub const DEFAULT_PORT: u16 = 3000;
/// 最大 worker 分片数。
pub const MAX_WORKER_SHARDS: u32 = crate::services::queue::MAX_SHARDS;

/// IP/CIDR；单 IP 会归一化为 `/32` 或 `/128`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    network: IpAddr,
    prefix: u8,
}

impl IpCidr {
    /// 解析单 IP 或 CIDR。
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (ip_raw, prefix_raw) = raw.split_once('/').unwrap_or((raw, ""));
        let ip: IpAddr = ip_raw
            .parse()
            .map_err(|_| format!("{raw} 不是合法 IP 或 CIDR"))?;
        let prefix = if prefix_raw.is_empty() {
            match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            }
        } else {
            prefix_raw
                .parse::<u8>()
                .map_err(|_| format!("{raw} 的前缀长度非法"))?
        };
        if prefix > Self::max_prefix(ip) {
            return Err(format!("{raw} 的前缀长度超过地址族上限"));
        }
        Ok(Self {
            network: Self::mask_network(ip, prefix),
            prefix,
        })
    }

    /// 是否包含目标 IP。
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                let mask = Self::v4_mask(self.prefix);
                (u32::from(network) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                let mask = Self::v6_mask(self.prefix);
                (u128::from(network) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }

    fn max_prefix(ip: IpAddr) -> u8 {
        match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }

    fn mask_network(ip: IpAddr, prefix: u8) -> IpAddr {
        match ip {
            IpAddr::V4(ip) => IpAddr::V4(Ipv4Addr::from(u32::from(ip) & Self::v4_mask(prefix))),
            IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & Self::v6_mask(prefix))),
        }
    }

    fn v4_mask(prefix: u8) -> u32 {
        if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(prefix))
        }
    }

    fn v6_mask(prefix: u8) -> u128 {
        if prefix == 0 {
            0
        } else {
            u128::MAX << (128 - u32::from(prefix))
        }
    }
}

/// 进程运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppMode {
    /// 同一进程提供 HTTP 并消费推送队列（默认，行为与旧版一致）。
    #[default]
    All,
    /// 仅提供 HTTP，推送由独立 worker 进程消费。
    Web,
    /// 仅消费推送队列，不绑定业务 HTTP 端口（仅提供回环健康探针）。
    Worker,
}

impl AppMode {
    /// 是否启动 HTTP 服务。
    pub fn runs_http(self) -> bool {
        matches!(self, Self::All | Self::Web)
    }
}

/// 配置装载失败。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 缺少必需的环境变量。
    #[error("缺少必需的环境变量 {0}")]
    Missing(&'static str),
    /// 环境变量的值非法。
    #[error("环境变量 {0} 的值非法：{1}")]
    Invalid(&'static str, String),
    /// APP_SECRET_KEY 不是合法的 Fernet 密钥。
    #[error(transparent)]
    Crypto(#[from] crate::crypto::CryptoError),
    /// 缺少加密主密钥，且未显式允许明文存储。
    #[error(
        "缺少 APP_SECRET_KEY：敏感字段无法加密。请设置 APP_SECRET_KEY；仅本地调试可显式设置 ALLOW_PLAINTEXT_SECRETS=true"
    )]
    MissingSecretKey,
}

/// 过期数据保留策略；天数为 0 表示关闭该表的清理。
#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    /// 已过期会话保留天数。
    pub sessions_days: u32,
    /// 邮箱验证码保留天数。
    pub email_codes_days: u32,
    /// 发码守卫行保留天数。
    pub email_guards_days: u32,
    /// 管理审计日志保留天数。
    pub audit_days: u32,
    /// 投递明细保留天数（沿用历史配置键 `RETENTION_PUSH_LOGS_DAYS`）。
    pub push_logs_days: u32,
    /// delivery 正文与 payload 保留天数（沿用历史配置键 `RETENTION_PUSH_PREVIEW_DAYS`）。
    pub push_preview_days: u32,
    /// delivery notice 保留天数。
    pub delivery_notice_days: u32,
    /// system alert 保留天数。
    pub system_alert_days: u32,
    /// 终态微信待补发记录保留天数。
    pub wechat_pending_days: u32,
    /// 清理任务执行间隔（小时）。
    pub interval_hours: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            sessions_days: 30,
            email_codes_days: 7,
            email_guards_days: 7,
            audit_days: 180,
            push_logs_days: 90,
            push_preview_days: 7,
            delivery_notice_days: 30,
            system_alert_days: 30,
            wechat_pending_days: 7,
            interval_hours: 24,
        }
    }
}

impl RetentionPolicy {
    /// 从环境变量装载；缺省值见 [`Default`]。
    fn from_env() -> Result<Self, ConfigError> {
        let defaults = Self::default();
        Ok(Self {
            sessions_days: parse_retention_days("RETENTION_SESSIONS_DAYS", defaults.sessions_days)?,
            email_codes_days: parse_retention_days(
                "RETENTION_EMAIL_CODES_DAYS",
                defaults.email_codes_days,
            )?,
            email_guards_days: parse_retention_days(
                "RETENTION_EMAIL_GUARDS_DAYS",
                defaults.email_guards_days,
            )?,
            audit_days: parse_retention_days("RETENTION_AUDIT_DAYS", defaults.audit_days)?,
            push_logs_days: parse_retention_days(
                "RETENTION_PUSH_LOGS_DAYS",
                defaults.push_logs_days,
            )?,
            push_preview_days: parse_retention_days(
                "RETENTION_PUSH_PREVIEW_DAYS",
                defaults.push_preview_days,
            )?,
            delivery_notice_days: parse_retention_days(
                "RETENTION_DELIVERY_NOTICE_DAYS",
                defaults.delivery_notice_days,
            )?,
            system_alert_days: parse_retention_days(
                "RETENTION_SYSTEM_ALERT_DAYS",
                defaults.system_alert_days,
            )?,
            wechat_pending_days: parse_retention_days(
                "RETENTION_WECHAT_PENDING_DAYS",
                defaults.wechat_pending_days,
            )?,
            interval_hours: parse_retention_hours(
                "RETENTION_INTERVAL_HOURS",
                defaults.interval_hours,
            )?,
        })
    }

    /// 是否有任何清理项开启。
    pub fn enabled(&self) -> bool {
        self.sessions_days > 0
            || self.email_codes_days > 0
            || self.email_guards_days > 0
            || self.audit_days > 0
            || self.push_logs_days > 0
            || self.push_preview_days > 0
            || self.delivery_notice_days > 0
            || self.system_alert_days > 0
            || self.wechat_pending_days > 0
    }
}

/// 启动配置。
#[derive(Debug, Clone)]
pub struct Config {
    /// MySQL 连接串，必填。
    pub mysql_url: String,
    /// Fernet 主密钥；`None` 表示未配置（敏感字段降级为明文）。
    pub app_secret_key: Option<String>,
    /// 应用名。
    pub app_name: String,
    /// 会话 Cookie 名。
    pub cookie_name: String,
    /// 引导用的超管邮箱（与密码同时非空才创建）。
    pub bootstrap_admin_email: String,
    /// 引导用的超管密码。
    pub bootstrap_admin_password: String,
    /// 允许的 QQ 接口主机白名单。
    pub qq_allowed_hosts: Vec<String>,
    /// 数据库连接池大小。
    pub db_pool_size: u32,
    /// 数据库连接池溢出上限。
    pub db_max_overflow: u32,
    /// 数据库连接池等待超时（秒）。
    pub db_pool_timeout: u32,
    /// 推送队列总积压上限。
    pub push_queue_max: usize,
    /// 单个用户可占用的推送队列积压上限。
    pub push_queue_max_per_user: usize,
    /// 进程运行模式。
    pub app_mode: AppMode,
    /// 推送 worker 分片总数（1..=64）。
    pub worker_shards: u32,
    /// 本进程负责的分片序号；每项必须小于 [`Config::worker_shards`]。
    pub worker_shard_indices: Vec<u32>,
    /// 过期数据保留策略。
    pub retention: RetentionPolicy,
    /// 是否信任 `X-Forwarded-For` 最右一跳。
    pub trust_proxy: bool,
    /// 允许提供转发头的直连代理 CIDR。
    pub trusted_proxies: Vec<IpCidr>,
    /// 前端静态资源目录。
    pub static_dir: PathBuf,
    /// HTTP 监听端口；非法值告警后回退 3000。
    pub http_port: u16,
    /// worker-only 模式本地健康探针地址；其他模式为 `None`。
    pub worker_health_addr: Option<SocketAddr>,
    /// Actix worker 线程数；0 或非法值回退按 CPU 核数计算（容器内最多 2）。
    pub actix_workers: usize,
}

impl Config {
    /// 从环境变量装载配置。
    ///
    /// `.env` 可选：存在则加载，读取失败不报错（缺少 `.env` 属于正常情况）。
    /// `MYSQL_URL` 与 `APP_SECRET_KEY` 均缺失时报错；仅当显式设置
    /// `ALLOW_PLAINTEXT_SECRETS=true` 时才允许不带主密钥启动（敏感字段降级明文）。
    pub fn from_env() -> Result<Self, ConfigError> {
        // .env 可选；读取失败（不存在或格式错误）都不阻断启动。
        let _ = dotenvy::dotenv();

        let mysql_url = match env::var("MYSQL_URL") {
            Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
            _ => return Err(ConfigError::Missing("MYSQL_URL")),
        };

        let allow_plaintext = parse_bool_env("ALLOW_PLAINTEXT_SECRETS", false)?;
        let app_secret_key =
            resolve_app_secret_key(env::var("APP_SECRET_KEY").ok().as_deref(), allow_plaintext)?;

        let app_mode = parse_app_mode("APP_MODE", AppMode::All)?;
        let trust_proxy = parse_bool_env("TRUST_PROXY", false)?;
        let trusted_proxies = parse_trusted_proxies(trust_proxy)?;
        let worker_shards = parse_worker_shards("WORKER_SHARDS")?;
        let worker_shard_indices = parse_worker_shard_indices("WORKER_SHARD_INDEX", worker_shards)?;
        let static_dir = parse_static_dir(app_mode);
        let http_port = parse_http_port();
        let worker_health_addr = parse_worker_health_addr(app_mode, http_port)?;

        Ok(Self {
            mysql_url,
            app_secret_key,
            app_name: env_or("APP_NAME", DEFAULT_APP_NAME),
            cookie_name: env_or("COOKIE_NAME", DEFAULT_COOKIE_NAME),
            bootstrap_admin_email: env_or("BOOTSTRAP_ADMIN_EMAIL", ""),
            bootstrap_admin_password: env_or("BOOTSTRAP_ADMIN_PASSWORD", ""),
            qq_allowed_hosts: split_list(&env_or("QQ_ALLOWED_HOSTS", DEFAULT_QQ_ALLOWED_HOSTS)),
            db_pool_size: parse_positive_env("DB_POOL_SIZE", 10u32)?,
            db_max_overflow: parse_env("DB_MAX_OVERFLOW", 20)?,
            db_pool_timeout: parse_positive_env("DB_POOL_TIMEOUT", 10u32)?,
            push_queue_max: parse_positive_env("PUSH_QUEUE_MAX", 200usize)?,
            push_queue_max_per_user: parse_env(
                "PUSH_QUEUE_MAX_PER_USER",
                crate::services::queue::DEFAULT_MAX_PENDING_PER_USER,
            )?,
            app_mode,
            worker_shards,
            worker_shard_indices,
            retention: RetentionPolicy::from_env()?,
            trust_proxy,
            trusted_proxies,
            static_dir,
            http_port,
            worker_health_addr,
            actix_workers: parse_actix_workers(),
        })
    }
}

/// 解析主密钥：缺省时默认拒绝启动，只有显式允许才降级明文。
fn resolve_app_secret_key(
    raw: Option<&str>,
    allow_plaintext: bool,
) -> Result<Option<String>, ConfigError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(key) => {
            crate::crypto::validate_key(key)?;
            Ok(Some(key.to_string()))
        }
        None if allow_plaintext => {
            tracing::warn!(
                "ALLOW_PLAINTEXT_SECRETS=true：未配置 APP_SECRET_KEY，敏感字段将降级为明文存储"
            );
            Ok(None)
        }
        None => Err(ConfigError::MissingSecretKey),
    }
}

/// 读取环境变量，缺失或为空时用默认值。
fn env_or(key: &str, default: &str) -> String {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => default.to_string(),
    }
}

/// 读取整数环境变量，缺失时用默认值；值非法时报错（不静默兜底）。
fn parse_env<T>(key: &'static str, default: T) -> Result<T, ConfigError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<T>()
            .map_err(|err| ConfigError::Invalid(key, format!("{value}（{err}）"))),
        _ => Ok(default),
    }
}

/// 读取正整数环境变量。
///
/// 0 会让连接池或队列上限直接不可用（例如连接池大小为 0 时无法取连接），
/// 按非法值报错而不是静默回落默认值，避免把配置错误藏起来。
fn parse_positive_env<T>(key: &'static str, default: T) -> Result<T, ConfigError>
where
    T: std::str::FromStr + PartialEq + From<u8>,
    T::Err: std::fmt::Display,
{
    let value = parse_env(key, default)?;
    if value == T::from(0) {
        return Err(ConfigError::Invalid(key, "必须大于 0".to_string()));
    }
    Ok(value)
}

/// 读取保留天数：最多 100 年，避免极端值在日期运算中溢出。
fn parse_retention_days(key: &'static str, default: u32) -> Result<u32, ConfigError> {
    let value = parse_env(key, default)?;
    if value > 36_500 {
        return Err(ConfigError::Invalid(key, "最多 36500 天".to_string()));
    }
    Ok(value)
}

/// 读取清理间隔小时数：最多一年。
fn parse_retention_hours(key: &'static str, default: u32) -> Result<u32, ConfigError> {
    let value = parse_env(key, default)?;
    if value == 0 || value > 8_760 {
        return Err(ConfigError::Invalid(
            key,
            "取值范围 1~8760 小时".to_string(),
        ));
    }
    Ok(value)
}

/// 读取布尔环境变量，缺失时用默认值。
///
/// 接受 `1/true/yes/on` 与 `0/false/no/off`（大小写不敏感），其余取值报错。
fn parse_bool_env(key: &'static str, default: bool) -> Result<bool, ConfigError> {
    match env::var(key) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => Err(ConfigError::Invalid(
                key,
                format!("{other}（只接受 1/0、true/false、yes/no、on/off）"),
            )),
        },
        Err(_) => Ok(default),
    }
}

/// 解析运行模式；缺失或为空时用默认值，非法值报错（不静默回退）。
fn parse_app_mode(key: &'static str, default: AppMode) -> Result<AppMode, ConfigError> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => {
            app_mode_from_str(&value).map_err(|msg| ConfigError::Invalid(key, msg))
        }
        _ => Ok(default),
    }
}

/// 运行模式字符串解析（大小写不敏感）。
fn app_mode_from_str(raw: &str) -> Result<AppMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(AppMode::All),
        "web" => Ok(AppMode::Web),
        "worker" => Ok(AppMode::Worker),
        other => Err(format!("{other}（只接受 all/web/worker）")),
    }
}

/// 解析分片总数；缺失时默认为 1，非法值报错。
fn parse_worker_shards(key: &'static str) -> Result<u32, ConfigError> {
    let shards = parse_env(key, 1u32)?;
    validate_worker_shards(shards).map_err(|msg| ConfigError::Invalid(key, msg))
}

/// 分片总数范围校验：`1..=MAX_WORKER_SHARDS`。
fn validate_worker_shards(shards: u32) -> Result<u32, String> {
    if (1..=MAX_WORKER_SHARDS).contains(&shards) {
        Ok(shards)
    } else {
        Err(format!("取值范围 1~{MAX_WORKER_SHARDS}"))
    }
}

/// 解析本进程负责的分片序号；缺失或为空时默认为 `0`，非法值报错。
fn parse_worker_shard_indices(key: &'static str, shards: u32) -> Result<Vec<u32>, ConfigError> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => {
            parse_shard_indices(&value, shards).map_err(|msg| ConfigError::Invalid(key, msg))
        }
        _ => Ok(vec![0]),
    }
}

/// 分片序号列表解析：逗号分隔，每项必须是 `< shards` 的非负整数且不重复。
fn parse_shard_indices(raw: &str, shards: u32) -> Result<Vec<u32>, String> {
    let mut indices = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("分片序号不能为空（示例：0 或 0,2）".to_string());
        }
        let index: u32 = item
            .parse()
            .map_err(|_| format!("{item} 不是合法的分片序号"))?;
        if index >= shards {
            return Err(format!(
                "分片序号 {index} 超出范围 0~{}",
                shards.saturating_sub(1)
            ));
        }
        if indices.contains(&index) {
            return Err(format!("分片序号 {index} 重复"));
        }
        indices.push(index);
    }
    if indices.is_empty() {
        return Err("至少需要一个分片序号".to_string());
    }
    Ok(indices)
}

/// 解析 HTTP 监听端口；非法值记录原值并回退默认端口。
///
/// 端口写错不至于让服务完全不可用：bind 失败本来就会把真实原因打出来，
/// 而本地调试时回退默认值比直接退出更好用。
fn parse_http_port() -> u16 {
    match env::var("PORT") {
        Ok(value) if !value.trim().is_empty() => match value.trim().parse::<u16>() {
            Ok(0) => {
                tracing::warn!(value = %value, "PORT=0 将绑定随机端口，实际监听地址需从日志确认");
                0
            }
            Ok(port) => port,
            Err(err) => {
                tracing::warn!(
                    value = %value,
                    error = %err,
                    fallback = DEFAULT_PORT,
                    "PORT 非法，使用默认端口"
                );
                DEFAULT_PORT
            }
        },
        _ => DEFAULT_PORT,
    }
}

/// Actix worker 数默认值：按 CPU 核数但在容器内压到最多 2 个以降低内存占用。
fn default_actix_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(2)
}

/// 解析 Actix worker 数；非法值或 0 记录原值并回退默认值。
fn parse_actix_workers() -> usize {
    let fallback = default_actix_workers();
    match env::var("WORKERS") {
        Ok(value) if !value.trim().is_empty() => match value.trim().parse::<usize>() {
            Ok(count) if count > 0 => count,
            Ok(_) => {
                tracing::warn!(
                    value = %value,
                    fallback,
                    "WORKERS 必须大于 0，使用默认 worker 数"
                );
                fallback
            }
            Err(err) => {
                tracing::warn!(
                    value = %value,
                    error = %err,
                    fallback,
                    "WORKERS 非法，使用默认 worker 数"
                );
                fallback
            }
        },
        _ => fallback,
    }
}

/// 解析静态资源目录。
///
/// worker 模式不托管静态资源，缺省时留空；web/all 模式缺省为 [`DEFAULT_STATIC_DIR`]。
fn parse_static_dir(mode: AppMode) -> PathBuf {
    match env::var("STATIC_DIR") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
        _ if mode == AppMode::Worker => PathBuf::new(),
        _ => PathBuf::from(DEFAULT_STATIC_DIR),
    }
}

/// 解析 worker-only 本地健康探针地址。
///
/// 缺省绑定 `127.0.0.1:$PORT`，让镜像内建 `HEALTHCHECK` 继续生效；
/// host network 多进程部署可用 `WORKER_HEALTH_BIND` 在回环地址上指定独立端口。
fn parse_worker_health_addr(
    mode: AppMode,
    http_port: u16,
) -> Result<Option<SocketAddr>, ConfigError> {
    worker_health_addr_from_raw(
        mode,
        http_port,
        env::var("WORKER_HEALTH_BIND").ok().as_deref(),
    )
}

/// 从原始配置值解析 worker-only 本地健康探针地址。
fn worker_health_addr_from_raw(
    mode: AppMode,
    http_port: u16,
    raw: Option<&str>,
) -> Result<Option<SocketAddr>, ConfigError> {
    match raw {
        Some(value) if !value.trim().is_empty() => {
            if mode != AppMode::Worker {
                return Err(ConfigError::Invalid(
                    "WORKER_HEALTH_BIND",
                    "仅在 APP_MODE=worker 时允许配置".to_string(),
                ));
            }
            let address = value.trim().parse::<SocketAddr>().map_err(|err| {
                ConfigError::Invalid("WORKER_HEALTH_BIND", format!("{value}（{err}）"))
            })?;
            if !address.ip().is_loopback() {
                return Err(ConfigError::Invalid(
                    "WORKER_HEALTH_BIND",
                    format!("{value}（只能绑定回环地址）"),
                ));
            }
            Ok(Some(address))
        }
        _ if mode == AppMode::Worker => Ok(Some(([127, 0, 0, 1], http_port).into())),
        _ => Ok(None),
    }
}

/// 按逗号分隔并去掉空白项。
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// 从环境变量读取并解析可信代理 CIDR。
fn parse_trusted_proxies(trust_proxy: bool) -> Result<Vec<IpCidr>, ConfigError> {
    let raw = env::var("TRUSTED_PROXIES").unwrap_or_default();
    parse_trusted_proxy_list(trust_proxy, &raw)
}

/// 解析可信代理 CIDR；启用转发头时未配置则信任回环与常见私网代理地址，
/// 关闭转发头时配置 CIDR 直接报错。
fn parse_trusted_proxy_list(trust_proxy: bool, raw: &str) -> Result<Vec<IpCidr>, ConfigError> {
    if raw.trim().is_empty() {
        if !trust_proxy {
            return Ok(Vec::new());
        }
        let defaults = [
            "127.0.0.0/8",
            "::1/128",
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "fc00::/7",
        ];
        return defaults
            .iter()
            .map(|item| IpCidr::parse(item))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| ConfigError::Invalid("TRUSTED_PROXIES", err));
    }
    if !trust_proxy {
        return Err(ConfigError::Invalid(
            "TRUSTED_PROXIES",
            "TRUST_PROXY=false 时必须留空 TRUSTED_PROXIES".to_string(),
        ));
    }
    raw.split(',')
        .map(IpCidr::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| ConfigError::Invalid("TRUSTED_PROXIES", err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_proxy_list_fails_closed_when_proxy_disabled() {
        assert!(parse_trusted_proxy_list(false, "").unwrap().is_empty());
        assert!(parse_trusted_proxy_list(false, "127.0.0.1").is_err());
        assert_eq!(
            parse_trusted_proxy_list(true, "127.0.0.1,10.0.0.0/8")
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn ip_cidr_parses_and_matches_ranges() {
        let cidr = IpCidr::parse("192.168.1.10/24").unwrap();
        assert!(cidr.contains("192.168.1.0".parse().unwrap()));
        assert!(cidr.contains("192.168.1.255".parse().unwrap()));
        assert!(!cidr.contains("192.168.2.1".parse().unwrap()));

        let single = IpCidr::parse("127.0.0.1").unwrap();
        assert!(single.contains("127.0.0.1".parse().unwrap()));
        assert!(!single.contains("127.0.0.2".parse().unwrap()));

        let ipv6 = IpCidr::parse("fc00::/7").unwrap();
        assert!(ipv6.contains("fd00::1".parse().unwrap()));
        assert!(!ipv6.contains("fe00::1".parse().unwrap()));
    }

    #[test]
    fn ip_cidr_rejects_invalid_values() {
        assert!(IpCidr::parse("192.168.1.1/33").is_err());
        assert!(IpCidr::parse("192.168.1.1/not-number").is_err());
        assert!(IpCidr::parse("not-an-ip/24").is_err());
    }

    fn fernet_key(seed: u8) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE.encode([seed; 32])
    }

    #[test]
    fn missing_secret_key_fails_closed_by_default() {
        assert!(matches!(
            resolve_app_secret_key(None, false),
            Err(ConfigError::MissingSecretKey)
        ));
        assert!(matches!(
            resolve_app_secret_key(Some("   "), false),
            Err(ConfigError::MissingSecretKey)
        ));
    }

    #[test]
    fn missing_secret_key_allowed_only_when_opted_in() {
        assert_eq!(resolve_app_secret_key(None, true).unwrap(), None);
        assert_eq!(resolve_app_secret_key(Some(""), true).unwrap(), None);
    }

    #[test]
    fn secret_key_is_trimmed_and_validated() {
        let key = fernet_key(0x11);
        assert_eq!(
            resolve_app_secret_key(Some(&format!("  {key}  ")), false).unwrap(),
            Some(key)
        );
        assert!(matches!(
            resolve_app_secret_key(Some("not-a-key"), false),
            Err(ConfigError::Crypto(crate::crypto::CryptoError::InvalidKey))
        ));
    }

    #[test]
    fn app_mode_parses_known_values() {
        assert_eq!(app_mode_from_str("all").unwrap(), AppMode::All);
        assert_eq!(app_mode_from_str("web").unwrap(), AppMode::Web);
        assert_eq!(app_mode_from_str("worker").unwrap(), AppMode::Worker);
        // 大小写与首尾空白不敏感
        assert_eq!(app_mode_from_str("  WORKER ").unwrap(), AppMode::Worker);
    }

    #[test]
    fn app_mode_rejects_unknown_value() {
        assert!(app_mode_from_str("server").is_err());
        assert!(app_mode_from_str("").is_err());
    }

    #[test]
    fn shard_indices_parse_comma_separated() {
        assert_eq!(parse_shard_indices("0", 4).unwrap(), vec![0]);
        assert_eq!(parse_shard_indices("0,2", 4).unwrap(), vec![0, 2]);
        assert_eq!(parse_shard_indices(" 3 , 1 ", 4).unwrap(), vec![3, 1]);
    }

    #[test]
    fn shard_indices_reject_invalid_values() {
        // 超出范围
        assert!(parse_shard_indices("4", 4).is_err());
        // 重复
        assert!(parse_shard_indices("1,1", 4).is_err());
        // 空项 / 非数字 / 空列表
        assert!(parse_shard_indices("0,", 4).is_err());
        assert!(parse_shard_indices("x", 4).is_err());
        assert!(parse_shard_indices("", 4).is_err());
    }

    #[test]
    fn worker_shards_validate_range() {
        assert_eq!(validate_worker_shards(1).unwrap(), 1);
        assert_eq!(
            validate_worker_shards(MAX_WORKER_SHARDS).unwrap(),
            MAX_WORKER_SHARDS
        );
        // 0 与超过上限非法。
        assert!(validate_worker_shards(0).is_err());
        assert!(validate_worker_shards(MAX_WORKER_SHARDS + 1).is_err());
    }

    #[test]
    fn worker_health_bind_parses_worker_mode_only() {
        let explicit = worker_health_addr_from_raw(AppMode::Worker, 3000, Some("127.0.0.1:3001"))
            .expect("合法地址应解析成功");
        assert_eq!(
            explicit,
            Some("127.0.0.1:3001".parse::<SocketAddr>().unwrap())
        );

        let default = worker_health_addr_from_raw(AppMode::Worker, 3100, None)
            .expect("worker 默认地址应生成");
        assert_eq!(
            default,
            Some("127.0.0.1:3100".parse::<SocketAddr>().unwrap())
        );

        assert_eq!(
            worker_health_addr_from_raw(AppMode::Worker, 3000, Some("[::1]:3001"))
                .expect("IPv6 回环地址应解析成功"),
            Some("[::1]:3001".parse::<SocketAddr>().unwrap())
        );
        assert!(worker_health_addr_from_raw(AppMode::Worker, 3000, Some("bad")).is_err());
        for non_loopback in ["0.0.0.0:3001", "[::]:3001", "192.168.1.10:3001"] {
            assert!(
                matches!(
                    worker_health_addr_from_raw(AppMode::Worker, 3000, Some(non_loopback)),
                    Err(ConfigError::Invalid("WORKER_HEALTH_BIND", _))
                ),
                "非回环地址必须拒绝: {non_loopback}"
            );
        }
        assert!(matches!(
            worker_health_addr_from_raw(AppMode::All, 3000, Some("127.0.0.1:3001")),
            Err(ConfigError::Invalid("WORKER_HEALTH_BIND", _))
        ));
        assert_eq!(
            worker_health_addr_from_raw(AppMode::All, 3000, None).unwrap(),
            None
        );
    }

    /// 环境变量测试串行锁：`Config::from_env` 读取进程级环境变量。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `Config::from_env` 读取的全部环境变量。
    ///
    /// 测试开始前统一清空并记录原值，避免宿主环境（例如 CI 导出的 `PORT`）
    /// 影响默认值断言，也避免用例之间互相污染。
    const CONFIG_ENV_KEYS: &[&str] = &[
        "MYSQL_URL",
        "APP_SECRET_KEY",
        "ALLOW_PLAINTEXT_SECRETS",
        "APP_NAME",
        "COOKIE_NAME",
        "BOOTSTRAP_ADMIN_EMAIL",
        "BOOTSTRAP_ADMIN_PASSWORD",
        "QQ_ALLOWED_HOSTS",
        "DB_POOL_SIZE",
        "DB_MAX_OVERFLOW",
        "DB_POOL_TIMEOUT",
        "PUSH_QUEUE_MAX",
        "PUSH_QUEUE_MAX_PER_USER",
        "APP_MODE",
        "WORKER_SHARDS",
        "WORKER_SHARD_INDEX",
        "RETENTION_SESSIONS_DAYS",
        "RETENTION_EMAIL_CODES_DAYS",
        "RETENTION_EMAIL_GUARDS_DAYS",
        "RETENTION_AUDIT_DAYS",
        "RETENTION_PUSH_LOGS_DAYS",
        "RETENTION_PUSH_PREVIEW_DAYS",
        "RETENTION_DELIVERY_NOTICE_DAYS",
        "RETENTION_SYSTEM_ALERT_DAYS",
        "RETENTION_WECHAT_PENDING_DAYS",
        "RETENTION_INTERVAL_HOURS",
        "TRUST_PROXY",
        "TRUSTED_PROXIES",
        "STATIC_DIR",
        "PORT",
        "WORKER_HEALTH_BIND",
        "WORKERS",
    ];

    /// 环境变量 RAII 守卫：清空托管键，析构时按原值恢复（含 panic 展开）。
    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn clear() -> Self {
            let saved = CONFIG_ENV_KEYS
                .iter()
                .map(|key| (*key, env::var_os(key)))
                .collect();
            for key in CONFIG_ENV_KEYS {
                // SAFETY: 所有环境变量用例都持有 ENV_LOCK，串行读写进程环境。
                unsafe { env::remove_var(key) };
            }
            Self { saved }
        }

        fn set(&self, key: &'static str, value: &str) {
            debug_assert!(CONFIG_ENV_KEYS.contains(&key), "未登记的环境变量 {key}");
            // SAFETY: 调用方持有 ENV_LOCK。
            unsafe { env::set_var(key, value) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..).rev() {
                // SAFETY: 调用方持有 ENV_LOCK，恢复原始环境变量。
                match value {
                    Some(value) => unsafe { env::set_var(key, value) },
                    None => unsafe { env::remove_var(key) },
                }
            }
        }
    }

    /// 在干净环境中装载 `Config`；默认注入最小可启动配置，`pairs` 逐项覆盖。
    fn config_from_env(pairs: &[(&'static str, &str)]) -> Result<Config, ConfigError> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let env = EnvGuard::clear();
        env.set(
            "MYSQL_URL",
            "mysql://user:password@127.0.0.1:3306/qbot_test",
        );
        env.set("ALLOW_PLAINTEXT_SECRETS", "true");
        for (key, value) in pairs {
            env.set(key, value);
        }
        Config::from_env()
    }

    #[test]
    fn config_defaults_match_documented_values() {
        let config = config_from_env(&[]).expect("默认配置应装载成功");
        assert_eq!(DEFAULT_STATIC_DIR, "./web/out");
        assert_eq!(DEFAULT_APP_NAME, "QBotMessager");
        assert_eq!(DEFAULT_COOKIE_NAME, "sid");
        assert_eq!(DEFAULT_QQ_ALLOWED_HOSTS, "api.bot.qq.com");
        assert_eq!(DEFAULT_PORT, 3000);

        assert_eq!(config.app_secret_key, None);
        assert_eq!(config.app_name, DEFAULT_APP_NAME);
        assert_eq!(config.cookie_name, DEFAULT_COOKIE_NAME);
        assert!(config.bootstrap_admin_email.is_empty());
        assert!(config.bootstrap_admin_password.is_empty());
        assert_eq!(config.qq_allowed_hosts, vec![DEFAULT_QQ_ALLOWED_HOSTS]);
        assert_eq!(config.db_pool_size, 10);
        assert_eq!(config.db_max_overflow, 20);
        assert_eq!(config.db_pool_timeout, 10);
        assert_eq!(config.push_queue_max, 200);
        assert_eq!(
            config.push_queue_max_per_user,
            crate::services::queue::DEFAULT_MAX_PENDING_PER_USER
        );
        assert_eq!(config.app_mode, AppMode::All);
        assert_eq!(config.worker_shards, 1);
        assert_eq!(config.worker_shard_indices, vec![0]);
        assert!(!config.trust_proxy);
        assert!(config.trusted_proxies.is_empty());
        assert_eq!(config.static_dir, PathBuf::from(DEFAULT_STATIC_DIR));
        assert_eq!(config.http_port, DEFAULT_PORT);
        assert_eq!(config.worker_health_addr, None);
        assert_eq!(config.actix_workers, default_actix_workers());

        let retention = RetentionPolicy::default();
        assert_eq!(config.retention.sessions_days, retention.sessions_days);
        assert_eq!(
            config.retention.email_codes_days,
            retention.email_codes_days
        );
        assert_eq!(
            config.retention.email_guards_days,
            retention.email_guards_days
        );
        assert_eq!(config.retention.audit_days, retention.audit_days);
        assert_eq!(config.retention.push_logs_days, retention.push_logs_days);
        assert_eq!(
            config.retention.push_preview_days,
            retention.push_preview_days
        );
        assert_eq!(
            config.retention.delivery_notice_days,
            retention.delivery_notice_days
        );
        assert_eq!(
            config.retention.system_alert_days,
            retention.system_alert_days
        );
        assert_eq!(
            config.retention.wechat_pending_days,
            retention.wechat_pending_days
        );
        assert_eq!(config.retention.interval_hours, retention.interval_hours);
    }

    #[test]
    fn port_defaults_and_invalid_values_fall_back_to_3000() {
        assert_eq!(config_from_env(&[]).unwrap().http_port, DEFAULT_PORT);
        for raw in ["abc", "65536", "-1", "  "] {
            let config = config_from_env(&[("PORT", raw)]).expect("非法端口应回退默认值");
            assert_eq!(config.http_port, DEFAULT_PORT, "PORT={raw}");
        }
        assert_eq!(config_from_env(&[("PORT", "0")]).unwrap().http_port, 0);
        assert_eq!(
            config_from_env(&[("PORT", " 8080 ")]).unwrap().http_port,
            8080
        );
    }

    #[test]
    fn static_dir_and_worker_health_defaults_follow_app_mode() {
        for mode in ["all", "web"] {
            let config = config_from_env(&[("APP_MODE", mode)]).unwrap();
            assert_eq!(config.app_mode, app_mode_from_str(mode).unwrap());
            assert_eq!(config.static_dir, PathBuf::from(DEFAULT_STATIC_DIR));
            assert_eq!(config.worker_health_addr, None);
        }

        let worker = config_from_env(&[("APP_MODE", "worker")]).unwrap();
        assert_eq!(worker.app_mode, AppMode::Worker);
        assert_eq!(worker.static_dir, PathBuf::new());
        assert_eq!(
            worker.worker_health_addr,
            Some("127.0.0.1:3000".parse::<SocketAddr>().unwrap())
        );

        let worker_custom = config_from_env(&[
            ("APP_MODE", "worker"),
            ("STATIC_DIR", " /srv/qbot/out "),
            ("PORT", "0"),
            ("WORKER_HEALTH_BIND", "127.0.0.1:3100"),
        ])
        .unwrap();
        assert_eq!(worker_custom.static_dir, PathBuf::from("/srv/qbot/out"));
        assert_eq!(worker_custom.http_port, 0);
        assert_eq!(
            worker_custom.worker_health_addr,
            Some("127.0.0.1:3100".parse::<SocketAddr>().unwrap())
        );

        let all_custom =
            config_from_env(&[("APP_MODE", "all"), ("STATIC_DIR", "/srv/qbot/out")]).unwrap();
        assert_eq!(all_custom.static_dir, PathBuf::from("/srv/qbot/out"));
    }

    #[test]
    fn qq_allowed_hosts_defaults_and_overrides() {
        assert_eq!(
            config_from_env(&[]).unwrap().qq_allowed_hosts,
            vec!["api.bot.qq.com"]
        );
        assert_eq!(
            config_from_env(&[("QQ_ALLOWED_HOSTS", " api.bot.qq.com, qq.example.com ,, ")])
                .unwrap()
                .qq_allowed_hosts,
            vec!["api.bot.qq.com", "qq.example.com"]
        );
    }

    #[test]
    fn workers_invalid_or_zero_fall_back_to_cpu_default() {
        let fallback = default_actix_workers();
        assert_eq!(config_from_env(&[]).unwrap().actix_workers, fallback);
        for raw in ["abc", "0", "-2", "  "] {
            let config = config_from_env(&[("WORKERS", raw)]).expect("非法 WORKERS 应回退默认值");
            assert_eq!(config.actix_workers, fallback, "WORKERS={raw}");
        }
        assert_eq!(
            config_from_env(&[("WORKERS", "4")]).unwrap().actix_workers,
            4
        );
    }

    #[test]
    fn worker_shards_and_indices_validate_boundaries_from_env() {
        let default = config_from_env(&[]).unwrap();
        assert_eq!(default.worker_shards, 1);
        assert_eq!(default.worker_shard_indices, vec![0]);

        // 多分片但未显式设置索引时默认只消费分片 0。
        let implicit = config_from_env(&[("WORKER_SHARDS", "2")]).unwrap();
        assert_eq!(implicit.worker_shards, 2);
        assert_eq!(implicit.worker_shard_indices, vec![0]);

        let max = MAX_WORKER_SHARDS.to_string();
        let last = (MAX_WORKER_SHARDS - 1).to_string();
        let at_max =
            config_from_env(&[("WORKER_SHARDS", &max), ("WORKER_SHARD_INDEX", &last)]).unwrap();
        assert_eq!(at_max.worker_shards, MAX_WORKER_SHARDS);
        assert_eq!(at_max.worker_shard_indices, vec![MAX_WORKER_SHARDS - 1]);

        for invalid_shards in ["0".to_string(), (MAX_WORKER_SHARDS + 1).to_string()] {
            assert!(
                matches!(
                    config_from_env(&[("WORKER_SHARDS", &invalid_shards)]),
                    Err(ConfigError::Invalid("WORKER_SHARDS", _))
                ),
                "WORKER_SHARDS={invalid_shards} 应被拒绝"
            );
        }
        for invalid_index in ["2", "-1", "x", "0,0", "0,"] {
            assert!(
                matches!(
                    config_from_env(&[
                        ("WORKER_SHARDS", "2"),
                        ("WORKER_SHARD_INDEX", invalid_index),
                    ]),
                    Err(ConfigError::Invalid("WORKER_SHARD_INDEX", _))
                ),
                "WORKER_SHARD_INDEX={invalid_index} 应被拒绝"
            );
        }
    }

    #[test]
    fn worker_health_bind_and_proxy_and_mode_validation_from_env() {
        assert!(matches!(
            config_from_env(&[
                ("APP_MODE", "worker"),
                ("WORKER_HEALTH_BIND", "0.0.0.0:3100"),
            ]),
            Err(ConfigError::Invalid("WORKER_HEALTH_BIND", _))
        ));
        assert!(matches!(
            config_from_env(&[
                ("APP_MODE", "all"),
                ("WORKER_HEALTH_BIND", "127.0.0.1:3100"),
            ]),
            Err(ConfigError::Invalid("WORKER_HEALTH_BIND", _))
        ));
        assert!(matches!(
            config_from_env(&[("APP_MODE", "server")]),
            Err(ConfigError::Invalid("APP_MODE", _))
        ));

        let proxied = config_from_env(&[("TRUST_PROXY", "true")]).unwrap();
        assert!(proxied.trust_proxy);
        assert!(!proxied.trusted_proxies.is_empty());
        assert!(matches!(
            config_from_env(&[("TRUST_PROXY", "false"), ("TRUSTED_PROXIES", "127.0.0.1")]),
            Err(ConfigError::Invalid("TRUSTED_PROXIES", _))
        ));
    }
}
