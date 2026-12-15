//! 删除投递账号或接收人前的历史去标识化。
//!
//! 调用方必须在同一事务中先执行本模块，再删除账号或接收人。这里只清除可直接
//! 识别平台身份、上下文 token 和自由文本的字段，不改写 delivery/leg/target 的
//! 状态、统计数字或时间线。

use chrono::NaiveDateTime;
use sqlx::{MySql, Transaction};

use crate::error::AppError;

/// 兼容日志中的去标识化目标。
pub const REDACTED_PUSH_TARGET: &str = "已删除目标";
/// 接收人 target 的去标识化展示文本。
pub const REDACTED_RECIPIENT_LABEL: &str = "已删除接收人";
/// QQ 群 target 的去标识化展示文本。
pub const REDACTED_GROUP_LABEL: &str = "已删除群目标";

const ACCOUNT_PENDING_REDACTION_SQL: &str = "\
    UPDATE wechat_pending_outbox p \
    JOIN delivery_legs l ON l.id = p.delivery_leg_id \
    SET p.content = '', \
        p.cancel_reason = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                               THEN p.cancel_reason ELSE 'delivery_unavailable' END, \
        p.completed_at = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                              THEN p.completed_at ELSE COALESCE(p.completed_at, ?) END, \
        p.updated_at = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                            THEN p.updated_at ELSE ? END, \
        p.status = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                        THEN p.status ELSE 'cancelled' END \
    WHERE l.delivery_account_id = ? \
      AND (p.content <> '' \
           OR p.status NOT IN ('replayed', 'delivered', 'expired', 'cancelled'))";
const RECIPIENT_PENDING_REDACTION_SQL: &str = "\
    UPDATE wechat_pending_outbox \
    SET content = '', \
        cancel_reason = CASE WHEN status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                             THEN cancel_reason ELSE 'binding_removed' END, \
        completed_at = CASE WHEN status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                            THEN completed_at ELSE COALESCE(completed_at, ?) END, \
        updated_at = CASE WHEN status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                          THEN updated_at ELSE ? END, \
        status = CASE WHEN status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                      THEN status ELSE 'cancelled' END \
    WHERE recipient_id = ? \
      AND (content <> '' OR status NOT IN ('replayed', 'delivered', 'expired', 'cancelled'))";

/// 一次去标识化的影响行数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeidentifyReport {
    /// 已清理的 delivery target 数。
    pub targets: u64,
    /// 已清理的兼容推送日志数。
    pub push_logs: u64,
    /// 已清理的微信待补发记录数。
    pub pending: u64,
    /// 已清理的微信登录会话数。
    pub login_sessions: u64,
}

/// 清理投递账号相关历史；调用方随后删除账号行与 provider 私有凭据。
pub async fn deidentify_account_history(
    tx: &mut Transaction<'_, MySql>,
    account_id: i64,
    now: NaiveDateTime,
) -> Result<DeidentifyReport, AppError> {
    let pending = sqlx::query(ACCOUNT_PENDING_REDACTION_SQL)
        .bind(now)
        .bind(now)
        .bind(account_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();

    let targets = sqlx::query(
        "UPDATE delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         SET t.platform_target = NULL, \
             t.error_message = NULL, \
             t.recipient_binding_id = NULL, \
             t.target_label = CASE WHEN t.target_kind = 'qq_group' THEN ? ELSE ? END \
         WHERE l.delivery_account_id = ? \
           AND (t.platform_target IS NOT NULL OR t.error_message IS NOT NULL \
                OR t.recipient_binding_id IS NOT NULL \
                OR t.target_label NOT IN (?, ?))",
    )
    .bind(REDACTED_GROUP_LABEL)
    .bind(REDACTED_RECIPIENT_LABEL)
    .bind(account_id)
    .bind(REDACTED_GROUP_LABEL)
    .bind(REDACTED_RECIPIENT_LABEL)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    let mut push_logs = sqlx::query(
        "UPDATE push_logs p \
         JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         SET p.target = ?, p.error_message = NULL \
         WHERE l.delivery_account_id = ? \
           AND (p.target <> ? OR p.error_message IS NOT NULL)",
    )
    .bind(REDACTED_PUSH_TARGET)
    .bind(account_id)
    .bind(REDACTED_PUSH_TARGET)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    push_logs += sqlx::query(
        "UPDATE push_logs \
         SET target = ?, error_message = NULL \
         WHERE delivery_account_id = ? \
           AND (target <> ? OR error_message IS NOT NULL)",
    )
    .bind(REDACTED_PUSH_TARGET)
    .bind(account_id)
    .bind(REDACTED_PUSH_TARGET)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    push_logs += sqlx::query(
        "UPDATE push_logs p \
         JOIN delivery_accounts a ON a.legacy_bot_profile_id = p.bot_profile_id \
         SET p.target = ?, p.error_message = NULL \
         WHERE a.id = ? AND a.legacy_bot_profile_id IS NOT NULL \
           AND (p.target <> ? OR p.error_message IS NOT NULL)",
    )
    .bind(REDACTED_PUSH_TARGET)
    .bind(account_id)
    .bind(REDACTED_PUSH_TARGET)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    let login_sessions = sqlx::query(
        "UPDATE wechat_login_sessions \
         SET qrcode = '', qrcode_url = NULL, ilink_bot_id = NULL, ilink_user_id = NULL, \
             bot_token = NULL, last_error_message = NULL \
         WHERE delivery_account_id = ? \
           AND (qrcode <> '' OR qrcode_url IS NOT NULL OR ilink_bot_id IS NOT NULL \
                OR ilink_user_id IS NOT NULL OR bot_token IS NOT NULL \
                OR last_error_message IS NOT NULL)",
    )
    .bind(account_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    Ok(DeidentifyReport {
        targets,
        push_logs,
        pending,
        login_sessions,
    })
}

/// 清理接收人相关历史；调用方随后删除接收人，级联移除绑定与 token。
pub async fn deidentify_recipient_history(
    tx: &mut Transaction<'_, MySql>,
    recipient_id: i64,
    now: NaiveDateTime,
) -> Result<DeidentifyReport, AppError> {
    let pending = sqlx::query(RECIPIENT_PENDING_REDACTION_SQL)
        .bind(now)
        .bind(now)
        .bind(recipient_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();

    let targets = sqlx::query(
        "UPDATE delivery_leg_targets \
         SET platform_target = NULL, \
             error_message = NULL, \
             recipient_binding_id = NULL, \
             target_label = CASE WHEN target_kind = 'qq_group' THEN ? ELSE ? END \
         WHERE recipient_id = ? \
           AND (platform_target IS NOT NULL OR error_message IS NOT NULL \
                OR recipient_binding_id IS NOT NULL \
                OR target_label NOT IN (?, ?))",
    )
    .bind(REDACTED_GROUP_LABEL)
    .bind(REDACTED_RECIPIENT_LABEL)
    .bind(recipient_id)
    .bind(REDACTED_GROUP_LABEL)
    .bind(REDACTED_RECIPIENT_LABEL)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    let push_logs = sqlx::query(
        "UPDATE push_logs p \
         JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
         SET p.target = ?, p.error_message = NULL \
         WHERE t.recipient_id = ? \
           AND (p.target <> ? OR p.error_message IS NOT NULL)",
    )
    .bind(REDACTED_PUSH_TARGET)
    .bind(recipient_id)
    .bind(REDACTED_PUSH_TARGET)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    Ok(DeidentifyReport {
        targets,
        push_logs,
        pending,
        login_sessions: 0,
    })
}
