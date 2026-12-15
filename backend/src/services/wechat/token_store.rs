//! 微信上下文 token 的数据库生命周期。
//!
//! 捕获与刷新由入站服务完成；本模块负责重新登录后的 stale 标记，以及超过
//! 30 天未刷新时清空密文和哈希、保留接收人绑定。

use chrono::{DateTime, Duration, Utc};
use sqlx::MySqlPool;

use crate::db::queries;
use crate::services::wechat::token::STALE_TOKEN_CLEAR_SECONDS;

/// 单次清理的最大绑定数。
pub const TOKEN_CLEAR_BATCH_SIZE: i64 = 1_000;

/// 微信上下文 token 存储服务。
#[derive(Clone)]
pub struct WechatTokenStore {
    pool: MySqlPool,
}

impl WechatTokenStore {
    /// 创建服务。
    pub fn new(pool: MySqlPool) -> Self {
        Self { pool }
    }

    /// 重新登录同机器人后标记全部旧 token stale。
    pub async fn mark_stale_for_account(
        &self,
        delivery_account_id: i64,
        now: DateTime<Utc>,
    ) -> Result<u64, sqlx::Error> {
        queries::recipient_bindings::mark_context_stale_for_account(
            &self.pool,
            delivery_account_id,
            now.naive_utc(),
        )
        .await
    }

    /// 清空超过 30 天未刷新或 stale 超过 30 天的 token。
    pub async fn clear_expired(&self, now: DateTime<Utc>, limit: i64) -> Result<u64, sqlx::Error> {
        let limit = limit.min(TOKEN_CLEAR_BATCH_SIZE);
        if limit <= 0 {
            return Ok(0);
        }
        let now = now.naive_utc();
        let cutoff = now - Duration::seconds(STALE_TOKEN_CLEAR_SECONDS);
        let mut transaction = self.pool.begin().await?;
        let ids = queries::recipient_bindings::list_context_tokens_to_clear(
            &mut *transaction,
            cutoff,
            limit,
        )
        .await?;
        let mut cleared = 0;
        for id in ids {
            cleared += queries::recipient_bindings::clear_context_token(&mut *transaction, id, now)
                .await?;
        }
        transaction.commit().await?;
        Ok(cleared)
    }
}
