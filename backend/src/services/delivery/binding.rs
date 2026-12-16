//! 接收人绑定码消费入口。
//!
//! 兼容平台回调沿用的函数路径与签名；具体事务、归属与冲突判定由
//! [`super::identity`] 承担。绑定码明文不落库、不进入日志。

use chrono::NaiveDateTime;
use sqlx::MySqlPool;

pub use super::identity::RecipientBindOutcome;

/// 消费绑定码并把平台身份写入逻辑接收人。
pub async fn consume_recipient_bind_code(
    pool: &MySqlPool,
    delivery_account_id: i64,
    provider: &str,
    code: &str,
    platform_identity: &str,
    secret_key: Option<&str>,
    now: NaiveDateTime,
) -> Result<RecipientBindOutcome, sqlx::Error> {
    super::identity::consume_recipient_bind_code(
        pool,
        delivery_account_id,
        provider,
        code,
        platform_identity,
        secret_key,
        now,
    )
    .await
}
