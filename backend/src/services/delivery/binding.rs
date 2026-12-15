//! 接收人绑定码消费。
//!
//! 平台回调只负责给出平台身份；这里在数据库事务内完成一次性绑定码消费、
//! 身份冲突判定与绑定写入。绑定码明文不落库、不进入日志。

use chrono::NaiveDateTime;
use sqlx::MySqlPool;

use crate::crypto::{encrypt_secret, hash_token};
use crate::db::queries;

/// 绑定码消费结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientBindOutcome {
    /// 首次绑定成功。
    Bound {
        /// 新绑定主键。
        binding_id: i64,
    },
    /// 同一绑定码重试，返回已有绑定。
    AlreadyBound {
        /// 已有绑定主键。
        binding_id: i64,
    },
    /// 绑定码不存在、跨账号或已过期。
    Unavailable,
    /// 平台身份已绑定其他接收人。
    Conflict,
}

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
    let code_hash = hash_token(code);
    let platform_hash = hash_token(platform_identity);
    let Some(session) =
        queries::recipient_bind_sessions::find_by_code_hash(pool, &code_hash).await?
    else {
        return Ok(RecipientBindOutcome::Unavailable);
    };
    if session.delivery_account_id != delivery_account_id || session.provider != provider {
        return Ok(RecipientBindOutcome::Unavailable);
    }
    if session.status == "bound" {
        return Ok(match session.binding_id {
            Some(binding_id) => RecipientBindOutcome::AlreadyBound { binding_id },
            None => RecipientBindOutcome::Unavailable,
        });
    }
    if session.status != "pending" || session.expires_at <= now {
        if session.status == "pending" {
            queries::recipient_bind_sessions::set_status(pool, session.id, "expired", None, now)
                .await?;
        }
        return Ok(RecipientBindOutcome::Unavailable);
    }

    let existing = queries::recipient_bindings::find_for_account_identity(
        pool,
        delivery_account_id,
        provider,
        &platform_hash,
    )
    .await?;
    if let Some(binding) = existing {
        let outcome = if binding.recipient_id == session.recipient_id {
            queries::recipient_bind_sessions::mark_bound(pool, session.id, binding.id, now).await?;
            RecipientBindOutcome::AlreadyBound {
                binding_id: binding.id,
            }
        } else {
            queries::recipient_bind_sessions::set_status(pool, session.id, "conflict", None, now)
                .await?;
            RecipientBindOutcome::Conflict
        };
        return Ok(outcome);
    }

    if queries::recipient_bindings::find_for_recipient_account_provider(
        pool,
        session.recipient_id,
        delivery_account_id,
        provider,
    )
    .await?
    .is_some()
    {
        queries::recipient_bind_sessions::set_status(pool, session.id, "conflict", None, now)
            .await?;
        return Ok(RecipientBindOutcome::Conflict);
    }

    let encrypted = encrypt_secret(platform_identity, secret_key);
    let binding_id = match queries::recipient_bindings::insert(
        pool,
        &queries::recipient_bindings::NewRecipientBinding {
            recipient_id: session.recipient_id,
            delivery_account_id,
            provider,
            platform_user_id: &encrypted,
            platform_user_hash: &platform_hash,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(err)
            if err
                .as_database_error()
                .is_some_and(|error| error.is_unique_violation()) =>
        {
            queries::recipient_bind_sessions::set_status(pool, session.id, "conflict", None, now)
                .await?;
            return Ok(RecipientBindOutcome::Conflict);
        }
        Err(err) => return Err(err),
    };
    let marked =
        queries::recipient_bind_sessions::mark_bound(pool, session.id, binding_id, now).await?;
    if marked == 0 {
        let _ = queries::recipient_bindings::delete_for_recipient_account_provider(
            pool,
            session.recipient_id,
            delivery_account_id,
            provider,
        )
        .await;
        return Ok(RecipientBindOutcome::Unavailable);
    }
    Ok(RecipientBindOutcome::Bound { binding_id })
}
