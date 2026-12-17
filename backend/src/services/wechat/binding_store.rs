//! 接收人绑定会话的生产持久化。
//!
//! 创建会话时锁定投递账号，串行化“最多 5 个未使用码”的配额判断；消费时锁定
//! 会话和绑定唯一约束一起保证一次性。绑定码明文只在创建响应中出现，数据库只
//! 保存 SHA-256。

use chrono::{DateTime, Duration, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::crypto::{hash_token, try_encrypt_secret};
use crate::db::queries;
use crate::services::wechat::binding::{
    BIND_CODE_TTL_SECONDS, BindCode, BindingSession, MAX_BIND_FAILURES, MAX_UNUSED_BIND_CODES,
};
use crate::services::wechat::client::UserId;

/// 新建绑定会话。
#[derive(Debug, Clone)]
pub struct IssuedBindingSession {
    /// 数据库会话。
    pub session: BindingSession,
    /// 只展示一次的一次性绑定码。
    pub code: BindCode,
}

/// 消费绑定码的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingConsumeOutcome {
    /// 本次完成绑定。
    Bound {
        /// 绑定会话 ID。
        session_id: i64,
        /// 新建或复用的绑定 ID。
        binding_id: i64,
    },
    /// 该会话此前已完成，重复请求幂等。
    AlreadyBound {
        /// 绑定会话 ID。
        session_id: i64,
        /// 已完成绑定 ID。
        binding_id: i64,
    },
    /// 不存在、跨账号、过期或失效；对外统一不可用。
    Unavailable,
    /// 平台身份已绑定其他接收人，会话标记为冲突。
    Conflict,
}

/// 绑定会话服务错误。
#[derive(Debug, Error)]
pub enum BindingStoreError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 敏感字段加密失败。
    #[error("接收人绑定加密失败")]
    Crypto,
    /// 投递账号不存在、停用或不属于操作者。
    #[error("投递账号不可用")]
    AccountUnavailable,
    /// 接收人不存在、停用或不属于操作者。
    #[error("接收人不可用")]
    RecipientUnavailable,
    /// 请求的 provider 与投递账号不一致。
    #[error("投递账号与绑定 provider 不匹配")]
    ProviderMismatch,
    /// 未使用绑定码达到上限。
    #[error("未使用的绑定码已达到上限")]
    TooManyUnused,
    /// 连续失败已达到上限。
    #[error("绑定码连续失败次数过多")]
    TooManyFailures,
    /// 微信绑定缺少可用上下文。
    #[error("微信绑定缺少 context_token")]
    ContextTokenMissing,
    /// 随机的 8 位绑定码持续与现有哈希冲突。
    #[error("无法生成唯一绑定码")]
    CodeCollision,
}

type ConsumeResult<T> = Result<T, BindingStoreError>;

/// 接收人绑定会话服务。
#[derive(Clone)]
pub struct WechatBindingService {
    pool: MySqlPool,
    secret_key: Option<String>,
}

impl WechatBindingService {
    /// 创建服务。
    pub fn new(pool: MySqlPool, secret_key: Option<String>) -> Self {
        Self { pool, secret_key }
    }

    /// 为指定账号与接收人生成一次性绑定码。
    pub async fn issue(
        &self,
        owner_user_id: i64,
        recipient_id: i64,
        delivery_account_id: i64,
        provider: &str,
        now: DateTime<Utc>,
    ) -> Result<IssuedBindingSession, BindingStoreError> {
        let now = now.naive_utc();
        let mut transaction = self.pool.begin().await?;
        let Some(account) = queries::delivery_accounts::find_by_id_for_update(
            &mut *transaction,
            delivery_account_id,
        )
        .await?
        else {
            return Err(BindingStoreError::AccountUnavailable);
        };
        if !account.enabled || account.owner_user_id != owner_user_id {
            return Err(BindingStoreError::AccountUnavailable);
        }
        if account.provider != provider {
            return Err(BindingStoreError::ProviderMismatch);
        }
        if provider == "wechat_ilink" {
            let Some(wechat) = queries::wechat_ilink_accounts::find_by_delivery_account_id(
                &mut *transaction,
                delivery_account_id,
            )
            .await?
            else {
                return Err(BindingStoreError::AccountUnavailable);
            };
            if wechat.login_state != "active" {
                return Err(BindingStoreError::AccountUnavailable);
            }
        }
        let Some(recipient) =
            queries::recipients::find_by_id(&mut *transaction, recipient_id).await?
        else {
            return Err(BindingStoreError::RecipientUnavailable);
        };
        if !recipient.enabled || recipient.owner_user_id != owner_user_id {
            return Err(BindingStoreError::RecipientUnavailable);
        }

        let pending = queries::recipient_bind_sessions::unused_count(
            &mut *transaction,
            delivery_account_id,
            provider,
            now,
        )
        .await?;
        if pending >= MAX_UNUSED_BIND_CODES as i64 {
            return Err(BindingStoreError::TooManyUnused);
        }

        for _ in 0..8 {
            let code = BindCode::generate();
            let expires_at = now + Duration::seconds(BIND_CODE_TTL_SECONDS);
            match queries::recipient_bind_sessions::insert(
                &mut *transaction,
                &queries::recipient_bind_sessions::NewRecipientBindSession {
                    code_hash: &code.hash(),
                    created_by: owner_user_id,
                    recipient_id,
                    delivery_account_id,
                    provider,
                    created_at: now,
                    updated_at: now,
                    expires_at,
                },
            )
            .await
            {
                Ok(id) => {
                    let session = BindingSession::new(
                        id,
                        delivery_account_id,
                        recipient_id,
                        &code,
                        DateTime::<Utc>::from_naive_utc_and_offset(now, Utc),
                    );
                    transaction.commit().await?;
                    tracing::info!(
                        delivery_account_id,
                        recipient_id,
                        owner_user_id,
                        "微信绑定码已生成"
                    );
                    return Ok(IssuedBindingSession { session, code });
                }
                Err(sqlx::Error::Database(database)) if database.is_unique_violation() => continue,
                Err(error) => return Err(BindingStoreError::Database(error)),
            }
        }
        Err(BindingStoreError::CodeCollision)
    }

    /// 由入站消息中的绑定码完成一次绑定。
    ///
    /// 微信消息必须同时提供非空 `context_token`。`platform_user_id` 只在这里
    /// 加密后落库；调用方不得把它写入日志。
    pub async fn consume(
        &self,
        delivery_account_id: i64,
        provider: &str,
        code: &BindCode,
        platform_user_id: &str,
        context_token: Option<&str>,
        now: DateTime<Utc>,
    ) -> ConsumeResult<BindingConsumeOutcome> {
        self.consume_at(
            delivery_account_id,
            provider,
            code,
            platform_user_id,
            context_token,
            now,
            now,
        )
        .await
    }

    /// 携带入站消息原始时间完成一次绑定。
    ///
    /// `context_captured_at` 用于持久化 `context_token_captured_at`（提醒窗口的
    /// 起点），`now` 用于会话过期、绑定完成时间与更新审计时间。
    #[allow(clippy::too_many_arguments)]
    pub async fn consume_at(
        &self,
        delivery_account_id: i64,
        provider: &str,
        code: &BindCode,
        platform_user_id: &str,
        context_token: Option<&str>,
        context_captured_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> ConsumeResult<BindingConsumeOutcome> {
        let captured_at = context_captured_at.naive_utc();
        let now = now.naive_utc();
        let mut transaction = self.pool.begin().await?;
        let Some(account) = queries::delivery_accounts::find_by_id_for_update(
            &mut *transaction,
            delivery_account_id,
        )
        .await?
        else {
            return Ok(BindingConsumeOutcome::Unavailable);
        };
        if !account.enabled || account.provider != provider {
            return Ok(BindingConsumeOutcome::Unavailable);
        }
        let Some(session) = queries::recipient_bind_sessions::find_by_code_hash_for_update(
            &mut *transaction,
            &code.hash(),
        )
        .await?
        else {
            // 未知绑定码同样计入该机器人未完成会话的失败次数，外部响应保持一致。
            queries::recipient_bind_sessions::increment_pending_failures_for_account(
                &mut *transaction,
                delivery_account_id,
                provider,
                now,
                i32::from(MAX_BIND_FAILURES),
            )
            .await?;
            transaction.commit().await?;
            return Ok(BindingConsumeOutcome::Unavailable);
        };
        if session.delivery_account_id != delivery_account_id || session.provider != provider {
            // 跨账号/跨 provider 的码仍累计到码所属会话，不在响应中区分归属。
            queries::recipient_bind_sessions::record_failure(
                &mut *transaction,
                session.id,
                now,
                i32::from(MAX_BIND_FAILURES),
            )
            .await?;
            transaction.commit().await?;
            return Ok(BindingConsumeOutcome::Unavailable);
        }
        if session.status == "bound" {
            return Ok(session.binding_id.map_or(
                BindingConsumeOutcome::Unavailable,
                |binding_id| BindingConsumeOutcome::AlreadyBound {
                    session_id: session.id,
                    binding_id,
                },
            ));
        }
        if session.status == "pending" && session.expires_at <= now {
            queries::recipient_bind_sessions::expire_pending(&mut *transaction, session.id, now)
                .await?;
            transaction.commit().await?;
            return Ok(BindingConsumeOutcome::Unavailable);
        }
        if session.status != "pending" {
            return Ok(BindingConsumeOutcome::Unavailable);
        }

        let Some(recipient) =
            queries::recipients::find_by_id(&mut *transaction, session.recipient_id).await?
        else {
            return Ok(BindingConsumeOutcome::Unavailable);
        };
        if !recipient.enabled || recipient.owner_user_id != account.owner_user_id {
            return Ok(BindingConsumeOutcome::Unavailable);
        }

        let context_token = context_token
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if provider == "wechat_ilink" && context_token.is_none() {
            return Err(BindingStoreError::ContextTokenMissing);
        }
        // 微信平台用户 ID 在落库前按 iLink UserId 规则校验并规范化。
        let platform_user_id = if provider == "wechat_ilink" {
            match UserId::new(platform_user_id) {
                Ok(user_id) => user_id.expose().to_string(),
                Err(_) => return Ok(BindingConsumeOutcome::Unavailable),
            }
        } else {
            platform_user_id.trim().to_string()
        };
        let platform_user_id = platform_user_id.as_str();
        let platform_user_hash = hash_token(platform_user_id);
        if let Some(existing) = queries::recipient_bindings::find_for_account_identity(
            &mut *transaction,
            delivery_account_id,
            provider,
            &platform_user_hash,
        )
        .await?
        {
            if existing.recipient_id != session.recipient_id {
                queries::recipient_bind_sessions::set_status(
                    &mut *transaction,
                    session.id,
                    "conflict",
                    None,
                    now,
                )
                .await?;
                transaction.commit().await?;
                return Ok(BindingConsumeOutcome::Conflict);
            }
            if let Some(token) = context_token {
                let cipher = try_encrypt_secret(token, self.secret_key.as_deref())
                    .map_err(|_| BindingStoreError::Crypto)?;
                queries::recipient_bindings::update_context_token(
                    &mut *transaction,
                    existing.id,
                    &cipher,
                    &hash_token(token),
                    captured_at,
                    now,
                )
                .await?;
            }
            let updated = queries::recipient_bind_sessions::mark_bound(
                &mut *transaction,
                session.id,
                existing.id,
                now,
            )
            .await?;
            if updated == 0 {
                return Ok(BindingConsumeOutcome::Unavailable);
            }
            transaction.commit().await?;
            tracing::info!(
                delivery_account_id,
                session_id = session.id,
                binding_id = existing.id,
                "微信接收人绑定已确认"
            );
            return Ok(BindingConsumeOutcome::AlreadyBound {
                session_id: session.id,
                binding_id: existing.id,
            });
        }

        let platform_cipher = try_encrypt_secret(platform_user_id, self.secret_key.as_deref())
            .map_err(|_| BindingStoreError::Crypto)?;
        let (context_cipher, context_hash) = match context_token {
            Some(token) => (
                Some(
                    try_encrypt_secret(token, self.secret_key.as_deref())
                        .map_err(|_| BindingStoreError::Crypto)?,
                ),
                Some(hash_token(token)),
            ),
            None => (None, None),
        };
        let binding_id = match queries::recipient_bindings::insert_wechat(
            &mut *transaction,
            session.recipient_id,
            delivery_account_id,
            &platform_cipher,
            &platform_user_hash,
            context_cipher.as_deref(),
            context_hash.as_deref(),
            context_token.map(|_| captured_at),
            now,
        )
        .await
        {
            Ok(id) => id,
            Err(sqlx::Error::Database(database)) if database.is_unique_violation() => {
                queries::recipient_bind_sessions::set_status(
                    &mut *transaction,
                    session.id,
                    "conflict",
                    None,
                    now,
                )
                .await?;
                transaction.commit().await?;
                return Ok(BindingConsumeOutcome::Conflict);
            }
            Err(error) => return Err(BindingStoreError::Database(error)),
        };
        let updated = queries::recipient_bind_sessions::mark_bound(
            &mut *transaction,
            session.id,
            binding_id,
            now,
        )
        .await?;
        if updated == 0 {
            return Ok(BindingConsumeOutcome::Unavailable);
        }
        transaction.commit().await?;
        tracing::info!(
            delivery_account_id,
            session_id = session.id,
            binding_id,
            "微信接收人绑定完成"
        );
        Ok(BindingConsumeOutcome::Bound {
            session_id: session.id,
            binding_id,
        })
    }

    /// 记录一次失败；第 5 次使会话失效。
    pub async fn record_failure(
        &self,
        session_id: i64,
        now: DateTime<Utc>,
    ) -> Result<(), BindingStoreError> {
        let now = now.naive_utc();
        let mut transaction = self.pool.begin().await?;
        let Some(session) =
            queries::recipient_bind_sessions::find_by_id_for_update(&mut *transaction, session_id)
                .await?
        else {
            return Ok(());
        };
        if session.status != "pending" {
            return Ok(());
        }
        queries::recipient_bind_sessions::record_failure(
            &mut *transaction,
            session_id,
            now,
            i32::from(MAX_BIND_FAILURES),
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_outcomes_redact_binding_codes() {
        let code = BindCode::generate();
        let session = BindingSession::new(
            1,
            2,
            3,
            &code,
            DateTime::<Utc>::from_timestamp(1, 0).unwrap(),
        );
        let issued = IssuedBindingSession {
            session,
            code: code.clone(),
        };
        let rendered = format!("{issued:?}");
        assert!(!rendered.contains(code.expose()));
    }
}
