//! 删除投递账号、接收人，或解绑单个平台时的历史去标识化。
//!
//! 调用方必须在同一事务中先执行本模块，再删除账号/接收人/绑定。这里清除可
//! 直接识别平台身份、上下文 token 和自由文本的字段，不改写 delivery/leg/target
//! 的状态、统计数字或时间线；delivery 正文与 payload 属于普通消息数据，按
//! 保留期清理，不在解绑或删除时改写。

use chrono::NaiveDateTime;
use sqlx::{MySql, Transaction};

use crate::error::AppError;

/// 接收人 target 的去标识化展示文本。
pub const REDACTED_RECIPIENT_LABEL: &str = "已删除接收人";
/// QQ 群 target 的去标识化展示文本。
pub const REDACTED_GROUP_LABEL: &str = "已删除群目标";
/// 去标识化后 `target_hash` 的固定前缀，便于区分不可逆的占位值。
pub const REDACTED_TARGET_HASH_PREFIX: &str = "redacted-";
/// 去标识化后通知去重键的固定前缀。
pub const REDACTED_NOTICE_DEDUPE_PREFIX: &str = "redacted-notice-";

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
    WHERE (l.delivery_account_id = ? \
           OR p.recipient_binding_id IN ( \
               SELECT id FROM recipient_bindings WHERE delivery_account_id = ?)) \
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
    WHERE (recipient_id = ? \
           OR recipient_binding_id IN ( \
               SELECT id FROM recipient_bindings WHERE recipient_id = ?)) \
      AND (content <> '' OR status NOT IN ('replayed', 'delivered', 'expired', 'cancelled'))";
const BINDING_PENDING_REDACTION_SQL: &str = "\
    UPDATE wechat_pending_outbox p \
    JOIN delivery_legs l ON l.id = p.delivery_leg_id \
    SET p.content = '', \
        p.cancel_reason = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                               THEN p.cancel_reason ELSE 'binding_removed' END, \
        p.completed_at = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                              THEN p.completed_at ELSE COALESCE(p.completed_at, ?) END, \
        p.updated_at = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                            THEN p.updated_at ELSE ? END, \
        p.status = CASE WHEN p.status IN ('replayed', 'delivered', 'expired', 'cancelled') \
                        THEN p.status ELSE 'cancelled' END \
    WHERE (p.recipient_binding_id = ? \
           OR (p.recipient_id = ? AND l.delivery_account_id = ? AND l.provider = ?)) \
      AND (p.content <> '' \
           OR p.status NOT IN ('replayed', 'delivered', 'expired', 'cancelled'))";

/// 一次去标识化的影响行数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeidentifyReport {
    /// 已清理的 delivery target 数。
    pub targets: u64,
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
             t.target_hash = CASE WHEN t.target_hash NOT LIKE 'redacted-%' \
                                  THEN CONCAT('redacted-', t.id) ELSE t.target_hash END, \
             t.target_label = CASE WHEN t.target_kind = 'qq_group' THEN ? ELSE ? END \
         WHERE l.delivery_account_id = ? \
           AND (t.platform_target IS NOT NULL OR t.error_message IS NOT NULL \
                OR t.recipient_binding_id IS NOT NULL \
                OR t.target_hash NOT LIKE 'redacted-%' \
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

    sqlx::query(
        "UPDATE delivery_notices n \
         SET n.token_hash = NULL, n.body = '', n.error_message = NULL, \
             n.dedupe_key = CONCAT('redacted-notice-', n.id) \
         WHERE n.recipient_binding_id IN ( \
                   SELECT id FROM recipient_bindings WHERE delivery_account_id = ?) \
           AND (n.dedupe_key NOT LIKE 'redacted-notice-%' OR n.token_hash IS NOT NULL \
                OR COALESCE(n.body, '') <> '' OR n.error_message IS NOT NULL)",
    )
    .bind(account_id)
    .execute(&mut **tx)
    .await?;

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
        .bind(recipient_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();

    let targets = sqlx::query(
        "UPDATE delivery_leg_targets \
         SET platform_target = NULL, \
             error_message = NULL, \
             recipient_binding_id = NULL, \
             target_hash = CASE WHEN target_hash NOT LIKE 'redacted-%' \
                                THEN CONCAT('redacted-', id) ELSE target_hash END, \
             target_label = CASE WHEN target_kind = 'qq_group' THEN ? ELSE ? END \
         WHERE recipient_id = ? \
           AND (platform_target IS NOT NULL OR error_message IS NOT NULL \
                OR recipient_binding_id IS NOT NULL \
                OR target_hash NOT LIKE 'redacted-%' \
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

    sqlx::query(
        "UPDATE delivery_notices n \
         SET n.token_hash = NULL, n.body = '', n.error_message = NULL, \
             n.dedupe_key = CONCAT('redacted-notice-', n.id) \
         WHERE (n.recipient_id = ? \
                OR n.recipient_binding_id IN ( \
                    SELECT id FROM recipient_bindings WHERE recipient_id = ?)) \
           AND (n.dedupe_key NOT LIKE 'redacted-notice-%' OR n.token_hash IS NOT NULL \
                OR COALESCE(n.body, '') <> '' OR n.error_message IS NOT NULL)",
    )
    .bind(recipient_id)
    .bind(recipient_id)
    .execute(&mut **tx)
    .await?;

    Ok(DeidentifyReport {
        targets,
        pending,
        login_sessions: 0,
    })
}

/// 清理单个平台绑定相关历史；调用方随后删除该绑定。
///
/// 只清理该绑定对应的平台身份、待补发正文与通知字段，保留逻辑接收人及其他
/// 平台绑定的历史，也保留 delivery 正文供保留期治理。
pub async fn deidentify_binding_history(
    tx: &mut Transaction<'_, MySql>,
    binding_id: i64,
    recipient_id: i64,
    account_id: i64,
    provider: &str,
    now: NaiveDateTime,
) -> Result<DeidentifyReport, AppError> {
    let pending = sqlx::query(BINDING_PENDING_REDACTION_SQL)
        .bind(now)
        .bind(now)
        .bind(binding_id)
        .bind(recipient_id)
        .bind(account_id)
        .bind(provider)
        .execute(&mut **tx)
        .await?
        .rows_affected();

    let targets = sqlx::query(
        "UPDATE delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         SET t.platform_target = NULL, \
             t.error_message = NULL, \
             t.recipient_binding_id = NULL, \
             t.target_hash = CASE WHEN t.target_hash NOT LIKE 'redacted-%' \
                                  THEN CONCAT('redacted-', t.id) ELSE t.target_hash END \
         WHERE (t.recipient_binding_id = ? \
                OR (t.recipient_id = ? AND l.delivery_account_id = ? AND l.provider = ?)) \
           AND (t.platform_target IS NOT NULL OR t.error_message IS NOT NULL \
                OR t.recipient_binding_id IS NOT NULL \
                OR t.target_hash NOT LIKE 'redacted-%')",
    )
    .bind(binding_id)
    .bind(recipient_id)
    .bind(account_id)
    .bind(provider)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    sqlx::query(
        "UPDATE delivery_notices n \
         SET n.token_hash = NULL, n.body = '', n.error_message = NULL, \
             n.dedupe_key = CONCAT('redacted-notice-', n.id) \
         WHERE n.recipient_binding_id = ? \
           AND (n.dedupe_key NOT LIKE 'redacted-notice-%' OR n.token_hash IS NOT NULL \
                OR COALESCE(n.body, '') <> '' OR n.error_message IS NOT NULL)",
    )
    .bind(binding_id)
    .execute(&mut **tx)
    .await?;

    Ok(DeidentifyReport {
        targets,
        pending,
        login_sessions: 0,
    })
}
