//! poller 健康状态与 P0 告警落库。
//!
//! 账号行供管理台展示最近成功时间与状态；告警状态与通知通过统一告警路径
//! `alerts::record_firing` / `record_recovery` / `notify_alert` 写入并发送，
//! 与 `evaluate_alerts` 共用去重键与行锁，避免绕过通知层或互相抢跑。
//! poller 健康不参与 `/readyz`，这里也不会修改 worker 心跳或数据库探针。

use std::sync::{Arc, RwLock};

use serde_json::json;
use sqlx::MySqlPool;

use crate::db::queries;
use crate::error::AppError;
use crate::services::alerts::{self, AlertOutcome, AlertSignal, Severity};
use crate::services::mail::{self, MailError};
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::wechat::poller::{PollerHealthUpdate, PollerStatus};

/// poller 连续无成功轮询的 P0 告警类型。
pub const ALERT_TYPE_POLLER_STALLED: &str = "wechat_poller_stalled";
/// 微信登录失效的 P0 告警类型。
pub const ALERT_TYPE_LOGIN_EXPIRED: &str = "wechat_login_expired";

/// poller 健康存储。
#[derive(Clone)]
pub struct WechatHealthStore {
    pool: MySqlPool,
    runtime: Option<Arc<RwLock<RuntimeSettings>>>,
}

impl WechatHealthStore {
    /// 创建服务。
    pub fn new(pool: MySqlPool) -> Self {
        Self {
            pool,
            runtime: None,
        }
    }

    /// 绑定运行期设置，用于按统一告警路径发送邮件通知。
    pub fn with_runtime(mut self, runtime: Arc<RwLock<RuntimeSettings>>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    async fn notify(
        &self,
        outcome: &AlertOutcome,
        now: chrono::NaiveDateTime,
    ) -> Result<(), AppError> {
        if !outcome.email_due {
            return Ok(());
        }
        let settings = self.runtime.as_ref().map(|runtime| {
            runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        });
        let mut send = move |to: String, subject: String, body: String| {
            let settings = settings.clone();
            async move {
                match settings {
                    Some(settings) => mail::send_mail(&settings, &to, &subject, &body, None).await,
                    None => Err(MailError::NotConfigured),
                }
            }
        };
        alerts::notify_alert(&self.pool, outcome, now, &mut send).await?;
        Ok(())
    }

    async fn resolve_and_notify(
        &self,
        dedupe_key: &str,
        now: chrono::NaiveDateTime,
    ) -> Result<(), AppError> {
        if let Some(outcome) = alerts::record_recovery(&self.pool, dedupe_key, now).await? {
            self.notify(&outcome, now).await?;
        }
        Ok(())
    }

    async fn fire_and_notify(
        &self,
        signal: &AlertSignal,
        now: chrono::NaiveDateTime,
    ) -> Result<(), AppError> {
        let outcome = alerts::record_firing(&self.pool, signal, now).await?;
        self.notify(&outcome, now).await?;
        Ok(())
    }

    /// 写入账号状态并维护对应的 firing/resolved 告警。
    pub async fn record(
        &self,
        account_id: i64,
        update: PollerHealthUpdate,
    ) -> Result<(), AppError> {
        match update {
            PollerHealthUpdate::Success { at } | PollerHealthUpdate::Recovered { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    account_id,
                    PollerStatus::Healthy.as_str(),
                    None,
                    Some(now),
                    None,
                    None,
                    now,
                )
                .await?;
                self.resolve_and_notify(&poller_alert_key(account_id), now)
                    .await?;
                self.resolve_and_notify(&login_alert_key(account_id), now)
                    .await?;
            }
            PollerHealthUpdate::Stall { since, at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    account_id,
                    PollerStatus::Stalled.as_str(),
                    None,
                    None,
                    Some("poller_stalled"),
                    Some("微信 poller 连续 5 分钟无成功轮询"),
                    now,
                )
                .await?;
                let signal = AlertSignal::new(
                    Severity::P0,
                    ALERT_TYPE_POLLER_STALLED,
                    poller_alert_key(account_id),
                    "微信 poller 长时间无成功轮询",
                    format!(
                        "投递账号 {account_id} 连续 5 分钟没有成功轮询；QQ 推送与就绪检查不受影响。"
                    ),
                    Some(json!({
                        "delivery_account_id": account_id,
                        "stalled_since": since,
                    })),
                );
                self.fire_and_notify(&signal, now).await?;
            }
            PollerHealthUpdate::LoginExpired { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::mark_login_expired(&self.pool, account_id, now)
                    .await?;
                let signal = AlertSignal::new(
                    Severity::P0,
                    ALERT_TYPE_LOGIN_EXPIRED,
                    login_alert_key(account_id),
                    "微信账号登录失效",
                    format!("投递账号 {account_id} 返回 -14，已停止轮询和主动发送。"),
                    Some(json!({"delivery_account_id": account_id})),
                );
                self.fire_and_notify(&signal, now).await?;
            }
            PollerHealthUpdate::Stopped { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &self.pool,
                    account_id,
                    PollerStatus::Stopped.as_str(),
                    None,
                    None,
                    None,
                    None,
                    now,
                )
                .await?;
                self.resolve_and_notify(&poller_alert_key(account_id), now)
                    .await?;
            }
        }
        Ok(())
    }
}

/// 连续无成功轮询告警的去重键。
pub fn poller_alert_key(account_id: i64) -> String {
    format!("{ALERT_TYPE_POLLER_STALLED}:{account_id}")
}

/// 登录失效告警的去重键。
pub fn login_alert_key(account_id: i64) -> String {
    format!("{ALERT_TYPE_LOGIN_EXPIRED}:{account_id}")
}
