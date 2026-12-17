//! 微信 poller 的生产后端与进程级监督任务。
//!
//! 只有 `all`/`web` 模式才启动。监督任务每 60 秒同步一次
//! active 账号；账号停用、删除、登录失效或重新登录后，runtime 会取消旧任务。

use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use sqlx::MySqlPool;
use tokio::task::JoinHandle;

use crate::crypto::{decrypt_secret, hash_token};
use crate::db::models::WechatIlinkAccount;
use crate::db::queries;
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::wechat::client::{
    ApiBase, BotCredentials, BotToken, ChannelVersion, ClientSettings, UpdatesBatch, UserId,
    WechatClient, WechatError, WechatErrorKind, stable_client_id,
};
use crate::services::wechat::health_store::WechatHealthStore;
use crate::services::wechat::inbound::WechatInboundService;
use crate::services::wechat::notice_store::{
    NoticeSendOutcome, RecoveryNoticeOutcome, WechatNoticeService,
};
use crate::services::wechat::pending_store::{
    PendingReplayOutcome, PendingReplayRequest, WechatPendingStore,
};
use crate::services::wechat::poller::{
    InboundText, Poller, PollerBackend, PollerConfig, PollerHealthUpdate,
};
use crate::services::wechat::quota::WechatQuotaPolicy;
use crate::services::wechat::runtime::{CancellationToken, PollerAccount, RuntimeReport};
use crate::state::AppState;

/// 账号集合同步间隔（秒）。
pub const POLLER_SYNC_SECONDS: u64 = 60;
/// 单次同步最多加载的 active 微信账号数。
const MAX_POLLER_ACCOUNTS: i64 = 10_000;

type BackendFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, WechatError>> + Send + 'a>>;

/// 启动 poller 监督任务；`worker` 模式不启动。
pub fn spawn_poller_supervisor(state: Arc<AppState>) -> Option<JoinHandle<()>> {
    if !state.wechat.pollers_enabled() {
        tracing::info!(
            mode = ?state.config.app_mode,
            "当前模式不启动微信 poller"
        );
        return None;
    }
    Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(POLLER_SYNC_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if !state.wechat.pollers_enabled() {
                state.wechat.stop_all().await;
                continue;
            }
            match sync_active_accounts(state.clone()).await {
                Ok(report) if report.started > 0 || report.stopped > 0 => tracing::info!(
                    started = report.started,
                    stopped = report.stopped,
                    unchanged = report.unchanged,
                    "微信 poller 账号集合已同步"
                ),
                Ok(_) => {}
                Err(error) => tracing::warn!(error = %error, "同步微信 poller 账号集合失败"),
            }
        }
    }))
}

/// 读取 active 账号并同步到运行时。
pub async fn sync_active_accounts(state: Arc<AppState>) -> Result<RuntimeReport, sqlx::Error> {
    let accounts =
        queries::wechat_ilink_accounts::list_active_for_polling(&state.pool, MAX_POLLER_ACCOUNTS)
            .await?;
    let desired = accounts
        .iter()
        .map(|account| PollerAccount {
            id: account.delivery_account_id,
            revision: account_revision(account),
        })
        .collect();
    let runtime = state.wechat.clone();
    let runner_state = state.clone();
    Ok(runtime
        .sync_accounts(desired, move |account, token| {
            let state = runner_state.clone();
            async move {
                run_account(state, account, token).await;
            }
        })
        .await)
}

fn account_revision(account: &WechatIlinkAccount) -> u64 {
    let material = format!(
        "{}:{}:{}",
        account.bot_token,
        account.base_url,
        account.ilink_user_id.as_deref().unwrap_or("")
    );
    let digest = hash_token(&material);
    u64::from_str_radix(&digest[..16], 16).unwrap_or_default()
}

async fn run_account(
    state: Arc<AppState>,
    account: PollerAccount,
    cancellation: CancellationToken,
) {
    let row =
        match queries::wechat_ilink_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await
        {
            Ok(Some(row)) if row.login_state == "active" => row,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(error = %error, account_id = account.id, "读取微信账号失败");
                return;
            }
        };
    let secret_key = state.config.app_secret_key.as_deref();
    let token = match decrypt_secret(&row.bot_token, secret_key)
        .map_err(|_| ())
        .and_then(|token| BotToken::new(token).map_err(|_| ()))
    {
        Ok(token) => token,
        Err(()) => {
            record_poller_error(
                &state.pool,
                account.id,
                "credentials_invalid",
                "机器人 token 无法解密",
            )
            .await;
            return;
        }
    };
    let api_base = match ApiBase::parse(&row.base_url) {
        Ok(base) => base,
        Err(_) => {
            record_poller_error(
                &state.pool,
                account.id,
                "endpoint_invalid",
                "微信 API 地址不合法",
            )
            .await;
            return;
        }
    };
    let client_settings = {
        let runtime = state
            .runtime
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ClientSettings::from_setting(runtime.wechat_ilink_channel_version())
    };
    let client = WechatClient::new(
        state.http.clone(),
        state.wechat_http.clone(),
        client_settings,
    );
    let backend_cancellation = cancellation.clone();
    let backend = ProductionBackend {
        pool: state.pool.clone(),
        account_id: account.id,
        client,
        credentials: BotCredentials { token, api_base },
        inbound: WechatInboundService::new(state.pool.clone(), secret_key.map(str::to_string)),
        pending: WechatPendingStore::new(state.pool.clone(), secret_key.map(str::to_string)),
        notices: WechatNoticeService::new(state.pool.clone()),
        health: WechatHealthStore::new(state.pool.clone()).with_runtime(state.runtime.clone()),
        secret_key: secret_key.map(str::to_string),
        runtime: state.runtime.clone(),
        cancellation: backend_cancellation,
    };
    let poller = Poller::new(
        account.id,
        row.get_updates_buf.unwrap_or_default(),
        PollerConfig::default(),
    );
    poller.run(&backend, cancellation).await;
}

async fn record_poller_error(pool: &MySqlPool, account_id: i64, code: &str, message: &str) {
    let now = Utc::now().naive_utc();
    if let Err(error) = queries::wechat_ilink_accounts::update_poller_health(
        pool,
        account_id,
        "error",
        None,
        None,
        Some(code),
        Some(message),
        now,
    )
    .await
    {
        tracing::warn!(error = %error, account_id, "记录微信 poller 启动错误失败");
    }
}

struct ProductionBackend {
    pool: MySqlPool,
    account_id: i64,
    client: WechatClient,
    credentials: BotCredentials,
    inbound: WechatInboundService,
    pending: WechatPendingStore,
    notices: WechatNoticeService,
    health: WechatHealthStore,
    secret_key: Option<String>,
    runtime: Arc<RwLock<RuntimeSettings>>,
    cancellation: CancellationToken,
}

impl PollerBackend for ProductionBackend {
    fn get_updates<'a>(&'a self, cursor: &'a str) -> BackendFuture<'a, UpdatesBatch> {
        self.sync_channel_version();
        Box::pin(async move { self.client.get_updates(&self.credentials, cursor).await })
    }

    fn handle_private_text<'a>(&'a self, text: &'a InboundText) -> BackendFuture<'a, ()> {
        Box::pin(async move { self.persist_inbound(text).await })
    }

    fn persist_cursor<'a>(
        &'a self,
        cursor: &'a str,
        polled_at: DateTime<Utc>,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            queries::wechat_ilink_accounts::update_cursor_success(
                &self.pool,
                self.account_id,
                cursor,
                polled_at.naive_utc(),
            )
            .await
            .map_err(|_| storage_error())?;
            Ok(())
        })
    }

    fn report_health<'a>(&'a self, update: PollerHealthUpdate) -> BackendFuture<'a, ()> {
        Box::pin(async move { self.persist_health(update).await })
    }
}

impl ProductionBackend {
    /// 每次发请求前同步运行期渠道版本，管理端修改后无需重建 poller。
    fn sync_channel_version(&self) {
        let version = {
            let settings = self
                .runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ChannelVersion::parse_or_default(settings.wechat_ilink_channel_version())
        };
        self.client.set_channel_version(version);
    }

    async fn persist_inbound(&self, text: &InboundText) -> Result<(), WechatError> {
        self.sync_channel_version();
        let outcome = self
            .inbound
            .handle(self.account_id, text, Utc::now())
            .await
            .map_err(|_| storage_error())?;
        if let Some(binding_id) = outcome.refreshed_binding_id() {
            self.replay_pending(binding_id, Utc::now()).await;
        }
        Ok(())
    }

    async fn replay_pending(&self, binding_id: i64, now: DateTime<Utc>) {
        let quota_policy = {
            let settings = self
                .runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            WechatQuotaPolicy {
                send_limit: settings.wechat_context_token_send_limit(),
                reminder_at: settings.wechat_context_token_reminder_at(),
            }
        };
        let login_expired = replay_binding_with(
            &self.pool,
            &self.client,
            &self.credentials,
            self.secret_key.as_deref(),
            &self.pending,
            &self.notices,
            quota_policy,
            binding_id,
            now,
        )
        .await;
        if login_expired {
            if let Err(error) = self
                .health
                .record(
                    self.account_id,
                    PollerHealthUpdate::LoginExpired { at: now },
                )
                .await
            {
                tracing::warn!(
                    error = %error,
                    account_id = self.account_id,
                    "记录微信辅助发送登录失效失败"
                );
            }
            self.cancellation.cancel();
        }
    }

    async fn persist_health(&self, update: PollerHealthUpdate) -> Result<(), WechatError> {
        self.health
            .record(self.account_id, update)
            .await
            .map_err(|_| storage_error())
    }
}

/// 对单个绑定尝试待补发，再按需发送恢复确认；返回是否遇到登录失效。
#[allow(clippy::too_many_arguments)]
async fn replay_binding_with(
    pool: &MySqlPool,
    client: &WechatClient,
    credentials: &BotCredentials,
    secret_key: Option<&str>,
    pending: &WechatPendingStore,
    notices: &WechatNoticeService,
    quota_policy: WechatQuotaPolicy,
    binding_id: i64,
    now: DateTime<Utc>,
) -> bool {
    let binding = match queries::recipient_bindings::find_by_id(pool, binding_id).await {
        Ok(Some(binding)) => binding,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "读取微信绑定失败，跳过待补发");
            return false;
        }
    };
    let recipient = match queries::recipients::find_by_id(pool, binding.recipient_id).await {
        Ok(Some(recipient)) => recipient,
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "读取微信接收人失败，跳过待补发");
            return false;
        }
    };
    if !recipient.enabled {
        return false;
    }
    let delivery_account =
        match queries::delivery_accounts::find_by_id(pool, binding.delivery_account_id).await {
            Ok(Some(account)) => account,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "读取微信投递账号失败，跳过待补发");
                return false;
            }
        };
    if !delivery_account.enabled || delivery_account.provider != "wechat_ilink" {
        return false;
    }
    if binding.provider != "wechat_ilink"
        || binding.context_token_stale_at.is_some()
        || binding.context_token.is_none()
    {
        return false;
    }
    let token_hash = binding.context_token_hash.clone().unwrap_or_default();
    let to_user = match decrypt_secret(&binding.platform_user_id, secret_key)
        .and_then(|value| UserId::new(value).map_err(|_| crate::crypto::CryptoError::DecryptFailed))
    {
        Ok(user) => user,
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "微信平台用户 ID 无法解密，跳过待补发");
            return false;
        }
    };
    let context_token = match decrypt_secret(
        binding.context_token.as_deref().unwrap_or_default(),
        secret_key,
    ) {
        Ok(token) if !token.trim().is_empty() => token,
        Ok(_) => return false,
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "微信 context_token 无法解密，跳过待补发");
            return false;
        }
    };
    let timezone = *Local::now().offset();
    let result = pending
        .replay_for_binding_with_policy(binding_id, now, timezone, quota_policy, |request| {
            let to_user = to_user.clone();
            let context_token = context_token.clone();
            async move {
                send_pending_text(client, credentials, &to_user, &context_token, &request).await
            }
        })
        .await;
    match result {
        Ok(report)
            if report.delivered > 0
                || report.unconfirmed > 0
                || report.failed > 0
                || report.context_expired > 0
                || report.login_expired > 0 =>
        {
            tracing::info!(
                binding_id,
                delivered = report.delivered,
                unconfirmed = report.unconfirmed,
                failed = report.failed,
                context_expired = report.context_expired,
                login_expired = report.login_expired,
                "微信待补发恢复完成"
            );
            if report.login_expired > 0 {
                return true;
            }
            if report.delivered > 0 || report.unconfirmed > 0 {
                if report.failed == 0
                    && report.context_expired == 0
                    && let Err(error) = notices
                        .clear_recovery_pending(binding_id, &token_hash, now)
                        .await
                {
                    tracing::warn!(
                        error = %error,
                        binding_id,
                        "待补发完成后清除微信恢复标记失败"
                    );
                }
                return false;
            }
            if report.failed > 0 || report.context_expired > 0 {
                return false;
            }
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "微信待补发恢复失败");
            return false;
        }
    }
    let client_id = stable_client_id(
        &format!("recovery-{binding_id}"),
        binding.context_token_hash.as_deref().unwrap_or("unknown"),
    );
    let confirmation = notices
        .confirm_recovery_with_policy(binding_id, now, quota_policy, |text| async move {
            crate::services::push::wechat_notice_outcome(
                client
                    .send_text(
                        credentials,
                        &to_user,
                        Some(&context_token),
                        &client_id,
                        text.as_str(),
                    )
                    .await,
            )
        })
        .await;
    match confirmation {
        Ok(RecoveryNoticeOutcome::Sent) => {
            tracing::info!(binding_id, "微信恢复确认已发送");
        }
        Ok(RecoveryNoticeOutcome::Retryable) => {
            tracing::warn!(binding_id, "微信恢复确认可重试失败，等待自动重试");
        }
        Ok(RecoveryNoticeOutcome::ContextExpired) => {
            tracing::warn!(binding_id, "微信恢复确认遇到上下文过期");
        }
        Ok(RecoveryNoticeOutcome::LoginExpired) => {
            tracing::warn!(binding_id, "微信恢复确认遇到登录失效");
            return true;
        }
        Ok(RecoveryNoticeOutcome::Failed) => {
            tracing::warn!(binding_id, "微信恢复确认发送失败");
        }
        Ok(
            RecoveryNoticeOutcome::Pending
            | RecoveryNoticeOutcome::NotRequired
            | RecoveryNoticeOutcome::AlreadyConfirmed,
        ) => {}
        Err(error) => {
            tracing::warn!(error = %error, binding_id, "微信恢复确认处理失败");
        }
    }
    false
}

/// worker 定时任务调用：自动重试到期的待补发与恢复确认，不依赖下一次入站。
pub async fn process_due_wechat_retries(
    state: &AppState,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    if limit <= 0 {
        return Ok(0);
    }
    let now_naive = now.naive_utc();
    let mut binding_ids =
        queries::wechat_pending::list_due_retry_binding_ids(&state.pool, now_naive, limit).await?;
    let recovery_ids =
        queries::delivery_notices::list_due_recovery_binding_ids(&state.pool, now_naive, limit)
            .await?;
    for id in recovery_ids {
        if !binding_ids.contains(&id) && binding_ids.len() < limit as usize {
            binding_ids.push(id);
        }
    }
    if binding_ids.is_empty() {
        return Ok(0);
    }
    let settings = state.settings().clone();
    let quota_policy = WechatQuotaPolicy {
        send_limit: settings.wechat_context_token_send_limit(),
        reminder_at: settings.wechat_context_token_reminder_at(),
    };
    let client_settings = ClientSettings::from_setting(settings.wechat_ilink_channel_version());
    let secret_key = state.config.app_secret_key.clone();
    let mut processed = 0;
    for binding_id in binding_ids {
        let binding = match queries::recipient_bindings::find_by_id(&state.pool, binding_id).await {
            Ok(Some(binding)) => binding,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "自动重试读取微信绑定失败");
                continue;
            }
        };
        let Some(account_row) = queries::wechat_ilink_accounts::find_by_delivery_account_id(
            &state.pool,
            binding.delivery_account_id,
        )
        .await
        .unwrap_or(None) else {
            continue;
        };
        if account_row.login_state != "active" {
            continue;
        }
        let Some(token) = decrypt_secret(&account_row.bot_token, secret_key.as_deref())
            .ok()
            .and_then(|value| BotToken::new(value).ok())
        else {
            continue;
        };
        let Ok(api_base) = ApiBase::parse(&account_row.base_url) else {
            continue;
        };
        let client = WechatClient::new(
            state.http.clone(),
            state.wechat_http.clone(),
            client_settings.clone(),
        );
        let credentials = BotCredentials { token, api_base };
        let pending = WechatPendingStore::new(state.pool.clone(), secret_key.clone());
        let notices = WechatNoticeService::new(state.pool.clone());
        let login_expired = replay_binding_with(
            &state.pool,
            &client,
            &credentials,
            secret_key.as_deref(),
            &pending,
            &notices,
            quota_policy,
            binding_id,
            now,
        )
        .await;
        if login_expired {
            let health =
                WechatHealthStore::new(state.pool.clone()).with_runtime(state.runtime.clone());
            if let Err(error) = health
                .record(
                    binding.delivery_account_id,
                    PollerHealthUpdate::LoginExpired { at: now },
                )
                .await
            {
                tracing::warn!(
                    error = %error,
                    account_id = binding.delivery_account_id,
                    "记录微信自动重试登录失效失败"
                );
                let _ = queries::wechat_ilink_accounts::mark_login_expired(
                    &state.pool,
                    binding.delivery_account_id,
                    now_naive,
                )
                .await;
            }
            state.wechat.stop_account(binding.delivery_account_id).await;
        }
        processed += 1;
    }
    Ok(processed)
}

async fn send_pending_text(
    client: &WechatClient,
    credentials: &BotCredentials,
    to_user: &UserId,
    context_token: &str,
    request: &PendingReplayRequest,
) -> PendingReplayOutcome {
    let client_id = stable_client_id(
        &request.delivery_id.to_string(),
        &request.delivery_leg_target_id.to_string(),
    );
    pending_replay_outcome(crate::services::push::wechat_notice_outcome(
        client
            .send_text(
                credentials,
                to_user,
                Some(context_token),
                &client_id,
                &request.body,
            )
            .await,
    ))
}

fn pending_replay_outcome(outcome: NoticeSendOutcome) -> PendingReplayOutcome {
    match outcome {
        NoticeSendOutcome::Delivered => PendingReplayOutcome::Delivered,
        NoticeSendOutcome::DeliveredUnconfirmed => PendingReplayOutcome::DeliveredUnconfirmed,
        NoticeSendOutcome::Retryable => PendingReplayOutcome::Retryable,
        NoticeSendOutcome::ContextExpired => PendingReplayOutcome::ContextExpired,
        NoticeSendOutcome::LoginExpired => PendingReplayOutcome::LoginExpired,
        NoticeSendOutcome::Failed => PendingReplayOutcome::Failed,
    }
}

fn storage_error() -> WechatError {
    WechatError {
        kind: WechatErrorKind::Server,
        code: None,
        retryable: true,
        http_status: None,
        message: "微信入站消息持久化失败".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::http;
    use crate::services::wechat::test_support::MockWechat;
    use serde_json::json;
    use sqlx::mysql::MySqlPoolOptions;

    fn test_client() -> WechatClient {
        WechatClient::new(
            http::client().unwrap(),
            http::wechat_long_poll_client().unwrap(),
            ClientSettings::default(),
        )
    }

    #[tokio::test]
    async fn production_backend_applies_runtime_channel_version_to_requests() {
        let mock = MockWechat::start().await;
        mock.push_updates(json!({"ret": 0, "get_updates_buf": "cursor-1", "msgs": []}));
        mock.push_updates(json!({"ret": 0, "get_updates_buf": "cursor-2", "msgs": []}));

        let mut runtime = RuntimeSettings::new(None);
        let values = runtime
            .validate(
                json!({"wechat_ilink_channel_version": "2.5.1"})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        runtime.apply(&values);
        let runtime = Arc::new(RwLock::new(runtime));

        let pool = MySqlPoolOptions::new()
            .connect_lazy("mysql://root@127.0.0.1:3306/never")
            .unwrap();
        let backend = ProductionBackend {
            pool: pool.clone(),
            account_id: 1,
            client: test_client(),
            credentials: BotCredentials {
                token: BotToken::new("secret-bot-token").unwrap(),
                api_base: mock.api_base().clone(),
            },
            inbound: WechatInboundService::new(pool.clone(), None),
            pending: WechatPendingStore::new(pool.clone(), None),
            notices: WechatNoticeService::new(pool.clone()),
            health: WechatHealthStore::new(pool),
            secret_key: None,
            runtime: runtime.clone(),
            cancellation: CancellationToken::new(),
        };

        backend.get_updates("cursor-0").await.unwrap();
        {
            let mut settings = runtime.write().unwrap();
            let values = settings
                .validate(
                    json!({"wechat_ilink_channel_version": "2.6.3"})
                        .as_object()
                        .unwrap(),
                )
                .unwrap();
            settings.apply(&values);
        }
        backend.get_updates("cursor-1").await.unwrap();

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["base_info"]["channel_version"], "2.5.1");
        assert_eq!(
            requests[0]
                .headers
                .get("ilink-app-clientversion")
                .map(String::as_str),
            Some(ChannelVersion::parse("2.5.1").unwrap().encoded().as_str())
        );
        assert_eq!(requests[1].body["base_info"]["channel_version"], "2.6.3");
        assert_eq!(
            requests[1]
                .headers
                .get("ilink-app-clientversion")
                .map(String::as_str),
            Some(ChannelVersion::parse("2.6.3").unwrap().encoded().as_str())
        );
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn pending_send_uses_stable_client_id_and_maps_receipts() {
        let (logs, _guard) = crate::services::wechat::test_support::capture_logs();
        let mock = MockWechat::start().await;
        mock.push_send(json!({"ret": 0, "message_id": "message-1"}));
        mock.push_send(json!({"ret": 0}));
        mock.push_send(json!({"ret": -2}));
        let client = test_client();
        let credentials = BotCredentials {
            token: BotToken::new("secret-bot-token").unwrap(),
            api_base: mock.api_base().clone(),
        };
        let to_user = UserId::new("target-user").unwrap();
        let request = PendingReplayRequest {
            pending_id: 7,
            delivery_id: 11,
            delivery_leg_target_id: 13,
            body: "延迟送达（原始时间：2026-01-01 09:00:00）\n正文".to_string(),
        };

        assert_eq!(
            send_pending_text(&client, &credentials, &to_user, "context-value", &request).await,
            PendingReplayOutcome::Delivered
        );
        assert_eq!(
            send_pending_text(&client, &credentials, &to_user, "context-value", &request).await,
            PendingReplayOutcome::DeliveredUnconfirmed
        );
        assert_eq!(
            send_pending_text(&client, &credentials, &to_user, "context-value", &request).await,
            PendingReplayOutcome::ContextExpired
        );

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        let expected_client_id = stable_client_id("11", "13");
        for request in requests {
            assert_eq!(request.path, "/ilink/bot/sendmessage");
            assert_eq!(request.body["msg"]["to_user_id"], "target-user");
            assert_eq!(request.body["msg"]["context_token"], "context-value");
            assert_eq!(request.body["msg"]["client_id"], expected_client_id);
            assert_eq!(
                request.body["msg"]["item_list"][0]["text_item"]["text"],
                "延迟送达（原始时间：2026-01-01 09:00:00）\n正文"
            );
        }
        let captured = logs.text();
        for secret in ["secret-bot-token", "context-value", "target-user", "正文"] {
            assert!(!captured.contains(secret), "{captured}");
        }
        mock.shutdown().await;
    }
}
