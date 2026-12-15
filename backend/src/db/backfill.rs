//! legacy 投递数据的一次性回填与核对。
//!
//! `bot_profiles` 等旧表在回滚窗口内保留。本模块把旧机器人、默认 openid、
//! 默认群、通道和推送日志映射到新的投递聚合；平台用户 ID 必须在应用侧用
//! Fernet 加密后再落库，因此不能放在纯 SQL 迁移里。
//!
//! 回填在单个事务内完成，数量和唯一性核对通过后才写入完成标记。任何不一致
//! 都会返回错误并回滚，避免带着半迁移数据继续提供写服务。

use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveDateTime, Timelike, Utc};
use serde_json::Value;
use sqlx::{MySqlConnection, MySqlPool};
use thiserror::Error;

use crate::crypto::{CryptoError, hash_token, try_encrypt_secret};
use crate::db::models::{ACCOUNT_PROVIDER_QQ, BotProfile};

/// 回填完成标记；存在且值为 `done` 时跳过后续启动回填。
const BACKFILL_MARKER: &str = "delivery_legacy_backfill_v1";
const BACKFILL_DONE: &str = "done";

/// 一次回填的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyBackfillReport {
    /// 是否因完成标记而跳过。
    pub skipped: bool,
    /// 回填的投递账号数。
    pub delivery_accounts: i64,
    /// 回填的 QQ 账号数。
    pub qq_accounts: i64,
    /// 新建或复用的逻辑接收人数。
    pub recipients: i64,
    /// 写入的平台绑定数。
    pub recipient_bindings: i64,
    /// 写入的通道 destination 数。
    pub channel_destinations: i64,
    /// 写入的接收人目标数。
    pub recipient_targets: i64,
    /// 写入的 QQ 群目标数。
    pub group_targets: i64,
    /// 关联到投递账号的历史推送日志数。
    pub push_logs_linked: u64,
    /// 被统一置为过期的旧 QQ 绑定会话数。
    pub qq_bind_sessions_expired: u64,
}

/// legacy 回填失败。
#[derive(Debug, Error)]
pub enum LegacyBackfillError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 敏感字段加密失败。
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// 旧数据格式不合法。
    #[error("legacy 回填数据无效：{0}")]
    InvalidLegacyData(String),
    /// 回填后的数量或唯一性核对失败。
    #[error("legacy 回填核对失败：{0}")]
    Verification(String),
}

/// 执行一次性回填。
///
/// 空库不写完成标记，避免首次引导随后创建的机器人错过迁移；有旧机器人时
/// 必须在同一进程中完成回填和核对。
pub async fn run_legacy_backfill(
    pool: &MySqlPool,
    secret_key: Option<&str>,
) -> Result<LegacyBackfillReport, LegacyBackfillError> {
    let marker: Option<String> =
        sqlx::query_scalar("SELECT `value` FROM system_settings WHERE `key` = ?")
            .bind(BACKFILL_MARKER)
            .fetch_optional(pool)
            .await?;
    if marker.as_deref() == Some(BACKFILL_DONE) {
        return Ok(LegacyBackfillReport {
            skipped: true,
            ..LegacyBackfillReport::default()
        });
    }

    let bots = sqlx::query_as::<_, BotProfile>(
        "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
         default_group_openid, enabled, created_at FROM bot_profiles ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    if bots.is_empty() {
        return Ok(LegacyBackfillReport::default());
    }

    // DATETIME(0) 会取整亚秒；基准时间统一截断到秒，避免“置为过期”后
    // 仍比核对参数大不到一秒而误报。
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("0 是合法纳秒");
    let mut tx = pool.begin().await?;
    let mut report = LegacyBackfillReport::default();
    let mut account_ids = BTreeMap::new();
    let mut recipient_ids_by_bot = BTreeMap::new();
    let mut expected_recipients = BTreeSet::new();
    let mut expected_bindings = 0_i64;

    for bot in &bots {
        let account_id = ensure_delivery_account(&mut tx, bot, now).await?;
        account_ids.insert(bot.id, account_id);
        let qq_created = ensure_qq_account(&mut tx, bot, account_id, now).await?;
        report.delivery_accounts += 1;
        report.qq_accounts += i64::from(qq_created);

        let openids = normalize_legacy_openids(&bot.default_openids)?;
        let mut recipient_ids = Vec::with_capacity(openids.len());
        for openid in openids {
            let identity_hash = hash_token(&openid);
            let recipient_id =
                ensure_recipient(&mut tx, bot.owner_user_id, &identity_hash, now).await?;
            ensure_binding(
                &mut tx,
                recipient_id,
                account_id,
                ACCOUNT_PROVIDER_QQ,
                &openid,
                secret_key,
                now,
            )
            .await?;
            recipient_ids.push(recipient_id);
            expected_recipients.insert((bot.owner_user_id, identity_hash));
            expected_bindings += 1;
        }
        recipient_ids_by_bot.insert(bot.id, recipient_ids);
    }
    report.recipients = expected_recipients.len() as i64;
    report.recipient_bindings = expected_bindings;

    let channels: Vec<(i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT c.id, c.bot_profile_id, b.default_group_openid \
         FROM channels c JOIN bot_profiles b ON b.id = c.bot_profile_id \
         WHERE c.bot_profile_id IS NOT NULL ORDER BY c.id",
    )
    .fetch_all(&mut *tx)
    .await?;

    for (channel_id, bot_profile_id, default_group_openid) in channels {
        let bot_profile_id = bot_profile_id.ok_or_else(|| {
            LegacyBackfillError::Verification("旧通道缺少 bot_profile_id".to_string())
        })?;
        let account_id = account_ids.get(&bot_profile_id).copied().ok_or_else(|| {
            LegacyBackfillError::Verification(format!(
                "通道 {channel_id} 引用的机器人 {bot_profile_id} 没有投递账号映射"
            ))
        })?;

        ensure_destination(&mut tx, channel_id, account_id, now).await?;
        report.channel_destinations += 1;

        if let Some(recipient_ids) = recipient_ids_by_bot.get(&bot_profile_id) {
            for recipient_id in recipient_ids {
                ensure_recipient_target(&mut tx, channel_id, *recipient_id, now).await?;
                report.recipient_targets += 1;
            }
        }

        if let Some(group_openid) = default_group_openid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            ensure_group_target(&mut tx, channel_id, group_openid, now).await?;
            report.group_targets += 1;
        }
    }

    let expired = sqlx::query(
        "UPDATE qq_bind_sessions SET expires_at = ? WHERE status = 'pending' AND expires_at > ?",
    )
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    report.qq_bind_sessions_expired = expired.rows_affected();

    let linked = sqlx::query(
        "UPDATE push_logs p JOIN delivery_accounts a \
         ON a.legacy_bot_profile_id = p.bot_profile_id \
         SET p.delivery_account_id = a.id \
         WHERE p.bot_profile_id IS NOT NULL AND p.delivery_account_id IS NULL",
    )
    .execute(&mut *tx)
    .await?;
    report.push_logs_linked = linked.rows_affected();

    verify_backfill(&mut tx, bots.len() as i64, &report, now).await?;

    sqlx::query(
        "INSERT INTO system_settings (`key`, `value`, updated_at, created_at) VALUES (?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
    )
    .bind(BACKFILL_MARKER)
    .bind(BACKFILL_DONE)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(report)
}

async fn ensure_delivery_account(
    conn: &mut MySqlConnection,
    bot: &BotProfile,
    now: NaiveDateTime,
) -> Result<i64, LegacyBackfillError> {
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM delivery_accounts WHERE legacy_bot_profile_id = ?",
    )
    .bind(bot.id)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }

    let base = if bot.name.trim().is_empty() {
        format!("QQ 账号 {}", bot.id)
    } else {
        bot.name.trim().to_string()
    };
    let name = unique_name(conn, bot.owner_user_id, &base, "delivery_accounts").await?;
    let result = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, legacy_bot_profile_id, created_at, updated_at) \
         VALUES (?, ?, 'qq', ?, ?, ?, ?)",
    )
    .bind(bot.owner_user_id)
    .bind(name)
    .bind(bot.enabled)
    .bind(bot.id)
    .bind(bot.created_at)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(result.last_insert_id() as i64)
}

async fn ensure_qq_account(
    conn: &mut MySqlConnection,
    bot: &BotProfile,
    delivery_account_id: i64,
    now: NaiveDateTime,
) -> Result<bool, sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT delivery_account_id FROM qq_accounts WHERE delivery_account_id = ?",
    )
    .bind(delivery_account_id)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO qq_accounts \
         (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(delivery_account_id)
    .bind(&bot.qq_appid)
    .bind(&bot.qq_app_secret)
    .bind(&bot.qq_host)
    .bind(bot.created_at)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

async fn ensure_recipient(
    conn: &mut MySqlConnection,
    owner_user_id: i64,
    identity_hash: &str,
    now: NaiveDateTime,
) -> Result<i64, LegacyBackfillError> {
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM recipients WHERE owner_user_id = ? AND legacy_identity_hash = ?",
    )
    .bind(owner_user_id)
    .bind(identity_hash)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }

    let base = format!("QQ 用户 {identity_hash}");
    let name = unique_name(conn, owner_user_id, &base, "recipients").await?;
    let result = sqlx::query(
        "INSERT INTO recipients \
         (owner_user_id, name, enabled, legacy_identity_hash, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(identity_hash)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(result.last_insert_id() as i64)
}

async fn ensure_binding(
    conn: &mut MySqlConnection,
    recipient_id: i64,
    delivery_account_id: i64,
    provider: &str,
    platform_user_id: &str,
    secret_key: Option<&str>,
    now: NaiveDateTime,
) -> Result<(), LegacyBackfillError> {
    let platform_user_hash = hash_token(platform_user_id);
    if let Some((binding_id, existing_recipient_id)) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT id, recipient_id FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = ? AND platform_user_hash = ?",
    )
    .bind(delivery_account_id)
    .bind(provider)
    .bind(&platform_user_hash)
    .fetch_optional(&mut *conn)
    .await?
    {
        if existing_recipient_id != recipient_id {
            return Err(LegacyBackfillError::Verification(format!(
                "投递账号 {delivery_account_id} 的平台身份已绑定到其他接收人（binding {binding_id}）"
            )));
        }
        return Ok(());
    }

    if let Some((binding_id, existing_hash)) = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, platform_user_hash FROM recipient_bindings \
         WHERE recipient_id = ? AND delivery_account_id = ? AND provider = ?",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(provider)
    .fetch_optional(&mut *conn)
    .await?
    {
        if existing_hash != platform_user_hash {
            return Err(LegacyBackfillError::Verification(format!(
                "接收人 {recipient_id} 在投递账号 {delivery_account_id} 已有不同平台身份（binding {binding_id}）"
            )));
        }
        return Ok(());
    }

    let platform_user_id = try_encrypt_secret(platform_user_id, secret_key)?;
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(provider)
    .bind(platform_user_id)
    .bind(&platform_user_hash)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn ensure_destination(
    conn: &mut MySqlConnection,
    channel_id: i64,
    delivery_account_id: i64,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_destinations WHERE channel_id = ? AND provider = 'qq'",
    )
    .bind(channel_id)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO channel_destinations \
         (channel_id, provider, delivery_account_id, created_at, updated_at) \
         VALUES (?, 'qq', ?, ?, ?)",
    )
    .bind(channel_id)
    .bind(delivery_account_id)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn ensure_recipient_target(
    conn: &mut MySqlConnection,
    channel_id: i64,
    recipient_id: i64,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_targets \
         WHERE channel_id = ? AND provider = 'qq' AND recipient_id = ?",
    )
    .bind(channel_id)
    .bind(recipient_id)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO channel_targets \
         (channel_id, provider, target_kind, recipient_id, created_at) \
         VALUES (?, 'qq', 'recipient', ?, ?)",
    )
    .bind(channel_id)
    .bind(recipient_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn ensure_group_target(
    conn: &mut MySqlConnection,
    channel_id: i64,
    group_openid: &str,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_targets \
         WHERE channel_id = ? AND target_kind = 'qq_group' AND qq_group_openid = ?",
    )
    .bind(channel_id)
    .bind(group_openid)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO channel_targets \
         (channel_id, provider, target_kind, qq_group_openid, created_at) \
         VALUES (?, 'qq', 'qq_group', ?, ?)",
    )
    .bind(channel_id)
    .bind(group_openid)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn unique_name(
    conn: &mut MySqlConnection,
    owner_user_id: i64,
    base: &str,
    table: &str,
) -> Result<String, sqlx::Error> {
    let base = truncate_chars(base.trim(), 128);
    let base = if base.is_empty() {
        "未命名".to_string()
    } else {
        base
    };
    for attempt in 0..10_000_u32 {
        let candidate = if attempt == 0 {
            base.clone()
        } else {
            let suffix = format!(" [#{attempt}]");
            let keep = 128usize.saturating_sub(suffix.chars().count());
            format!("{}{}", truncate_chars(&base, keep), suffix)
        };
        let exists: Option<i64> =
            match table {
                "delivery_accounts" => sqlx::query_scalar(
                    "SELECT id FROM delivery_accounts WHERE owner_user_id = ? AND name = ? LIMIT 1",
                )
                .bind(owner_user_id)
                .bind(&candidate)
                .fetch_optional(&mut *conn)
                .await?,
                "recipients" => {
                    sqlx::query_scalar(
                        "SELECT id FROM recipients WHERE owner_user_id = ? AND name = ? LIMIT 1",
                    )
                    .bind(owner_user_id)
                    .bind(&candidate)
                    .fetch_optional(&mut *conn)
                    .await?
                }
                _ => {
                    return Err(sqlx::Error::Protocol(
                        "legacy 回填使用了未知名称表".to_string(),
                    ));
                }
            };
        if exists.is_none() {
            return Ok(candidate);
        }
    }
    Err(sqlx::Error::Protocol(
        "legacy 回填生成唯一名称超过上限".to_string(),
    ))
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn normalize_legacy_openids(value: &Value) -> Result<Vec<String>, LegacyBackfillError> {
    let Value::Array(items) = value else {
        return Err(LegacyBackfillError::InvalidLegacyData(
            "default_openids 必须是 JSON 数组".to_string(),
        ));
    };
    let mut openids = BTreeSet::new();
    for item in items {
        let Value::String(openid) = item else {
            return Err(LegacyBackfillError::InvalidLegacyData(
                "default_openids 只能包含字符串".to_string(),
            ));
        };
        let openid = openid.trim();
        if !openid.is_empty() {
            openids.insert(openid.to_string());
        }
    }
    Ok(openids.into_iter().collect())
}

async fn verify_backfill(
    conn: &mut MySqlConnection,
    expected_accounts: i64,
    report: &LegacyBackfillReport,
    now: NaiveDateTime,
) -> Result<(), LegacyBackfillError> {
    let actual_accounts: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts \
         WHERE legacy_bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("投递账号数", expected_accounts, actual_accounts)?;

    let actual_qq_accounts: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_accounts q \
         JOIN delivery_accounts a ON a.id = q.delivery_account_id \
         WHERE a.legacy_bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("QQ 账号数", expected_accounts, actual_qq_accounts)?;

    let actual_recipients: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients WHERE legacy_identity_hash IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("接收人数", report.recipients, actual_recipients)?;

    let actual_bindings: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings b \
         JOIN delivery_accounts a ON a.id = b.delivery_account_id \
         WHERE a.legacy_bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("接收人绑定数", report.recipient_bindings, actual_bindings)?;

    let actual_destinations: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations d \
         JOIN delivery_accounts a ON a.id = d.delivery_account_id \
         WHERE a.legacy_bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal(
        "通道 destination 数",
        report.channel_destinations,
        actual_destinations,
    )?;

    let actual_recipient_targets: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets t \
         JOIN channels c ON c.id = t.channel_id \
         JOIN delivery_accounts a ON a.legacy_bot_profile_id = c.bot_profile_id \
         WHERE t.target_kind = 'recipient' AND t.provider = 'qq'",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal(
        "接收人通道目标数",
        report.recipient_targets,
        actual_recipient_targets,
    )?;

    let actual_group_targets: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets t \
         JOIN channels c ON c.id = t.channel_id \
         JOIN delivery_accounts a ON a.legacy_bot_profile_id = c.bot_profile_id \
         WHERE t.target_kind = 'qq_group'",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("QQ 群目标数", report.group_targets, actual_group_targets)?;

    let expected_logs: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs WHERE bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    let actual_logs: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs \
         WHERE bot_profile_id IS NOT NULL AND delivery_account_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("push_logs 关联数", expected_logs, actual_logs)?;

    let duplicate_bindings: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM ( \
           SELECT delivery_account_id, provider, platform_user_hash \
           FROM recipient_bindings \
           GROUP BY delivery_account_id, provider, platform_user_hash \
           HAVING COUNT(*) > 1 \
         ) duplicates",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("重复平台绑定数", 0, duplicate_bindings)?;

    let pending_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_bind_sessions \
         WHERE status = 'pending' AND expires_at > ?",
    )
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("未过期旧 QQ 绑定会话数", 0, pending_sessions)?;

    Ok(())
}

fn expect_equal(label: &str, expected: i64, actual: i64) -> Result<(), LegacyBackfillError> {
    if expected == actual {
        Ok(())
    } else {
        Err(LegacyBackfillError::Verification(format!(
            "{label}不一致：期望 {expected}，实际 {actual}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_openids_by_trimming_and_deduplicating() {
        let value = serde_json::json!([" a ", "b", "a", "", "  "]);
        assert_eq!(
            normalize_legacy_openids(&value).expect("合法数组"),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn rejects_non_array_openids() {
        let error = normalize_legacy_openids(&serde_json::json!({"openid": "a"}))
            .expect_err("对象不是合法默认目标");
        assert!(matches!(error, LegacyBackfillError::InvalidLegacyData(_)));
    }

    #[test]
    fn truncates_names_by_char_count() {
        assert_eq!(truncate_chars("投递账号", 2), "投递");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }
}
