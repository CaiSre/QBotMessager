//! 微信 poller 的生产后端与进程级监督任务。
//!
//! 只有 `all`/`web` 且运行时允许 poller 时才启动。监督任务每 60 秒同步一次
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
    ApiBase, BotCredentials, BotToken, ClientSettings, UpdatesBatch, UserId, WechatClient,
    WechatError, WechatErrorKind, stable_client_id,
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
use crate::services::wechat::runtime::{CancellationToken, PollerAccount, RuntimeReport};
use crate::state::AppState;

/// 账号集合同步间隔（秒）。
pub const POLLER_SYNC_SECONDS: u64 = 60;
/// 单次同步最多加载的 active 微信账号数。
const MAX_POLLER_ACCOUNTS: i64 = 10_000;

type BackendFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, WechatError>> + Send + 'a>>;

/// 启动 poller 监督任务；`worker` 或维护模式不启动。
pub fn spawn_poller_supervisor(state: Arc<AppState>) -> Option<JoinHandle<()>> {
    if !state.wechat.pollers_enabled() {
        tracing::info!(
            mode = ?state.config.app_mode,
            maintenance = state.wechat.maintenance_mode(),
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
    let client = WechatClient::new(
        state.http.clone(),
        state.wechat_http.clone(),
        ClientSettings::default(),
    );
    let backend = ProductionBackend {
        pool: state.pool.clone(),
        account_id: account.id,
        client,
        credentials: BotCredentials { token, api_base },
        inbound: WechatInboundService::new(state.pool.clone(), secret_key.map(str::to_string)),
        pending: WechatPendingStore::new(state.pool.clone(), secret_key.map(str::to_string)),
        notices: WechatNoticeService::new(state.pool.clone()),
        health: WechatHealthStore::new(state.pool.clone()),
        secret_key: secret_key.map(str::to_string),
        runtime: state.runtime.clone(),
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
}

impl PollerBackend for ProductionBackend {
    fn get_updates<'a>(&'a self, cursor: &'a str) -> BackendFuture<'a, UpdatesBatch> {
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
    async fn persist_inbound(&self, text: &InboundText) -> Result<(), WechatError> {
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
            crate::services::wechat::WechatQuotaPolicy {
                send_limit: settings.wechat_context_token_send_limit(),
                reminder_at: settings.wechat_context_token_reminder_at(),
            }
        };
        let binding = match queries::recipient_bindings::find_by_id(&self.pool, binding_id).await {
            Ok(Some(binding)) => binding,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "读取微信绑定失败，跳过待补发");
                return;
            }
        };
        if binding.provider != "wechat_ilink"
            || binding.context_token_stale_at.is_some()
            || binding.context_token.is_none()
        {
            return;
        }
        let token_hash = binding.context_token_hash.clone().unwrap_or_default();
        let to_user = match decrypt_secret(&binding.platform_user_id, self.secret_key.as_deref())
            .and_then(|value| {
                UserId::new(value).map_err(|_| crate::crypto::CryptoError::DecryptFailed)
            }) {
            Ok(user) => user,
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "微信平台用户 ID 无法解密，跳过待补发");
                return;
            }
        };
        let context_token = match decrypt_secret(
            binding.context_token.as_deref().unwrap_or_default(),
            self.secret_key.as_deref(),
        ) {
            Ok(token) if !token.trim().is_empty() => token,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "微信 context_token 无法解密，跳过待补发");
                return;
            }
        };
        let client = &self.client;
        let credentials = &self.credentials;
        let timezone = *Local::now().offset();
        let result = self
            .pending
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
                    || report.context_expired > 0 =>
            {
                tracing::info!(
                    binding_id,
                    delivered = report.delivered,
                    unconfirmed = report.unconfirmed,
                    failed = report.failed,
                    context_expired = report.context_expired,
                    "微信待补发恢复完成"
                );
                if report.delivered > 0 || report.unconfirmed > 0 {
                    if report.failed == 0
                        && report.context_expired == 0
                        && let Err(error) = self
                            .notices
                            .clear_recovery_pending(binding_id, &token_hash, now)
                            .await
                    {
                        tracing::warn!(
                            error = %error,
                            binding_id,
                            "待补发完成后清除微信恢复标记失败"
                        );
                    }
                    return;
                }
                if report.failed > 0 || report.context_expired > 0 {
                    return;
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %error, binding_id, "微信待补发恢复失败");
                return;
            }
        }
        let client_id = stable_client_id(
            &format!("recovery-{binding_id}"),
            binding.context_token_hash.as_deref().unwrap_or("unknown"),
        );
        let confirmation = self
            .notices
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
                tracing::warn!(binding_id, "微信恢复确认可重试失败，等待再次入站");
            }
            Ok(RecoveryNoticeOutcome::ContextExpired) => {
                tracing::warn!(binding_id, "微信恢复确认遇到上下文过期");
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
    }

    async fn persist_health(&self, update: PollerHealthUpdate) -> Result<(), WechatError> {
        self.health
            .record(self.account_id, update)
            .await
            .map_err(|_| storage_error())
    }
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

    fn test_client() -> WechatClient {
        WechatClient::new(
            http::client().unwrap(),
            http::wechat_long_poll_client().unwrap(),
            ClientSettings::default(),
        )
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
