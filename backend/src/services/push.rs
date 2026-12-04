//! 一次 Webhook 推送的执行：QQ 发送与推送日志落库。
//!
//! Webhook（队列不可用时的同步回退）与 worker 共用这里的逻辑，
//! 因此任务所需字段全部放在 [`PushJob`] 里，不依赖请求上下文。
//!
//! 逐目标串行发送，每个目标发送后立即
//! 用短事务写一条日志。
//!
//! 两条调用路径的重试判据不同：
//! - worker 路径只要存在任一可重试失败就整体重试，重试沿用同一 `request_id`，
//!   已成功目标由 `sent_guards`（`request_id:target`）跳过；
//! - 同步回退路径的 `request_id` 每请求都新生成，重试会重复推送，因此不依据
//!   任何可重试标记重试，只按失败数量返回结果。

use std::time::Instant;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::MySqlPool;

use crate::crypto::decrypt_secret;
use crate::db::queries::{
    bots, channels,
    push_logs::{self, NewPushLog},
};
use crate::renderer::QqPayload;
use crate::services::qq::{DEFAULT_MAX_ATTEMPTS, QqClient, QqTarget};
use crate::services::queue::{JOB_EXPIRES_SECONDS, SentGuard};
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::throttle::RateLimiter;

/// 内容预览的最大字符数。
const PREVIEW_CHARS: usize = 200;

/// 一次推送任务；字段必须可序列化，便于写入队列交给 worker。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushJob {
    /// 请求 ID（`uuid4` 的 32 位十六进制）。
    pub request_id: String,
    /// 钩子类型。
    pub hook_type: String,
    /// 推送来源（用户自填）。
    pub push_source: String,
    /// 来源通道；通道删除后为 `None`。
    pub channel_id: Option<i64>,
    /// 机器人 ID。
    pub bot_id: i64,
    /// 机器人归属用户。
    pub owner_user_id: i64,
    /// QQ API 域名。
    pub bot_host: String,
    /// QQ AppID。
    pub bot_appid: String,
    /// QQ AppSecret 密文（worker 用主密钥解密，避免明文进入队列）。
    pub app_secret_cipher: String,
    /// 钩子原始消息类型。
    pub source_msgtype: String,
    /// QQ 消息类型：0 纯文本 / 2 Markdown。
    pub msg_type: i32,
    /// 纯文本内容。
    pub content: String,
    /// Markdown 内容。
    pub markdown: Option<String>,
    /// 推送目标。
    pub targets: Vec<QqTarget>,
    /// 入队时间（Unix 秒）。
    ///
    /// 旧版本队列行没有该字段，反序列化为 0；判龄会算出超龄并直接丢弃，不执行。
    #[serde(default)]
    pub enqueued_at: i64,
}

impl PushJob {
    /// 实际使用的 QQ API 域名：任务未指定时回落到运行期设置。
    pub fn qq_host<'a>(&'a self, settings: &'a RuntimeSettings) -> &'a str {
        if self.bot_host.is_empty() {
            settings.qq_host()
        } else {
            self.bot_host.as_str()
        }
    }

    /// QQ 凭据缓存与频控键（按 AppID 归属，多个机器人复用同一 AppID 时共享）。
    pub fn qq_account_key(&self, settings: &RuntimeSettings) -> String {
        crate::services::qq::account_key(self.qq_host(settings), &self.bot_appid)
    }
}

/// 队列任务执行前发现的目标上下文已不可用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushBlock {
    /// 机器人已删除。
    BotMissing,
    /// 机器人已停用。
    BotDisabled,
    /// 机器人归属与任务记录不一致。
    OwnerMismatch,
    /// 通道已删除。
    ChannelMissing,
    /// 通道已停用。
    ChannelDisabled,
    /// 通道不属于任务中的机器人。
    ChannelMismatch,
}

impl PushBlock {
    /// 推送日志错误码。
    fn code(self) -> &'static str {
        match self {
            Self::BotMissing => "bot_missing",
            Self::BotDisabled => "bot_disabled",
            Self::OwnerMismatch => "bot_owner_mismatch",
            Self::ChannelMissing => "channel_missing",
            Self::ChannelDisabled => "channel_disabled",
            Self::ChannelMismatch => "channel_mismatch",
        }
    }

    /// 对外错误信息。
    fn message(self) -> &'static str {
        match self {
            Self::BotMissing => "机器人配置已删除",
            Self::BotDisabled => "机器人配置已停用",
            Self::OwnerMismatch => "机器人归属已变更",
            Self::ChannelMissing => "推送通道已删除",
            Self::ChannelDisabled => "推送通道已停用",
            Self::ChannelMismatch => "推送通道与机器人不匹配",
        }
    }

    /// 写日志时保留的关联 ID；不存在的行必须置空，避免外键失败。
    fn log_ids(self, job: &PushJob) -> (Option<i64>, Option<i64>) {
        match self {
            Self::BotMissing | Self::OwnerMismatch => (None, None),
            Self::BotDisabled | Self::ChannelMissing | Self::ChannelMismatch => {
                (Some(job.bot_id), None)
            }
            Self::ChannelDisabled => (Some(job.bot_id), job.channel_id),
        }
    }
}

/// 目标是否已在上一轮送达；读不到标记时按未发送处理（宁可重发，也不丢消息）。
async fn already_sent(sent: Option<&SentGuard>, request_id: &str, target: &QqTarget) -> bool {
    let Some(sent) = sent else {
        return false;
    };
    let guard_key = format!("{request_id}:{}", target.label());
    match sent.done(&guard_key).await {
        Ok(done) => done,
        Err(err) => {
            tracing::warn!(error = %err, guard_key = %guard_key, "读取推送完成标记失败");
            false
        }
    }
}

/// 发送前回查机器人/通道；管理员在任务入队后停用或删除配置时不再发送。
async fn push_block(pool: &MySqlPool, job: &PushJob) -> Result<Option<PushBlock>, sqlx::Error> {
    let Some(bot) = bots::find_by_id(pool, job.bot_id).await? else {
        return Ok(Some(PushBlock::BotMissing));
    };
    if bot.owner_user_id != job.owner_user_id {
        return Ok(Some(PushBlock::OwnerMismatch));
    }
    if !bot.enabled {
        return Ok(Some(PushBlock::BotDisabled));
    }
    if let Some(channel_id) = job.channel_id {
        let Some(channel) = channels::find_by_id(pool, channel_id).await? else {
            return Ok(Some(PushBlock::ChannelMissing));
        };
        if channel.bot_profile_id != job.bot_id {
            return Ok(Some(PushBlock::ChannelMismatch));
        }
        if !channel.enabled {
            return Ok(Some(PushBlock::ChannelDisabled));
        }
    }
    Ok(None)
}

/// 推送结果：每个目标一条错误信息（`None` 表示成功）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PushOutcome {
    /// 与 [`PushJob::targets`] 一一对应的错误信息。
    pub errors: Vec<Option<String>>,
    /// 全部目标失败且错误都标记为可重试。
    ///
    /// 仅供测试/预留：生产路径没有消费者——worker 用 [`Self::any_retryable`]，
    /// 同步回退路径按 `failures` 数量返回结果、不据此重试。
    pub retryable: bool,
    /// 与目标一一对应的可重试标记；成功（含上一轮已发送）的目标为 `false`。
    retryable_flags: Vec<bool>,
}

impl PushOutcome {
    /// 所有目标得到同一条失败结果。
    fn uniform(targets: usize, message: &str, retryable: bool) -> Self {
        Self {
            errors: vec![Some(message.to_string()); targets],
            retryable,
            retryable_flags: vec![retryable; targets],
        }
    }

    /// 是否全部目标成功。
    pub fn is_success(&self) -> bool {
        self.errors.iter().all(Option::is_none)
    }

    /// 失败的错误信息。
    pub fn failed(&self) -> Vec<&str> {
        self.errors
            .iter()
            .filter_map(|error| error.as_deref())
            .collect()
    }

    /// 失败目标数量。
    pub fn failure_count(&self) -> usize {
        self.errors.iter().filter(|error| error.is_some()).count()
    }

    /// 是否存在任一可重试失败。
    ///
    /// worker 路径据此整体重试：同一 `request_id` 下已成功的目标由
    /// `sent_guards` 跳过，不会重复推送。
    pub fn any_retryable(&self) -> bool {
        self.retryable_flags.iter().any(|flag| *flag)
    }
}

/// 逐个目标串行发送并落推送日志。
///
/// 发送期间不持有数据库连接；每个目标发送后立即用短事务写日志。
/// `sent` 用于跳过本次投递中已经发送成功的目标（队列至少一次语义）。
pub async fn execute_push(
    pool: &MySqlPool,
    job: &PushJob,
    settings: &RuntimeSettings,
    client: &QqClient,
    limiter: &RateLimiter,
    sent: Option<&SentGuard>,
) -> PushOutcome {
    let payload = QqPayload {
        msg_type: job.msg_type,
        content: job.content.clone(),
        markdown: job.markdown.clone(),
    };
    // 预览与长度都按原样消息文本计算，Markdown 消息取 markdown 正文。
    let text = payload.text().to_string();
    let content_preview: String = text.chars().take(PREVIEW_CHARS).collect();
    let content_len = text.chars().count() as i32;

    // 入队超时的任务直接终结：服务停摆或长时间积压后恢复时不应集中补发旧推送。
    let age = Utc::now().timestamp().saturating_sub(job.enqueued_at);
    if age > JOB_EXPIRES_SECONDS as i64 {
        // 与正常发送循环一致：已送达的目标不再补失败日志，否则同一 request_id
        // 下同一目标会同时出现 success 与 failed。
        let mut errors: Vec<Option<String>> = Vec::with_capacity(job.targets.len());
        for target in &job.targets {
            if already_sent(sent, &job.request_id, target).await {
                errors.push(None);
                continue;
            }
            let target_label = target.to_db_value();
            let entry = NewPushLog {
                owner_user_id: job.owner_user_id,
                channel_id: job.channel_id,
                bot_profile_id: Some(job.bot_id),
                hook_type: &job.hook_type,
                push_source: &job.push_source,
                source_msgtype: &job.source_msgtype,
                target: &target_label,
                qq_msg_type: Some(job.msg_type),
                content_preview: &content_preview,
                content_len,
                status: "failed",
                error_code: Some("expired"),
                error_message: Some("任务已过期"),
                duration_ms: 0.0,
                request_id: &job.request_id,
                created_at: chrono::Utc::now().naive_utc(),
            };
            if let Err(err) = push_logs::insert(pool, &entry).await {
                tracing::error!(
                    error = %err,
                    request_id = %job.request_id,
                    "写入过期推送日志失败"
                );
            }
            errors.push(Some("任务已过期".to_string()));
        }
        tracing::warn!(
            request_id = %job.request_id,
            age_seconds = age,
            "推送任务入队超时，已丢弃"
        );
        return PushOutcome {
            errors,
            retryable: false,
            retryable_flags: vec![false; job.targets.len()],
        };
    }

    // 任务可能已在队列中停留一段时间；执行前以数据库当前状态为准。
    let block = match push_block(pool, job).await {
        Ok(block) => block,
        Err(err) => {
            tracing::error!(error = %err, bot_id = job.bot_id, "推送前校验机器人状态失败");
            return PushOutcome::uniform(job.targets.len(), "推送上下文校验失败", true);
        }
    };
    if let Some(block) = block {
        let (bot_profile_id, channel_id) = block.log_ids(job);
        // 同过期分支：已送达的目标只跳过日志，不再补一条 failed。
        let mut errors: Vec<Option<String>> = Vec::with_capacity(job.targets.len());
        for target in &job.targets {
            if already_sent(sent, &job.request_id, target).await {
                errors.push(None);
                continue;
            }
            let target_label = target.to_db_value();
            let entry = NewPushLog {
                owner_user_id: job.owner_user_id,
                channel_id,
                bot_profile_id,
                hook_type: &job.hook_type,
                push_source: &job.push_source,
                source_msgtype: &job.source_msgtype,
                target: &target_label,
                qq_msg_type: Some(job.msg_type),
                content_preview: &content_preview,
                content_len,
                status: "failed",
                error_code: Some(block.code()),
                error_message: Some(block.message()),
                duration_ms: 0.0,
                request_id: &job.request_id,
                created_at: chrono::Utc::now().naive_utc(),
            };
            if let Err(err) = push_logs::insert(pool, &entry).await {
                tracing::error!(
                    error = %err,
                    request_id = %job.request_id,
                    "写入跳过推送日志失败"
                );
            }
            errors.push(Some(block.message().to_string()));
        }
        tracing::warn!(
            bot_id = job.bot_id,
            channel_id = ?job.channel_id,
            reason = block.code(),
            "推送任务上下文已失效，跳过发送"
        );
        return PushOutcome {
            errors,
            retryable: false,
            retryable_flags: vec![false; job.targets.len()],
        };
    }

    let app_secret = match decrypt_secret(&job.app_secret_cipher, settings.secret_key()) {
        Ok(secret) => secret,
        Err(err) => {
            tracing::error!(error = %err, bot_id = job.bot_id, "机器人密钥无法解密");
            return PushOutcome::uniform(
                job.targets.len(),
                "机器人密钥无法解密，请检查 APP_SECRET_KEY",
                false,
            );
        }
    };

    let host = job.qq_host(settings);
    let token_key = job.qq_account_key(settings);

    let mut errors: Vec<Option<String>> = Vec::with_capacity(job.targets.len());
    let mut retryable_flags: Vec<bool> = Vec::with_capacity(job.targets.len());

    for target in &job.targets {
        let guard_key = format!("{}:{}", job.request_id, target.label());
        if let Some(sent) = sent {
            match sent.done(&guard_key).await {
                Ok(true) => {
                    // 上一轮已经送达，日志也已写成功，这里不再重复发送与记录。
                    errors.push(None);
                    retryable_flags.push(false);
                    continue;
                }
                Ok(false) => {}
                // 读不到标记时按未发送处理：宁可重发，也不丢消息。
                Err(err) => tracing::warn!(
                    error = %err,
                    guard_key = %guard_key,
                    "读取推送完成标记失败"
                ),
            }
        }

        let started = Instant::now();
        let mut error: Option<String> = None;
        let mut error_code: Option<String> = None;
        let mut retryable = false;

        // 频控许可在 QqClient 内部于每次实际请求前获取（含 401 刷新与退避重试）。
        match client
            .send(
                &token_key,
                host,
                &job.bot_appid,
                &app_secret,
                target,
                &payload,
                limiter,
                DEFAULT_MAX_ATTEMPTS,
            )
            .await
        {
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    target = %target.label(),
                    code = %err.code,
                    message = %err.message,
                    "QQ 推送失败"
                );
                error = Some(err.message);
                error_code = Some(err.code);
                retryable = err.retryable;
            }
        }

        if error.is_none()
            && let Some(sent) = sent
            && let Err(err) = sent.mark(&guard_key).await
        {
            // 标记写失败只会导致重跑时重发，不影响本次结果。
            tracing::warn!(error = %err, guard_key = %guard_key, "写入推送完成标记失败");
        }

        let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        let target_label = target.to_db_value();
        {
            let entry = NewPushLog {
                owner_user_id: job.owner_user_id,
                channel_id: job.channel_id,
                bot_profile_id: Some(job.bot_id),
                hook_type: &job.hook_type,
                push_source: &job.push_source,
                source_msgtype: &job.source_msgtype,
                target: &target_label,
                qq_msg_type: Some(job.msg_type),
                content_preview: &content_preview,
                content_len,
                status: if error.is_none() { "success" } else { "failed" },
                error_code: error_code.as_deref(),
                error_message: error.as_deref(),
                duration_ms,
                request_id: &job.request_id,
                created_at: chrono::Utc::now().naive_utc(),
            };
            // 每个目标发送后立即写日志：任务被取消或超时时，已处理的目标仍有审计记录。
            if let Err(err) = push_logs::insert(pool, &entry).await {
                tracing::error!(
                    error = %err,
                    request_id = %job.request_id,
                    "写入推送日志失败"
                );
            }
        }

        errors.push(error);
        retryable_flags.push(retryable);
    }

    // retryable 只保留全或无语义供测试/预留：生产同步回退路径只看 failures，
    // worker 路径用 any_retryable，二者不能共用一个布尔来决定重试。
    let failure_count = errors.iter().filter(|error| error.is_some()).count();
    let retryable = failure_count > 0
        && failure_count == errors.len()
        && retryable_flags.iter().all(|flag| *flag);
    PushOutcome {
        errors,
        retryable,
        retryable_flags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn partial_retryable_failure_retries_on_worker_but_not_sync() {
        // A 成功、B 可重试失败：worker 必须整体重试（已成功目标由守卫跳过），
        // 同步回退路径则保持全或无，不能据此重试。
        let outcome = PushOutcome {
            errors: vec![None, Some("暂时失败".to_string())],
            retryable: false,
            retryable_flags: vec![false, true],
        };
        assert!(!outcome.is_success());
        assert_eq!(outcome.failure_count(), 1);
        assert!(outcome.any_retryable());
        assert!(!outcome.retryable);
    }

    #[test]
    fn uniform_retryable_failure_sets_both_flags() {
        let outcome = PushOutcome::uniform(2, "暂时失败", true);
        assert!(outcome.retryable);
        assert!(outcome.any_retryable());
        let terminal = PushOutcome::uniform(2, "已过期", false);
        assert!(!terminal.retryable);
        assert!(!terminal.any_retryable());
    }

    /// 过期任务只用到 job 的 targets/request_id/enqueued_at，其余字段填占位值。
    fn job_with_enqueued_at(enqueued_at: i64) -> PushJob {
        PushJob {
            request_id: "unit-request".to_string(),
            hook_type: "dingtalk".to_string(),
            push_source: "单元测试".to_string(),
            channel_id: None,
            bot_id: 1,
            owner_user_id: 1,
            bot_host: String::new(),
            bot_appid: "app".to_string(),
            app_secret_cipher: String::new(),
            source_msgtype: "text".to_string(),
            msg_type: 0,
            content: "过期任务".to_string(),
            markdown: None,
            targets: vec![QqTarget::user("u")],
            enqueued_at,
        }
    }

    #[tokio::test]
    async fn expired_job_is_dropped_without_sending() {
        // reqwest（rustls-no-provider）需要进程级 CryptoProvider，否则构造客户端 panic。
        let _ = rustls::crypto::ring::default_provider().install_default();
        // 惰性连接池不会真正建连：判龄在访问数据库与 QQ 之前就返回。
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .connect_lazy("mysql://user:password@127.0.0.1:3306/qbot_unit")
            .expect("构造惰性连接池失败");
        let settings = RuntimeSettings::new(None);
        let client = crate::services::qq::QqClient::new(reqwest::Client::new());
        let limiters =
            crate::services::throttle::LimiterRegistry::new(10, 60, Duration::from_millis(1));
        let limiter = limiters.get("unit-account");

        let old = Utc::now().timestamp() - JOB_EXPIRES_SECONDS as i64 - 10;
        // 旧版本队列行缺失 enqueued_at 时为 0，同样落入过期分支。
        for enqueued_at in [old, 0] {
            let outcome = execute_push(
                &pool,
                &job_with_enqueued_at(enqueued_at),
                &settings,
                &client,
                &limiter,
                None,
            )
            .await;
            assert!(!outcome.is_success());
            assert!(!outcome.any_retryable(), "过期任务不得重试");
            assert!(!outcome.retryable);
            assert_eq!(outcome.failed(), vec!["任务已过期"]);
        }
    }
}
