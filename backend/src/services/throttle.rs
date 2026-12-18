//! 进程内限速器：滑动窗口 QPS/QPM + 最小发送间隔，以及登录失败计数限速。
//!
//! QQ 主动消息频控是账号级的：同一账号落单分片（单进程限流器），`all` 模式要求单副本；水平扩容前需重新设计。
//!
//! 频控（内存令牌桶）：
//! - `RateLimiter`：只有记账在锁内完成，等待在锁外进行；
//! - `AttemptLimiter`：回环或空 IP 只计 `(来源, 账号)` 维度；
//! - `IssueLimiter`：验证码发码按来源地址计数，取许可与计数在同一把锁内完成。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// QPS 滑动窗口长度。
const SECOND_WINDOW: Duration = Duration::from_secs(1);
/// QPM 滑动窗口长度。
const MINUTE_WINDOW: Duration = Duration::from_secs(60);
/// 等待的下限（秒），避免忙等。
const MIN_SLEEP: Duration = Duration::from_millis(10);

/// 限流器的可变状态。
#[derive(Debug)]
struct LimiterState {
    qps: u32,
    qpm: u32,
    min_interval: Duration,
    second_window: VecDeque<Instant>,
    minute_window: VecDeque<Instant>,
    last_sent: Option<Instant>,
}

/// QQ 发送频控：滑动窗口 QPS + QPM + 最小发送间隔。
#[derive(Debug)]
pub struct RateLimiter {
    state: Mutex<LimiterState>,
}

impl RateLimiter {
    /// 创建限流器。
    pub fn new(qps: u32, qpm: u32, min_interval: Duration) -> Self {
        Self {
            state: Mutex::new(LimiterState {
                qps: qps.max(1),
                qpm: qpm.max(1),
                min_interval,
                second_window: VecDeque::new(),
                minute_window: VecDeque::new(),
                last_sent: None,
            }),
        }
    }

    /// 获取一次发送许可（阻塞直到满足频率限制）。
    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut state = lock(&self.state);
                let now = Instant::now();
                prune(&mut state, now);
                let mut wait = Duration::ZERO;
                if state.second_window.len() as u32 >= state.qps {
                    wait = wait.max(until(state.second_window[0] + SECOND_WINDOW, now));
                }
                if state.minute_window.len() as u32 >= state.qpm {
                    wait = wait.max(until(state.minute_window[0] + MINUTE_WINDOW, now));
                }
                if let Some(last_sent) = state.last_sent {
                    wait = wait.max(until(last_sent + state.min_interval, now));
                }
                if wait.is_zero() {
                    state.last_sent = Some(now);
                    state.second_window.push_back(now);
                    state.minute_window.push_back(now);
                    return;
                }
                wait
            };
            tokio::time::sleep(wait.max(MIN_SLEEP)).await;
        }
    }

    /// 更新参数但保留已有窗口，避免瞬时放行双倍配额。
    pub fn configure(&self, qps: u32, qpm: u32, min_interval: Duration) {
        let mut state = lock(&self.state);
        state.qps = qps.max(1);
        state.qpm = qpm.max(1);
        state.min_interval = min_interval;
    }

    /// 当前 QPS 配额。
    pub fn qps(&self) -> u32 {
        lock(&self.state).qps
    }

    /// 当前 QPM 配额。
    pub fn qpm(&self) -> u32 {
        lock(&self.state).qpm
    }

    /// 当前最小发送间隔。
    pub fn min_interval(&self) -> Duration {
        lock(&self.state).min_interval
    }
}

/// 按 key（机器人）分配独立限流器。
///
/// QQ 的主动消息频控按机器人（AppID）维度计算，多个用户共用一条全局配额会互相
/// 拖慢，因此每个 QQ AppID 各维护一份窗口。键沿用 QqClient 的
/// `app:<host>:<appid>` 约定。
#[derive(Debug)]
pub struct LimiterRegistry {
    defaults: Mutex<RegistryDefaults>,
    limiters: DashMap<String, Arc<RateLimiter>>,
}

/// 新建限流器的默认参数。
#[derive(Debug, Clone, Copy)]
struct RegistryDefaults {
    qps: u32,
    qpm: u32,
    min_interval: Duration,
}

impl LimiterRegistry {
    /// 创建注册表。
    pub fn new(qps: u32, qpm: u32, min_interval: Duration) -> Self {
        Self {
            defaults: Mutex::new(RegistryDefaults {
                qps: qps.max(1),
                qpm: qpm.max(1),
                min_interval,
            }),
            limiters: DashMap::new(),
        }
    }

    /// 取（必要时创建）某个 key 的限流器。
    pub fn get(&self, key: &str) -> Arc<RateLimiter> {
        if let Some(limiter) = self.limiters.get(key) {
            return limiter.clone();
        }
        let defaults = *lock(&self.defaults);
        let limiter = Arc::new(RateLimiter::new(
            defaults.qps,
            defaults.qpm,
            defaults.min_interval,
        ));
        self.limiters
            .entry(key.to_string())
            .or_insert_with(|| limiter.clone())
            .clone()
    }

    /// 采用新的频控参数；保留已有窗口，避免瞬时放行双倍配额。
    pub fn configure(&self, qps: u32, qpm: u32, min_interval: Duration) {
        {
            let mut defaults = lock(&self.defaults);
            defaults.qps = qps.max(1);
            defaults.qpm = qpm.max(1);
            defaults.min_interval = min_interval;
        }
        for limiter in self.limiters.iter() {
            limiter.configure(qps, qpm, min_interval);
        }
    }
}

/// 登录失败计数限速。
///
/// 同时按 (客户端 IP, 账号) 与 客户端 IP 两个维度计数：前者拦针对单个账号的爆破，
/// 后者拦大范围撞库；因为按组合计数，攻击者无法只靠一个来源锁死他人账号。
/// 客户端地址无法区分来源时只启用前一个维度。
///
/// 计数保存在进程内；`all` 模式要求单副本，水平扩容前需重新设计。
#[derive(Debug)]
pub struct AttemptLimiter {
    state: Mutex<AttemptState>,
}

/// 登录失败计数的可变状态。
#[derive(Debug)]
struct AttemptState {
    pair_limit: u32,
    ip_limit: u32,
    window_seconds: u64,
    failures: HashMap<String, VecDeque<Instant>>,
}

/// 计数桶数量的上限：超过后先清理过期桶，仍超限则淘汰最旧的桶到半量。
///
/// 只清过期桶不足以限制键数量——攻击者用大量唯一账号制造失败时所有桶都是新鲜的，
/// 因此清理后必须继续淘汰，否则每次失败都会触发一次 O(n) 全表扫描且键数量无上限。
const MAX_KEYS: usize = 4096;

impl AttemptLimiter {
    /// 创建限速器。
    pub fn new(pair_limit: u32, ip_limit: u32, window_seconds: u64) -> Self {
        Self {
            state: Mutex::new(AttemptState {
                pair_limit: pair_limit.max(1),
                ip_limit: ip_limit.max(1),
                window_seconds: window_seconds.max(1),
                failures: HashMap::new(),
            }),
        }
    }

    /// 更新阈值与窗口长度。
    pub fn configure(&self, pair_limit: u32, ip_limit: u32, window_seconds: u64) {
        let mut state = lock(&self.state);
        state.pair_limit = pair_limit.max(1);
        state.ip_limit = ip_limit.max(1);
        state.window_seconds = window_seconds.max(1);
    }

    /// 检查是否还能继续尝试。
    ///
    /// 超限时返回还需等待的时长。
    pub fn check(&self, ip: Option<&str>, account: &str) -> Result<(), Duration> {
        let wait = self.remaining_wait(ip, account);
        if wait > 0 {
            Err(Duration::from_secs(wait))
        } else {
            Ok(())
        }
    }

    /// 超限时返回还需等待的秒数，未超限返回 0。
    pub fn remaining_wait(&self, ip: Option<&str>, account: &str) -> u64 {
        let now = Instant::now();
        let mut state = lock(&self.state);
        let pair = prune_bucket(&mut state, &pair_key(ip, account), now);
        let mut wait = wait_of(&pair, now, state.pair_limit, state.window_seconds);
        if !is_shared_peer(ip) {
            let by_ip = prune_bucket(&mut state, &ip_key(ip), now);
            wait = wait.max(wait_of(&by_ip, now, state.ip_limit, state.window_seconds));
        }
        wait
    }

    /// 记录一次失败。
    pub fn record_failure(&self, ip: Option<&str>, account: &str) {
        let now = Instant::now();
        let mut state = lock(&self.state);
        let mut keys = vec![pair_key(ip, account)];
        if !is_shared_peer(ip) {
            keys.push(ip_key(ip));
        }
        for key in keys {
            state.failures.entry(key).or_default().push_back(now);
        }
        if state.failures.len() > MAX_KEYS {
            prune_all(&mut state, now);
        }
    }

    /// 登录成功后清掉该 (IP, 账号) 的计数；IP 维度保留，避免靠偶发成功绕过。
    pub fn reset(&self, ip: Option<&str>, account: &str) {
        let mut state = lock(&self.state);
        state.failures.remove(&pair_key(ip, account));
    }
}

/// 验证码发码限速：按来源地址限制单位时间内的发码次数。
///
/// 发码接口未登录即可调用，若不按来源限速，调用者可以对大量邮箱触发邮件发送，
/// 造成邮件费用、发件域信誉与用户收件箱骚扰。这里按客户端地址计数：同一来源在
/// 一个窗口内最多发起 `limit` 次发码请求，超出直接拒绝。
///
/// 取许可与计数在同一把锁内完成，并发请求无法绕过上限。
/// 计数保存在进程内；`all` 模式要求单副本，水平扩容前需重新设计。
#[derive(Debug)]
pub struct IssueLimiter {
    state: Mutex<IssueState>,
}

/// 发码计数的可变状态。
#[derive(Debug)]
struct IssueState {
    limit: u32,
    window_seconds: u64,
    sources: HashMap<String, VecDeque<Instant>>,
}

/// 计数来源数量的上限，超过后清理过期来源，仍超限则淘汰计数最早的来源。
const MAX_SOURCES: usize = 4096;

impl IssueLimiter {
    /// 创建限速器。
    pub fn new(limit: u32, window_seconds: u64) -> Self {
        Self {
            state: Mutex::new(IssueState {
                limit: limit.max(1),
                window_seconds: window_seconds.max(1),
                sources: HashMap::new(),
            }),
        }
    }

    /// 更新阈值与窗口长度；保留已有计数，避免瞬时放行双倍配额。
    pub fn configure(&self, limit: u32, window_seconds: u64) {
        let mut state = lock(&self.state);
        state.limit = limit.max(1);
        state.window_seconds = window_seconds.max(1);
    }

    /// 取一次发码许可；超限返回还需等待的时长。
    pub fn try_acquire(&self, source: Option<&str>) -> Result<(), Duration> {
        let now = Instant::now();
        let mut state = lock(&self.state);
        let limit = state.limit;
        let window_seconds = state.window_seconds;
        let key = source.unwrap_or("-");
        let bucket = state.sources.entry(key.to_string()).or_default();
        while let Some(&oldest) = bucket.front() {
            if now.duration_since(oldest).as_secs() >= window_seconds {
                bucket.pop_front();
            } else {
                break;
            }
        }
        if bucket.len() as u32 >= limit {
            let wait = wait_of(bucket, now, limit, window_seconds);
            return Err(Duration::from_secs(wait));
        }
        bucket.push_back(now);
        if state.sources.len() > MAX_SOURCES {
            prune_sources(&mut state, now);
        }
        Ok(())
    }
}

/// 判断客户端地址能否区分来源。
///
/// 空地址与回环地址（同宿反向代理、容器内转发）无法区分具体用户，按 IP 计数会把
/// 所有用户算作同一个来源：一次撞库就能把所有账号一起锁死，因此只按 (来源, 账号)
/// 计数。
///
/// `TRUST_PROXY=false` 时反向代理后的对端是网桥网关而非回环地址，这里不会豁免；
/// 是否合并额度由部署决定，代码不做兜底（进程内无法区分「一个反代」与「一群内网
/// 客户端」），由部署文档与请求期告警提示。
fn is_shared_peer(ip: Option<&str>) -> bool {
    let Some(ip) = ip else {
        return true;
    };
    if ip.is_empty() {
        return true;
    }
    if ip == "::1" || ip == "localhost" {
        return true;
    }
    ip.starts_with("127.")
}

/// `(来源, 账号)` 维度的键。
fn pair_key(ip: Option<&str>, account: &str) -> String {
    format!("pair:{}|{account}", ip.unwrap_or("-"))
}

/// IP 维度的键。
fn ip_key(ip: Option<&str>) -> String {
    format!("ip:{}", ip.unwrap_or("-"))
}

/// 距离目标时刻还有多久（已过则为零）。
fn until(target: Instant, now: Instant) -> Duration {
    target.checked_duration_since(now).unwrap_or(Duration::ZERO)
}

/// 加锁；锁中毒时取回内部值继续用（限流计数不值得因此 panic）。
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// 清理滑出窗口的记账。
fn prune(state: &mut LimiterState, now: Instant) {
    while let Some(&oldest) = state.second_window.front() {
        if now.duration_since(oldest) >= SECOND_WINDOW {
            state.second_window.pop_front();
        } else {
            break;
        }
    }
    while let Some(&oldest) = state.minute_window.front() {
        if now.duration_since(oldest) >= MINUTE_WINDOW {
            state.minute_window.pop_front();
        } else {
            break;
        }
    }
}

/// 清理某个键下过期的失败记录；桶空了就把键删掉。
fn prune_bucket(state: &mut AttemptState, key: &str, now: Instant) -> VecDeque<Instant> {
    let Some(bucket) = state.failures.get_mut(key) else {
        return VecDeque::new();
    };
    while let Some(&oldest) = bucket.front() {
        if now.duration_since(oldest).as_secs() >= state.window_seconds {
            bucket.pop_front();
        } else {
            break;
        }
    }
    let snapshot = bucket.clone();
    if snapshot.is_empty() {
        state.failures.remove(key);
    }
    snapshot
}

/// 桶未达上限时返回 0；超限时返回还需等待的秒数。
fn wait_of(bucket: &VecDeque<Instant>, now: Instant, limit: u32, window_seconds: u64) -> u64 {
    if (bucket.len() as u32) < limit {
        return 0;
    }
    let Some(&oldest) = bucket.front() else {
        return 0;
    };
    let elapsed = now.duration_since(oldest).as_secs_f64();
    let remaining = (window_seconds as f64 - elapsed).max(0.0);
    let seconds = remaining as u64 + 1;
    seconds.max(1)
}

/// 清理所有过期的失败记录；仍然超限时淘汰时间戳最旧的桶，直到降到半量。
///
/// 一次淘汰到半量而不是逐个淘汰，可以把后续的全表扫描摊销到 `MAX_KEYS / 2` 次
/// 新键上，避免每次失败都退化成 O(n)。
fn prune_all(state: &mut AttemptState, now: Instant) {
    let keys: Vec<String> = state.failures.keys().cloned().collect();
    for key in keys {
        prune_bucket(state, &key, now);
    }
    // `prune_bucket` 已删除空桶，这里再兜一次底，防止残留空桶让淘汰循环空转。
    state.failures.retain(|_, bucket| !bucket.is_empty());
    while state.failures.len() > MAX_KEYS / 2 {
        let Some(oldest) = state
            .failures
            .iter()
            .filter_map(|(key, bucket)| bucket.front().map(|stamp| (*stamp, key.clone())))
            .min_by_key(|(stamp, _)| *stamp)
            .map(|(_, key)| key)
        else {
            break;
        };
        state.failures.remove(&oldest);
    }
}

/// 清理过期的发码来源；仍然超限时淘汰计数最早的来源。
///
/// 来源过多时整体清空会一次性放行所有来源，因此只淘汰最早的那个。
fn prune_sources(state: &mut IssueState, now: Instant) {
    for bucket in state.sources.values_mut() {
        while let Some(&oldest) = bucket.front() {
            if now.duration_since(oldest).as_secs() >= state.window_seconds {
                bucket.pop_front();
            } else {
                break;
            }
        }
    }
    state.sources.retain(|_, bucket| !bucket.is_empty());
    while state.sources.len() > MAX_SOURCES {
        let Some(oldest) = state
            .sources
            .iter()
            .filter_map(|(key, bucket)| bucket.front().map(|stamp| (*stamp, key.clone())))
            .min_by_key(|(stamp, _)| *stamp)
            .map(|(_, key)| key)
        else {
            break;
        };
        state.sources.remove(&oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn min_interval_spacing() {
        let limiter = RateLimiter::new(50, 600, Duration::from_millis(50));
        let started = Instant::now();
        for _ in 0..3 {
            limiter.acquire().await;
        }
        assert!(started.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn qps_window_blocks_burst() {
        let limiter = RateLimiter::new(2, 600, Duration::ZERO);
        let started = Instant::now();
        for _ in 0..3 {
            limiter.acquire().await;
        }
        // 第 3 次必须等到窗口滑出，约 1s
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    #[tokio::test]
    async fn concurrent_acquire_is_serialized() {
        let limiter = Arc::new(RateLimiter::new(50, 600, Duration::from_millis(20)));
        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..3 {
            let limiter = limiter.clone();
            handles.push(tokio::spawn(async move { limiter.acquire().await }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[tokio::test]
    async fn registry_gives_each_bot_its_own_window() {
        let registry = LimiterRegistry::new(2, 600, Duration::ZERO);

        let first = registry.get("bot:1");
        assert!(Arc::ptr_eq(&first, &registry.get("bot:1")));
        assert!(!Arc::ptr_eq(&first, &registry.get("bot:2")));

        // 第一个机器人用满自己的 QPS 窗口，不影响第二个机器人
        first.acquire().await;
        first.acquire().await;
        let started = Instant::now();
        registry.get("bot:2").acquire().await;
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn registry_configure_keeps_windows() {
        let registry = LimiterRegistry::new(2, 600, Duration::ZERO);
        let limiter = registry.get("bot:1");
        limiter.acquire().await;
        limiter.acquire().await;
        // 收紧参数后已有窗口仍然保留：仍需等窗口滑出
        registry.configure(1, 600, Duration::ZERO);
        assert_eq!(limiter.qps(), 1);
        let started = Instant::now();
        limiter.acquire().await;
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    #[test]
    fn attempt_limiter_counts_per_pair_and_per_ip() {
        let limiter = AttemptLimiter::new(2, 10, 60);

        for _ in 0..2 {
            limiter.record_failure(Some("1.2.3.4"), "a@example.com");
        }
        assert!(limiter.remaining_wait(Some("1.2.3.4"), "a@example.com") > 0);
        // 同一 IP 下换账号仍可用，IP 额度还没用完
        assert_eq!(limiter.remaining_wait(Some("1.2.3.4"), "b@example.com"), 0);
        // 别的 IP 完全不受影响
        assert_eq!(limiter.remaining_wait(Some("5.6.7.8"), "a@example.com"), 0);
    }

    #[test]
    fn attempt_limiter_ip_budget_blocks_wide_sweep() {
        let limiter = AttemptLimiter::new(5, 3, 60);

        for index in 0..3 {
            limiter.record_failure(Some("1.2.3.4"), &format!("user{index}@example.com"));
        }
        assert!(limiter.remaining_wait(Some("1.2.3.4"), "fresh@example.com") > 0);
    }

    #[test]
    fn attempt_limiter_reset_clears_pair_only() {
        let limiter = AttemptLimiter::new(2, 10, 60);

        limiter.record_failure(Some("1.2.3.4"), "a@example.com");
        limiter.record_failure(Some("1.2.3.4"), "a@example.com");
        assert!(limiter.remaining_wait(Some("1.2.3.4"), "a@example.com") > 0);

        limiter.reset(Some("1.2.3.4"), "a@example.com");
        assert_eq!(limiter.remaining_wait(Some("1.2.3.4"), "a@example.com"), 0);
        // IP 维度的计数保留，避免靠偶发成功绕过
        for _ in 0..3 {
            limiter.record_failure(Some("1.2.3.4"), "b@example.com");
        }
        assert!(limiter.remaining_wait(Some("1.2.3.4"), "b@example.com") > 0);
    }

    #[test]
    fn attempt_limiter_ignores_ip_budget_for_shared_peer() {
        // 来源地址是回环（反代未透传客户端 IP）时，IP 维度会把所有用户算成一个人。
        let limiter = AttemptLimiter::new(5, 3, 60);

        for index in 0..10 {
            limiter.record_failure(Some("127.0.0.1"), &format!("user{index}@example.com"));
        }

        // 别的账号不受牵连，否则一次撞库会把所有人一起锁死
        assert_eq!(
            limiter.remaining_wait(Some("127.0.0.1"), "fresh@example.com"),
            0
        );
        // 同一账号仍然按组合计数限速
        for _ in 0..5 {
            limiter.record_failure(Some("127.0.0.1"), "user0@example.com");
        }
        assert!(limiter.remaining_wait(Some("127.0.0.1"), "user0@example.com") > 0);
    }

    #[test]
    fn check_returns_remaining_duration() {
        let limiter = AttemptLimiter::new(1, 10, 60);
        limiter.record_failure(Some("1.2.3.4"), "a@example.com");
        let wait = limiter.check(Some("1.2.3.4"), "a@example.com").unwrap_err();
        assert!(wait >= Duration::from_secs(1));
        assert!(limiter.check(Some("9.9.9.9"), "a@example.com").is_ok());
    }

    #[test]
    fn missing_ip_counts_pair_dimension_only() {
        let limiter = AttemptLimiter::new(2, 1, 60);
        for index in 0..5 {
            limiter.record_failure(None, &format!("user{index}@example.com"));
        }
        assert_eq!(limiter.remaining_wait(None, "fresh@example.com"), 0);
    }

    #[test]
    fn attempt_limiter_bounds_key_count() {
        // 窗口内所有桶都是新鲜的，清理过期桶无法降低键数量，必须淘汰最旧的键。
        let limiter = AttemptLimiter::new(2, 10, 3600);
        for index in 0..(MAX_KEYS + 10) {
            limiter.record_failure(None, &format!("u{index}"));
        }
        assert!(lock(&limiter.state).failures.len() < MAX_KEYS);
        // 淘汰后查询老键与新键都不应 panic。
        let _ = limiter.remaining_wait(None, "u0");
        let _ = limiter.remaining_wait(None, "u1");
    }

    #[test]
    fn issue_limiter_counts_per_source() {
        let limiter = IssueLimiter::new(2, 3600);

        assert!(limiter.try_acquire(Some("1.2.3.4")).is_ok());
        assert!(limiter.try_acquire(Some("1.2.3.4")).is_ok());
        let wait = limiter.try_acquire(Some("1.2.3.4")).unwrap_err();
        assert!(wait >= Duration::from_secs(1));
        // 别的来源不受牵连
        assert!(limiter.try_acquire(Some("5.6.7.8")).is_ok());
    }

    #[test]
    fn issue_limiter_shares_bucket_for_unknown_source() {
        let limiter = IssueLimiter::new(1, 3600);

        assert!(limiter.try_acquire(None).is_ok());
        assert!(limiter.try_acquire(None).is_err());
    }

    #[test]
    fn issue_limiter_concurrent_acquire_cannot_bypass_limit() {
        let limiter = Arc::new(IssueLimiter::new(5, 3600));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let limiter = limiter.clone();
            handles.push(std::thread::spawn(move || {
                limiter.try_acquire(Some("1.2.3.4")).is_ok()
            }));
        }
        let granted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|granted| *granted)
            .count();
        assert_eq!(granted, 5);
    }

    #[test]
    fn issue_limiter_window_expires() {
        let limiter = IssueLimiter::new(1, 1);

        assert!(limiter.try_acquire(Some("1.2.3.4")).is_ok());
        assert!(limiter.try_acquire(Some("1.2.3.4")).is_err());
        std::thread::sleep(Duration::from_millis(1100));
        assert!(limiter.try_acquire(Some("1.2.3.4")).is_ok());
    }

    #[test]
    fn issue_limiter_configure_keeps_counts() {
        let limiter = IssueLimiter::new(2, 3600);

        assert!(limiter.try_acquire(Some("1.2.3.4")).is_ok());
        limiter.configure(1, 3600);
        assert!(limiter.try_acquire(Some("1.2.3.4")).is_err());
    }

    #[test]
    fn issue_limiter_bounds_source_count() {
        let limiter = IssueLimiter::new(10, 3600);
        for index in 0..(MAX_SOURCES + 100) {
            let source = format!("10.0.{}.{}", index / 256, index % 256);
            assert!(limiter.try_acquire(Some(&source)).is_ok());
        }
        assert!(lock(&limiter.state).sources.len() <= MAX_SOURCES);
    }
}
