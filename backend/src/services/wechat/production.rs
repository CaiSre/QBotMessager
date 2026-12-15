//! 微信 poller 的生产后端与进程级监督任务。
//!
//! 只有 `all`/`web` 且未处于维护模式时启动。监督任务每 60 秒重新读取 active
//! 账号并同步到 [`WechatRuntime`]；账号停用、删除、登录失效或重新登录都由
//! runtime 取消旧任务后再按需启动新任务。

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::MySqlPool;
use tokio::task::JoinHandle;

use crate::crypto::{decrypt_secret, hash_token, try_encrypt_secret};
use crate::db::models::WechatIlinkAccount;
use crate::db::queries;
use crate::services::wechat::binding::BindCode;
use crate::services::wechat::client::{
    ApiBase, BotCredentials, BotToken, ClientSettings, UpdatesBatch, WechatClient, WechatError,
    WechatErrorKind,
};
use crate::services::wechat::poller::{
    InboundText, Poller, PollerBackend, PollerConfig, PollerHealthUpdate, PollerStatus,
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
            maintenance = state.config.maintenance_mode,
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
        secret_key: secret_key.map(str::to_string),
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
    secret_key: Option<String>,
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
        let Some(context_token) = text.context_token.as_ref() else {
            return Ok(());
        };
        let from_hash = hash_token(text.from_user_id.expose());
        let now = Utc::now().naive_utc();
        let mut transaction = self.pool.begin().await.map_err(|_| storage_error())?;
        let Some(account) =
            queries::delivery_accounts::find_by_id(&mut *transaction, self.account_id)
                .await
                .map_err(|_| storage_error())?
        else {
            return Ok(());
        };
        if !account.enabled || account.provider != "wechat_ilink" {
            return Ok(());
        }

        if let Some(binding) = queries::recipient_bindings::find_for_account_identity(
            &mut *transaction,
            self.account_id,
            "wechat_ilink",
            &from_hash,
        )
        .await
        .map_err(|_| storage_error())?
        {
            let cipher = try_encrypt_secret(context_token.expose(), self.secret_key.as_deref())
                .map_err(|_| storage_error())?;
            let hash = hash_token(context_token.expose());
            queries::recipient_bindings::update_context_token(
                &mut *transaction,
                binding.id,
                &cipher,
                &hash,
                now,
                now,
            )
            .await
            .map_err(|_| storage_error())?;
            transaction.commit().await.map_err(|_| storage_error())?;
            return Ok(());
        }

        let Some(code) = BindCode::from_message(&text.text) else {
            return Ok(());
        };
        let Some(session) =
            queries::recipient_bind_sessions::find_by_code_hash(&mut *transaction, &code.hash())
                .await
                .map_err(|_| storage_error())?
        else {
            return Ok(());
        };
        if session.status != "pending"
            || session.provider != "wechat_ilink"
            || session.delivery_account_id != self.account_id
            || session.expires_at <= now
        {
            return Ok(());
        }
        let Some(recipient) =
            queries::recipients::find_by_id(&mut *transaction, session.recipient_id)
                .await
                .map_err(|_| storage_error())?
        else {
            return Ok(());
        };
        if !recipient.enabled || recipient.owner_user_id != account.owner_user_id {
            return Ok(());
        }
        let platform_user_id =
            try_encrypt_secret(text.from_user_id.expose(), self.secret_key.as_deref())
                .map_err(|_| storage_error())?;
        let context_cipher = try_encrypt_secret(context_token.expose(), self.secret_key.as_deref())
            .map_err(|_| storage_error())?;
        let context_hash = hash_token(context_token.expose());
        let binding_id = queries::recipient_bindings::insert_wechat(
            &mut *transaction,
            session.recipient_id,
            self.account_id,
            &platform_user_id,
            &from_hash,
            Some(&context_cipher),
            Some(&context_hash),
            Some(now),
            now,
        )
        .await
        .map_err(|_| storage_error())?;
        queries::recipient_bind_sessions::mark_bound(
            &mut *transaction,
            session.id,
            binding_id,
            now,
        )
        .await
        .map_err(|_| storage_error())?;
        transaction.commit().await.map_err(|_| storage_error())?;
        Ok(())
    }

    async fn persist_health(&self, update: PollerHealthUpdate) -> Result<(), WechatError> {
        let now = Utc::now().naive_utc();
        match update {
            PollerHealthUpdate::Success { at } => {
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    self.account_id,
                    PollerStatus::Healthy.as_str(),
                    None,
                    Some(at.naive_utc()),
                    None,
                    None,
                    now,
                )
                .await
                .map_err(|_| storage_error())?;
            }
            PollerHealthUpdate::Stall { .. } => {
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    self.account_id,
                    PollerStatus::Stalled.as_str(),
                    None,
                    None,
                    Some("poller_stalled"),
                    Some("微信 poller 连续 5 分钟无成功轮询"),
                    now,
                )
                .await
                .map_err(|_| storage_error())?;
            }
            PollerHealthUpdate::Recovered { .. } => {
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    self.account_id,
                    PollerStatus::Healthy.as_str(),
                    None,
                    None,
                    None,
                    None,
                    now,
                )
                .await
                .map_err(|_| storage_error())?;
            }
            PollerHealthUpdate::LoginExpired { at } => {
                queries::wechat_ilink_accounts::mark_login_expired(
                    &self.pool,
                    self.account_id,
                    at.naive_utc(),
                )
                .await
                .map_err(|_| storage_error())?;
            }
            PollerHealthUpdate::Stopped { .. } => {
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    self.account_id,
                    PollerStatus::Stopped.as_str(),
                    None,
                    None,
                    None,
                    None,
                    now,
                )
                .await
                .map_err(|_| storage_error())?;
            }
        }
        Ok(())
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
