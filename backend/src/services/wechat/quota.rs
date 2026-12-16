//! 微信 `context_token` 出站额度与提醒。

use chrono::{DateTime, Utc};
use sqlx::MySqlPool;

use crate::db::queries;
use crate::services::wechat::token::{
    NoticeType, WECHAT_CONTEXT_QUOTA_NOTICE, append_reminder, notice_key,
};

/// 一次微信出站前的额度快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WechatQuotaPolicy {
    /// 单个 context_token 的估算出站额度。
    pub send_limit: i32,
    /// 额度提醒所在的成功出站序号。
    pub reminder_at: i32,
}

impl Default for WechatQuotaPolicy {
    fn default() -> Self {
        Self {
            send_limit: 10,
            reminder_at: 9,
        }
    }
}

/// 一次微信出站前的额度快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WechatQuotaContext {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 微信绑定。
    pub recipient_binding_id: i64,
    /// 当前 token 哈希。
    pub token_hash: String,
    /// 已成功出站次数。
    pub send_count: i32,
    /// 出站额度上限。
    pub send_limit: i32,
    /// 本次发送是否会触发额度提醒。
    pub reminder: bool,
}

/// 读取某个微信绑定的额度上下文；绑定、接收人或账号不可用时返回 `None`。
pub async fn prepare(
    pool: &MySqlPool,
    recipient_binding_id: i64,
) -> Result<Option<WechatQuotaContext>, sqlx::Error> {
    prepare_with_policy(pool, recipient_binding_id, WechatQuotaPolicy::default()).await
}

/// 读取某个微信绑定的额度上下文；绑定、接收人或账号不可用时返回 `None`。
pub async fn prepare_with_policy(
    pool: &MySqlPool,
    recipient_binding_id: i64,
    policy: WechatQuotaPolicy,
) -> Result<Option<WechatQuotaContext>, sqlx::Error> {
    let Some(binding) = queries::recipient_bindings::find_by_id(pool, recipient_binding_id).await?
    else {
        return Ok(None);
    };
    if binding.provider != "wechat_ilink" || binding.context_token_stale_at.is_some() {
        return Ok(None);
    }
    let Some(token_hash) = binding.context_token_hash.clone() else {
        return Ok(None);
    };
    let Some(recipient) = queries::recipients::find_by_id(pool, binding.recipient_id).await? else {
        return Ok(None);
    };
    let send_limit = policy.send_limit;
    if send_limit <= 1 {
        return Ok(None);
    }
    let send_count = binding.context_token_send_count;
    let reminder = send_count + 1 == policy.reminder_at;
    Ok(Some(WechatQuotaContext {
        owner_user_id: recipient.owner_user_id,
        recipient_id: binding.recipient_id,
        recipient_binding_id: binding.id,
        token_hash,
        send_count,
        send_limit,
        reminder,
    }))
}

/// 若本次发送会触发额度提醒，则把提醒附加到业务正文后。
pub fn append_reminder_if_due(body: &str, context: &WechatQuotaContext) -> String {
    if context.reminder {
        append_reminder(body, WECHAT_CONTEXT_QUOTA_NOTICE)
    } else {
        body.to_string()
    }
}

/// 成功出站后递增计数；若本次是额度提醒消息，则记录一次去重提醒。
pub async fn record_success(
    pool: &MySqlPool,
    context: &WechatQuotaContext,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    queries::recipient_bindings::increment_context_token_send_count(
        pool,
        context.recipient_binding_id,
        now.naive_utc(),
    )
    .await?;
    if !context.reminder {
        return Ok(());
    }
    let Some(notice_id) = queries::delivery_notices::claim(
        pool,
        &queries::delivery_notices::NewNotice {
            owner_user_id: context.owner_user_id,
            recipient_id: Some(context.recipient_id),
            delivery_id: None,
            channel_id: None,
            recipient_binding_id: Some(context.recipient_binding_id),
            notice_type: NoticeType::ContextQuota.as_str(),
            dedupe_key: &notice_key(
                context.recipient_id,
                NoticeType::ContextQuota,
                &context.token_hash,
            ),
            token_hash: Some(&context.token_hash),
            status: "sent",
            title: "微信上下文额度提醒",
            body: WECHAT_CONTEXT_QUOTA_NOTICE,
            now: now.naive_utc(),
        },
    )
    .await?
    else {
        return Ok(());
    };
    queries::delivery_notices::mark_sent(pool, notice_id, now.naive_utc()).await?;
    Ok(())
}
