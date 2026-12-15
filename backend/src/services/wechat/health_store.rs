//! poller 健康状态与 P0 告警落库。
//!
//! 账号行供管理台展示最近成功时间与状态；`system_alerts` 使用稳定去重键保存
//! 连续无成功轮询与登录失效。poller 健康不参与 `/readyz`，这里也不会修改
//! worker 心跳或数据库探针。

use serde_json::json;
use sqlx::MySqlPool;

use crate::db::queries;
use crate::services::wechat::poller::{PollerHealthUpdate, PollerStatus};

/// poller 连续无成功轮询的 P0 告警类型。
pub const ALERT_TYPE_POLLER_STALLED: &str = "wechat_poller_stalled";
/// 微信登录失效的 P0 告警类型。
pub const ALERT_TYPE_LOGIN_EXPIRED: &str = "wechat_login_expired";

/// poller 健康存储。
#[derive(Clone)]
pub struct WechatHealthStore {
    pool: MySqlPool,
}

impl WechatHealthStore {
    /// 创建服务。
    pub fn new(pool: MySqlPool) -> Self {
        Self { pool }
    }

    /// 写入账号状态并维护对应的 firing/resolved 告警。
    pub async fn record(
        &self,
        account_id: i64,
        update: PollerHealthUpdate,
    ) -> Result<(), sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        match update {
            PollerHealthUpdate::Success { at } | PollerHealthUpdate::Recovered { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &mut *transaction,
                    account_id,
                    PollerStatus::Healthy.as_str(),
                    None,
                    Some(now),
                    None,
                    None,
                    now,
                )
                .await?;
                queries::system_alerts::resolve(
                    &mut *transaction,
                    &poller_alert_key(account_id),
                    now,
                )
                .await?;
                queries::system_alerts::resolve(
                    &mut *transaction,
                    &login_alert_key(account_id),
                    now,
                )
                .await?;
            }
            PollerHealthUpdate::Stall { since, at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &mut *transaction,
                    account_id,
                    PollerStatus::Stalled.as_str(),
                    None,
                    None,
                    Some("poller_stalled"),
                    Some("微信 poller 连续 5 分钟无成功轮询"),
                    now,
                )
                .await?;
                queries::system_alerts::upsert_firing(
                    &mut *transaction,
                    &queries::system_alerts::NewSystemAlert {
                        severity: "P0",
                        alert_type: ALERT_TYPE_POLLER_STALLED,
                        dedupe_key: &poller_alert_key(account_id),
                        title: "微信 poller 长时间无成功轮询",
                        body: &format!(
                            "投递账号 {account_id} 连续 5 分钟没有成功轮询；QQ 推送与就绪检查不受影响。"
                        ),
                        detail: Some(&json!({
                            "delivery_account_id": account_id,
                            "stalled_since": since,
                        })),
                    },
                    now,
                )
                .await?;
            }
            PollerHealthUpdate::LoginExpired { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::mark_login_expired(
                    &mut *transaction,
                    account_id,
                    now,
                )
                .await?;
                queries::system_alerts::upsert_firing(
                    &mut *transaction,
                    &queries::system_alerts::NewSystemAlert {
                        severity: "P0",
                        alert_type: ALERT_TYPE_LOGIN_EXPIRED,
                        dedupe_key: &login_alert_key(account_id),
                        title: "微信账号登录失效",
                        body: &format!("投递账号 {account_id} 返回 -14，已停止轮询和主动发送。"),
                        detail: Some(&json!({"delivery_account_id": account_id})),
                    },
                    now,
                )
                .await?;
            }
            PollerHealthUpdate::Stopped { at } => {
                let now = at.naive_utc();
                queries::wechat_ilink_accounts::update_poller_health(
                    &mut *transaction,
                    account_id,
                    PollerStatus::Stopped.as_str(),
                    None,
                    None,
                    None,
                    None,
                    now,
                )
                .await?;
                queries::system_alerts::resolve(
                    &mut *transaction,
                    &poller_alert_key(account_id),
                    now,
                )
                .await?;
            }
        }
        transaction.commit().await?;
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
