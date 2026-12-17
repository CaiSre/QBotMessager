//! 微信入站私聊的绑定与上下文持久化。
//!
//! poller 完成群聊、空消息和发送者校验后调用本模块。已有绑定只刷新最新
//! `context_token`；未绑定用户只有在文本包含有效绑定码时才创建绑定。

use chrono::{DateTime, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::crypto::{hash_token, try_encrypt_secret};
use crate::db::queries;
use crate::services::wechat::binding::BindCode;
use crate::services::wechat::binding_store::{
    BindingConsumeOutcome, BindingStoreError, WechatBindingService,
};
use crate::services::wechat::poller::InboundText;

/// 入站消息处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundOutcome {
    /// 无文本、无上下文、非绑定码或账号/绑定不可用。
    Ignored,
    /// 已有绑定的上下文 token 已刷新。
    TokenRefreshed {
        /// 刷新后的绑定 ID。
        binding_id: i64,
    },
    /// 本次绑定码创建了绑定。
    Bound {
        /// 新建绑定 ID。
        binding_id: i64,
    },
    /// 绑定码此前已完成，本次幂等返回。
    AlreadyBound {
        /// 已有绑定 ID。
        binding_id: i64,
    },
    /// 平台身份已绑定其他接收人，本次绑定冲突。
    Conflict,
}

impl InboundOutcome {
    /// 本次刷新上下文或新建绑定的接收人绑定；幂等重放不触发消息恢复。
    pub fn refreshed_binding_id(self) -> Option<i64> {
        match self {
            Self::TokenRefreshed { binding_id } | Self::Bound { binding_id } => Some(binding_id),
            Self::AlreadyBound { .. } | Self::Conflict | Self::Ignored => None,
        }
    }
}

/// 入站持久化错误。
#[derive(Debug, Error)]
pub enum InboundError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 敏感字段加密失败。
    #[error("微信入站字段加密失败")]
    Crypto,
    /// 绑定服务错误。
    #[error(transparent)]
    Binding(#[from] BindingStoreError),
}

/// 微信入站消息服务。
#[derive(Clone)]
pub struct WechatInboundService {
    pool: MySqlPool,
    secret_key: Option<String>,
}

impl WechatInboundService {
    /// 创建服务。
    pub fn new(pool: MySqlPool, secret_key: Option<String>) -> Self {
        Self { pool, secret_key }
    }

    /// 处理一条已通过 poller 分类的私聊文本。
    pub async fn handle(
        &self,
        delivery_account_id: i64,
        text: &InboundText,
        now: DateTime<Utc>,
    ) -> Result<InboundOutcome, InboundError> {
        let Some(context_token) = text.context_token.as_ref() else {
            tracing::info!(
                account_id = delivery_account_id,
                message_id = %text.message_id,
                reason = "missing_context_token",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        };
        if text.message_id.trim().is_empty() {
            tracing::info!(
                account_id = delivery_account_id,
                reason = "missing_message_id",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        }
        if text.text.trim().is_empty() {
            tracing::info!(
                account_id = delivery_account_id,
                message_id = %text.message_id,
                reason = "empty_text",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        }
        let Some(account) =
            queries::delivery_accounts::find_by_id(&self.pool, delivery_account_id).await?
        else {
            tracing::info!(
                account_id = delivery_account_id,
                message_id = %text.message_id,
                reason = "account_unavailable",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        };
        if !account.enabled || account.provider != "wechat_ilink" {
            tracing::info!(
                account_id = delivery_account_id,
                message_id = %text.message_id,
                reason = "account_unavailable",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        }

        let from_hash = hash_token(text.from_user_id.expose());
        let captured_at = text.original_created_at.naive_utc();
        let now_utc = now;
        let now = now_utc.naive_utc();
        if let Some(binding) = queries::recipient_bindings::find_for_account_identity(
            &self.pool,
            delivery_account_id,
            "wechat_ilink",
            &from_hash,
        )
        .await?
        {
            // 已绑定用户又发送了另一个接收人的有效绑定码：拒绝绑定并结束该会话，
            // 但最新上下文仍随本条入站消息刷新。对外统一按不可用原因记录日志。
            let mut binding_conflict = false;
            if let Some(code) = BindCode::from_message(&text.text)
                && let Some(session) =
                    queries::recipient_bind_sessions::find_by_code_hash(&self.pool, &code.hash())
                        .await?
                && session.delivery_account_id == delivery_account_id
                && session.provider == "wechat_ilink"
                && session.status == "pending"
                && session.expires_at > now
                && session.recipient_id != binding.recipient_id
            {
                let updated = queries::recipient_bind_sessions::set_status(
                    &self.pool, session.id, "conflict", None, now,
                )
                .await?;
                binding_conflict = updated > 0;
            }
            let cipher = try_encrypt_secret(context_token.expose(), self.secret_key.as_deref())
                .map_err(|_| InboundError::Crypto)?;
            queries::recipient_bindings::update_context_token(
                &self.pool,
                binding.id,
                &cipher,
                &hash_token(context_token.expose()),
                captured_at,
                now,
            )
            .await?;
            queries::wechat_pending::reset_replay_retry_for_binding(&self.pool, binding.id, now)
                .await?;
            if binding_conflict {
                tracing::info!(
                    account_id = delivery_account_id,
                    message_id = %text.message_id,
                    reason = "binding_unavailable",
                    "微信入站消息已忽略"
                );
                return Ok(InboundOutcome::Conflict);
            }
            return Ok(InboundOutcome::TokenRefreshed {
                binding_id: binding.id,
            });
        }

        let Some(code) = BindCode::from_message(&text.text) else {
            tracing::info!(
                account_id = delivery_account_id,
                message_id = %text.message_id,
                reason = "unbound_message",
                "微信入站消息已忽略"
            );
            return Ok(InboundOutcome::Ignored);
        };
        let service = WechatBindingService::new(self.pool.clone(), self.secret_key.clone());
        match service
            .consume_at(
                delivery_account_id,
                "wechat_ilink",
                &code,
                text.from_user_id.expose(),
                Some(context_token.expose()),
                text.original_created_at,
                now_utc,
            )
            .await?
        {
            BindingConsumeOutcome::Unavailable => {
                tracing::info!(
                    account_id = delivery_account_id,
                    message_id = %text.message_id,
                    reason = "binding_unavailable",
                    "微信入站消息已忽略"
                );
                Ok(InboundOutcome::Ignored)
            }
            BindingConsumeOutcome::Conflict => {
                // 对外仅保留统一不可用原因，不暴露码归属或绑定对象。
                tracing::info!(
                    account_id = delivery_account_id,
                    message_id = %text.message_id,
                    reason = "binding_unavailable",
                    "微信入站消息已忽略"
                );
                Ok(InboundOutcome::Conflict)
            }
            BindingConsumeOutcome::Bound { binding_id, .. } => {
                Ok(InboundOutcome::Bound { binding_id })
            }
            BindingConsumeOutcome::AlreadyBound { binding_id, .. } => {
                Ok(InboundOutcome::AlreadyBound { binding_id })
            }
        }
    }
}
