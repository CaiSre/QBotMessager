//! 一次性 legacy 投递身份迁移 adapter。
//!
//! cleanup 迁移会删除 `bot_profiles`、`qq_bind_sessions` 与旧身份列，因此本 adapter
//! 在 cleanup 边界之前运行：读取仍存在的旧表/旧列，把剩余数据映射到投递账号、
//! 逻辑接收人、绑定、通道 destination/target 与 `push_logs` 关联，并丢弃旧绑定会话。
//!
//! adapter 只用于升级窗口的迁移步骤，不提供运行期兼容。它检测当前 schema 而不是
//! 信任旧的 `delivery_legacy_backfill_v1` 完成标记；映射与核对在单个事务内完成，
//! 任何不一致都会返回错误并回滚，调用方不得继续执行破坏性 DDL。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{NaiveDateTime, Timelike, Utc};
use serde_json::Value;
use sqlx::{MySqlConnection, MySqlPool};
use thiserror::Error;

use crate::crypto::{CryptoError, hash_token, try_encrypt_secret};

const LEGACY_PROVIDER_QQ: &str = "qq";

/// 一次 legacy 身份迁移的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyIdentityMigrationReport {
    /// 当前库不存在任何 legacy 表/列，已跳过。
    pub skipped: bool,
    /// 处理的 `bot_profiles` 行数。
    pub bot_profiles: i64,
    /// 新建的投递账号数（复用旧映射不计入）。
    pub delivery_accounts_created: i64,
    /// 新建的 QQ 账号配置数。
    pub qq_accounts_created: i64,
    /// 映射并核对过的逻辑接收人数。
    pub recipients: i64,
    /// 新建的逻辑接收人数。
    pub recipients_created: i64,
    /// 映射并核对过的接收人绑定数。
    pub recipient_bindings: i64,
    /// 新建的接收人绑定数。
    pub recipient_bindings_created: i64,
    /// 映射并核对过的 legacy 通道 destination 数。
    pub channel_destinations: i64,
    /// 新建的通道 destination 数。
    pub channel_destinations_created: i64,
    /// 映射并核对过的接收人通道目标数。
    pub recipient_targets: i64,
    /// 新建的接收人通道目标数。
    pub recipient_targets_created: i64,
    /// 映射并核对过的 QQ 群目标数。
    pub group_targets: i64,
    /// 新建的 QQ 群目标数。
    pub group_targets_created: i64,
    /// 新关联到投递账号的历史推送日志数。
    pub push_logs_linked: u64,
    /// 核对过 `delivery_account_id` 的 legacy 推送日志数。
    pub push_logs_verified: i64,
    /// 随旧表删除而被丢弃的旧 QQ 绑定会话总数。
    pub qq_bind_sessions_discarded: i64,
    /// 其中未完成（`pending`）的旧 QQ 绑定会话数。
    pub qq_bind_sessions_pending: i64,
}

impl LegacyIdentityMigrationReport {
    fn skipped() -> Self {
        Self {
            skipped: true,
            ..Self::default()
        }
    }
}

/// legacy 身份迁移失败。
#[derive(Debug, Error)]
pub enum LegacyIdentityMigrationError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 敏感字段加密失败。
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// 旧数据格式不合法。
    #[error("legacy 身份数据无效：{0}")]
    InvalidLegacyData(String),
    /// legacy schema 只被部分移除，无法判断迁移状态。
    #[error("legacy 身份 schema 不完整：{0}")]
    InconsistentSchema(String),
    /// 映射后的数量、唯一性或归属核对失败。
    #[error("legacy 身份迁移核对失败：{0}")]
    Verification(String),
}

/// 迁移前检测到的 legacy schema 片段。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LegacySchema {
    bot_profiles_table: bool,
    qq_bind_sessions_table: bool,
    channels_bot_profile_id_column: bool,
    delivery_accounts_legacy_bot_profile_id_column: bool,
    recipients_legacy_identity_hash_column: bool,
    push_logs_bot_profile_id_column: bool,
}

impl LegacySchema {
    fn any(self) -> bool {
        self.present_count() > 0
    }

    fn complete(self) -> bool {
        self.present_count() == 6
    }

    fn present_count(self) -> usize {
        [
            self.bot_profiles_table,
            self.qq_bind_sessions_table,
            self.channels_bot_profile_id_column,
            self.delivery_accounts_legacy_bot_profile_id_column,
            self.recipients_legacy_identity_hash_column,
            self.push_logs_bot_profile_id_column,
        ]
        .into_iter()
        .filter(|present| *present)
        .count()
    }

    fn missing(self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !self.bot_profiles_table {
            missing.push("table bot_profiles");
        }
        if !self.qq_bind_sessions_table {
            missing.push("table qq_bind_sessions");
        }
        if !self.channels_bot_profile_id_column {
            missing.push("column channels.bot_profile_id");
        }
        if !self.delivery_accounts_legacy_bot_profile_id_column {
            missing.push("column delivery_accounts.legacy_bot_profile_id");
        }
        if !self.recipients_legacy_identity_hash_column {
            missing.push("column recipients.legacy_identity_hash");
        }
        if !self.push_logs_bot_profile_id_column {
            missing.push("column push_logs.bot_profile_id");
        }
        missing
    }
}

#[derive(Debug, sqlx::FromRow)]
struct LegacyBotRow {
    id: i64,
    owner_user_id: i64,
    name: String,
    qq_appid: String,
    qq_app_secret: String,
    qq_host: String,
    default_openids: Value,
    default_group_openid: Option<String>,
    enabled: bool,
    created_at: NaiveDateTime,
}

#[derive(Debug, sqlx::FromRow)]
struct LegacyChannelRow {
    id: i64,
    owner_user_id: i64,
    bot_profile_id: Option<i64>,
}

enum EnsureOutcome {
    Created,
    Existing,
}

/// 执行一次性 legacy 身份迁移。
///
/// 若当前 schema 已不存在任何 legacy 表或旧身份列，返回 `skipped = true`，使重复
/// 启动与 cleanup 后的重启保持幂等。任何不一致都会回滚事务并返回错误。
pub async fn run_legacy_identity_migration(
    pool: &MySqlPool,
    secret_key: Option<&str>,
) -> Result<LegacyIdentityMigrationReport, LegacyIdentityMigrationError> {
    let mut conn = pool.acquire().await?;
    let schema = detect_legacy_schema(&mut conn).await?;
    drop(conn);

    if !schema.any() {
        return Ok(LegacyIdentityMigrationReport::skipped());
    }
    if !schema.complete() {
        return Err(LegacyIdentityMigrationError::InconsistentSchema(format!(
            "缺少 {}",
            schema.missing().join("、")
        )));
    }

    let now = truncated_now();
    let mut tx = pool.begin().await?;
    let mut report = LegacyIdentityMigrationReport::default();

    let bots = sqlx::query_as::<_, LegacyBotRow>(
        "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
         default_group_openid, enabled, created_at FROM bot_profiles ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;
    report.bot_profiles = bots.len() as i64;
    let bots_by_id: BTreeMap<i64, &LegacyBotRow> = bots.iter().map(|bot| (bot.id, bot)).collect();

    let mut openids_by_bot: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    let mut expected_recipient_keys: BTreeSet<(i64, String)> = BTreeSet::new();
    for bot in &bots {
        let openids = normalize_legacy_openids(&bot.default_openids)?;
        for openid in &openids {
            expected_recipient_keys.insert((bot.owner_user_id, hash_token(openid)));
        }
        openids_by_bot.insert(bot.id, openids);
    }

    let existing_accounts: Vec<(i64, i64, String, i64)> = sqlx::query_as(
        "SELECT id, owner_user_id, provider, legacy_bot_profile_id FROM delivery_accounts \
         WHERE legacy_bot_profile_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut account_by_bot: BTreeMap<i64, i64> = BTreeMap::new();
    for (account_id, owner_user_id, provider, bot_id) in existing_accounts {
        let bot = bots_by_id.get(&bot_id).ok_or_else(|| {
            LegacyIdentityMigrationError::Verification(format!(
                "投递账号 {account_id} 引用了不存在的 legacy 机器人 {bot_id}"
            ))
        })?;
        if owner_user_id != bot.owner_user_id || provider != LEGACY_PROVIDER_QQ {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "投递账号 {account_id} 与 legacy 机器人 {bot_id} 的归属或 provider 不一致"
            )));
        }
        if account_by_bot.insert(bot_id, account_id).is_some() {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "legacy 机器人 {bot_id} 存在多个投递账号映射"
            )));
        }
    }

    let existing_recipients: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT id, owner_user_id, legacy_identity_hash FROM recipients \
         WHERE legacy_identity_hash IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut recipient_by_key: BTreeMap<(i64, String), i64> = BTreeMap::new();
    for (recipient_id, owner_user_id, identity_hash) in existing_recipients {
        let key = (owner_user_id, identity_hash);
        if expected_recipient_keys.contains(&key)
            && recipient_by_key.insert(key, recipient_id).is_some()
        {
            return Err(LegacyIdentityMigrationError::Verification(
                "存在重复的 legacy 接收人身份".to_string(),
            ));
        }
    }

    for bot in &bots {
        let account_id = match account_by_bot.get(&bot.id).copied() {
            Some(account_id) => account_id,
            None => {
                let account_id = insert_delivery_account(&mut tx, bot, now).await?;
                account_by_bot.insert(bot.id, account_id);
                report.delivery_accounts_created += 1;
                account_id
            }
        };
        if ensure_qq_account(&mut tx, bot, account_id, now).await? {
            report.qq_accounts_created += 1;
        }

        for openid in &openids_by_bot[&bot.id] {
            let identity_hash = hash_token(openid);
            let key = (bot.owner_user_id, identity_hash.clone());
            let recipient_id = match recipient_by_key.get(&key).copied() {
                Some(recipient_id) => recipient_id,
                None => {
                    let recipient_id =
                        insert_recipient(&mut tx, bot.owner_user_id, &identity_hash, now).await?;
                    recipient_by_key.insert(key, recipient_id);
                    report.recipients_created += 1;
                    recipient_id
                }
            };
            if ensure_binding(
                &mut tx,
                recipient_id,
                account_id,
                openid,
                &identity_hash,
                secret_key,
                now,
            )
            .await?
            {
                report.recipient_bindings_created += 1;
            }
        }
    }

    let channels = sqlx::query_as::<_, LegacyChannelRow>(
        "SELECT id, owner_user_id, bot_profile_id FROM channels ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;
    for channel in &channels {
        let Some(bot_id) = channel.bot_profile_id else {
            continue;
        };
        let bot = bots_by_id.get(&bot_id).ok_or_else(|| {
            LegacyIdentityMigrationError::Verification(format!(
                "通道 {} 引用的 legacy 机器人 {bot_id} 不存在",
                channel.id
            ))
        })?;
        let account_id = account_by_bot.get(&bot_id).copied().ok_or_else(|| {
            LegacyIdentityMigrationError::Verification(format!(
                "通道 {} 引用的 legacy 机器人 {bot_id} 没有投递账号映射",
                channel.id
            ))
        })?;
        if channel.owner_user_id != bot.owner_user_id {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "通道 {} 的所有者与 legacy 机器人 {bot_id} 不一致",
                channel.id
            )));
        }
        if matches!(
            ensure_channel_destination(&mut tx, channel.id, account_id, now).await?,
            EnsureOutcome::Created
        ) {
            report.channel_destinations_created += 1;
        }
        for openid in &openids_by_bot[&bot_id] {
            let identity_hash = hash_token(openid);
            let recipient_id = recipient_by_key[&(bot.owner_user_id, identity_hash)];
            if ensure_recipient_target(&mut tx, channel.id, recipient_id, now).await? {
                report.recipient_targets_created += 1;
            }
        }
        if let Some(group_openid) = bot
            .default_group_openid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && ensure_group_target(&mut tx, channel.id, group_openid, now).await?
        {
            report.group_targets_created += 1;
        }
    }

    let push_logs: Vec<(i64, i64, Option<i64>)> = sqlx::query_as(
        "SELECT id, bot_profile_id, delivery_account_id FROM push_logs \
         WHERE bot_profile_id IS NOT NULL ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (log_id, bot_id, existing_account_id) in &push_logs {
        let mapped_account_id = account_by_bot.get(bot_id).copied().ok_or_else(|| {
            LegacyIdentityMigrationError::Verification(format!(
                "push_logs {log_id} 引用的 legacy 机器人 {bot_id} 没有投递账号映射"
            ))
        })?;
        match existing_account_id {
            Some(account_id) if *account_id == mapped_account_id => {}
            Some(account_id) => {
                return Err(LegacyIdentityMigrationError::Verification(format!(
                    "push_logs {log_id} 的投递账号 {account_id} 与机器人 {bot_id} 的映射账号 {mapped_account_id} 冲突"
                )));
            }
            None => {
                let result = sqlx::query(
                    "UPDATE push_logs SET delivery_account_id = ? \
                     WHERE id = ? AND delivery_account_id IS NULL",
                )
                .bind(mapped_account_id)
                .bind(log_id)
                .execute(&mut *tx)
                .await?;
                report.push_logs_linked += result.rows_affected();
            }
        }
    }
    report.push_logs_verified = push_logs.len() as i64;

    let sessions: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT status, bound_openid FROM qq_bind_sessions")
            .fetch_all(&mut *tx)
            .await?;
    let unsafe_sessions = sessions
        .iter()
        .filter(|(status, bound_openid)| {
            !matches!(status.as_str(), "pending" | "bound")
                || (status == "pending"
                    && bound_openid
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()))
        })
        .count() as i64;
    if unsafe_sessions > 0 {
        return Err(LegacyIdentityMigrationError::Verification(format!(
            "旧 QQ 绑定会话存在无法安全丢弃的状态：{unsafe_sessions} 条"
        )));
    }
    report.qq_bind_sessions_discarded = sessions.len() as i64;
    report.qq_bind_sessions_pending = sessions
        .iter()
        .filter(|(status, _)| status == "pending")
        .count() as i64;

    verify_mapping(
        &mut tx,
        &bots,
        &bots_by_id,
        &channels,
        &openids_by_bot,
        &account_by_bot,
        &recipient_by_key,
        &expected_recipient_keys,
        &mut report,
    )
    .await?;

    tx.commit().await?;
    Ok(report)
}

async fn detect_legacy_schema(conn: &mut MySqlConnection) -> Result<LegacySchema, sqlx::Error> {
    Ok(LegacySchema {
        bot_profiles_table: table_exists(conn, "bot_profiles").await?,
        qq_bind_sessions_table: table_exists(conn, "qq_bind_sessions").await?,
        channels_bot_profile_id_column: column_exists(conn, "channels", "bot_profile_id").await?,
        delivery_accounts_legacy_bot_profile_id_column: column_exists(
            conn,
            "delivery_accounts",
            "legacy_bot_profile_id",
        )
        .await?,
        recipients_legacy_identity_hash_column: column_exists(
            conn,
            "recipients",
            "legacy_identity_hash",
        )
        .await?,
        push_logs_bot_profile_id_column: column_exists(conn, "push_logs", "bot_profile_id").await?,
    })
}

async fn table_exists(conn: &mut MySqlConnection, table: &str) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name = ?",
    )
    .bind(table)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

async fn column_exists(
    conn: &mut MySqlConnection,
    table: &str,
    column: &str,
) -> Result<bool, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?",
    )
    .bind(table)
    .bind(column)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

async fn insert_delivery_account(
    conn: &mut MySqlConnection,
    bot: &LegacyBotRow,
    now: NaiveDateTime,
) -> Result<i64, LegacyIdentityMigrationError> {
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
    bot: &LegacyBotRow,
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

async fn insert_recipient(
    conn: &mut MySqlConnection,
    owner_user_id: i64,
    identity_hash: &str,
    now: NaiveDateTime,
) -> Result<i64, LegacyIdentityMigrationError> {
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
    openid: &str,
    platform_user_hash: &str,
    secret_key: Option<&str>,
    now: NaiveDateTime,
) -> Result<bool, LegacyIdentityMigrationError> {
    if let Some((binding_id, existing_recipient_id)) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT id, recipient_id FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'qq' AND platform_user_hash = ?",
    )
    .bind(delivery_account_id)
    .bind(platform_user_hash)
    .fetch_optional(&mut *conn)
    .await?
    {
        if existing_recipient_id != recipient_id {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "投递账号 {delivery_account_id} 的平台身份已绑定到其他接收人（binding {binding_id}）"
            )));
        }
        return Ok(false);
    }

    if let Some((binding_id, existing_hash)) = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, platform_user_hash FROM recipient_bindings \
         WHERE recipient_id = ? AND delivery_account_id = ? AND provider = 'qq'",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .fetch_optional(&mut *conn)
    .await?
    {
        if existing_hash != platform_user_hash {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "接收人 {recipient_id} 在投递账号 {delivery_account_id} 已有不同平台身份（binding {binding_id}）"
            )));
        }
        return Ok(false);
    }

    let platform_user_id = try_encrypt_secret(openid, secret_key)?;
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          created_at, updated_at) VALUES (?, ?, 'qq', ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(platform_user_id)
    .bind(platform_user_hash)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

async fn ensure_channel_destination(
    conn: &mut MySqlConnection,
    channel_id: i64,
    delivery_account_id: i64,
    now: NaiveDateTime,
) -> Result<EnsureOutcome, LegacyIdentityMigrationError> {
    if let Some((destination_id, existing_account_id)) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT id, delivery_account_id FROM channel_destinations \
         WHERE channel_id = ? AND provider = 'qq' ORDER BY id LIMIT 1",
    )
    .bind(channel_id)
    .fetch_optional(&mut *conn)
    .await?
    {
        if existing_account_id != delivery_account_id {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "通道 {channel_id} 的 QQ destination（#{destination_id}）指向投递账号 {existing_account_id}，与 legacy 机器人映射 {delivery_account_id} 冲突"
            )));
        }
        return Ok(EnsureOutcome::Existing);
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
    Ok(EnsureOutcome::Created)
}

async fn ensure_recipient_target(
    conn: &mut MySqlConnection,
    channel_id: i64,
    recipient_id: i64,
    now: NaiveDateTime,
) -> Result<bool, sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_targets \
         WHERE channel_id = ? AND target_kind = 'recipient' AND recipient_id = ? \
         ORDER BY id LIMIT 1",
    )
    .bind(channel_id)
    .bind(recipient_id)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(false);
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
    Ok(true)
}

async fn ensure_group_target(
    conn: &mut MySqlConnection,
    channel_id: i64,
    group_openid: &str,
    now: NaiveDateTime,
) -> Result<bool, sqlx::Error> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_targets \
         WHERE channel_id = ? AND target_kind = 'qq_group' AND qq_group_openid = ? \
         ORDER BY id LIMIT 1",
    )
    .bind(channel_id)
    .bind(group_openid)
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_some() {
        return Ok(false);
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
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn verify_mapping(
    conn: &mut MySqlConnection,
    bots: &[LegacyBotRow],
    bots_by_id: &BTreeMap<i64, &LegacyBotRow>,
    channels: &[LegacyChannelRow],
    openids_by_bot: &BTreeMap<i64, Vec<String>>,
    account_by_bot: &BTreeMap<i64, i64>,
    recipient_by_key: &BTreeMap<(i64, String), i64>,
    expected_recipient_keys: &BTreeSet<(i64, String)>,
    report: &mut LegacyIdentityMigrationReport,
) -> Result<(), LegacyIdentityMigrationError> {
    let mapped_accounts: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts \
         WHERE legacy_bot_profile_id IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("投递账号数", bots.len() as i64, mapped_accounts)?;

    let missing_qq_accounts: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts a \
         LEFT JOIN qq_accounts q ON q.delivery_account_id = a.id \
         WHERE a.legacy_bot_profile_id IS NOT NULL AND q.delivery_account_id IS NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("缺失 QQ 账号配置数", 0, missing_qq_accounts)?;

    let legacy_recipients: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients \
         WHERE legacy_identity_hash IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal(
        "legacy 接收人数",
        expected_recipient_keys.len() as i64,
        legacy_recipients,
    )?;
    report.recipients = expected_recipient_keys.len() as i64;

    let account_bindings: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT b.delivery_account_id, b.recipient_id, b.platform_user_hash \
         FROM recipient_bindings b \
         JOIN delivery_accounts a ON a.id = b.delivery_account_id \
         WHERE a.legacy_bot_profile_id IS NOT NULL AND b.provider = 'qq'",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut binding_by_account_hash: HashMap<(i64, String), i64> = HashMap::new();
    let mut binding_by_recipient_account: HashMap<(i64, i64), String> = HashMap::new();
    for (account_id, recipient_id, platform_hash) in account_bindings {
        if binding_by_account_hash
            .insert((account_id, platform_hash.clone()), recipient_id)
            .is_some()
        {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "投递账号 {account_id} 存在重复的平台身份绑定"
            )));
        }
        if binding_by_recipient_account
            .insert((recipient_id, account_id), platform_hash)
            .is_some()
        {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "接收人 {recipient_id} 在投递账号 {account_id} 存在重复绑定"
            )));
        }
    }

    let mut expected_bindings = 0_i64;
    for bot in bots {
        let account_id = account_by_bot[&bot.id];
        for openid in &openids_by_bot[&bot.id] {
            let platform_hash = hash_token(openid);
            let recipient_id = recipient_by_key[&(bot.owner_user_id, platform_hash.clone())];
            match binding_by_account_hash.get(&(account_id, platform_hash.clone())) {
                Some(&actual_recipient_id) if actual_recipient_id == recipient_id => {}
                Some(&actual_recipient_id) => {
                    return Err(LegacyIdentityMigrationError::Verification(format!(
                        "投递账号 {account_id} 的平台身份绑定到了接收人 {actual_recipient_id}，期望 {recipient_id}"
                    )));
                }
                None => {
                    return Err(LegacyIdentityMigrationError::Verification(format!(
                        "投递账号 {account_id} 缺少默认用户绑定（接收人 {recipient_id}）"
                    )));
                }
            }
            match binding_by_recipient_account.get(&(recipient_id, account_id)) {
                Some(actual_hash) if actual_hash == &platform_hash => {}
                Some(_) => {
                    return Err(LegacyIdentityMigrationError::Verification(format!(
                        "接收人 {recipient_id} 在投递账号 {account_id} 的绑定身份不一致"
                    )));
                }
                None => {
                    return Err(LegacyIdentityMigrationError::Verification(format!(
                        "接收人 {recipient_id} 在投递账号 {account_id} 缺少绑定"
                    )));
                }
            }
            expected_bindings += 1;
        }
    }
    report.recipient_bindings = expected_bindings;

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

    let destinations: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT channel_id, provider, delivery_account_id FROM channel_destinations",
    )
    .fetch_all(&mut *conn)
    .await?;
    let targets: Vec<(i64, String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT channel_id, target_kind, recipient_id, qq_group_openid FROM channel_targets",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut destination_by_key: HashMap<(i64, String), i64> = HashMap::new();
    let mut channels_with_destination = HashSet::new();
    for (channel_id, provider, account_id) in destinations {
        if destination_by_key
            .insert((channel_id, provider), account_id)
            .is_some()
        {
            return Err(LegacyIdentityMigrationError::Verification(format!(
                "通道 {channel_id} 存在重复的 provider destination"
            )));
        }
        channels_with_destination.insert(channel_id);
    }
    let mut channels_with_target = HashSet::new();
    let mut recipient_targets = HashSet::new();
    let mut group_targets = HashSet::new();
    for (channel_id, target_kind, recipient_id, group_openid) in targets {
        channels_with_target.insert(channel_id);
        if target_kind == "recipient" {
            if let Some(recipient_id) = recipient_id {
                recipient_targets.insert((channel_id, recipient_id));
            }
        } else if target_kind == "qq_group"
            && let Some(group_openid) = group_openid
        {
            group_targets.insert((channel_id, group_openid));
        }
    }

    let missing_destinations: Vec<i64> = channels
        .iter()
        .filter(|channel| !channels_with_destination.contains(&channel.id))
        .map(|channel| channel.id)
        .collect();
    if !missing_destinations.is_empty() {
        return Err(LegacyIdentityMigrationError::Verification(format!(
            "通道缺少 destination：{} 条（channel_id={missing_destinations:?}）",
            missing_destinations.len()
        )));
    }
    let missing_targets: Vec<i64> = channels
        .iter()
        .filter(|channel| !channels_with_target.contains(&channel.id))
        .map(|channel| channel.id)
        .collect();
    if !missing_targets.is_empty() {
        return Err(LegacyIdentityMigrationError::Verification(format!(
            "通道缺少 target：{} 条（channel_id={missing_targets:?}）",
            missing_targets.len()
        )));
    }

    let mismatched_destinations: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations d \
         JOIN channels c ON c.id = d.channel_id \
         JOIN delivery_accounts a ON a.id = d.delivery_account_id \
         WHERE a.owner_user_id <> c.owner_user_id OR a.provider <> d.provider",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal(
        "通道 destination 归属/类型不一致数",
        0,
        mismatched_destinations,
    )?;

    let mismatched_targets: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets t \
         JOIN channels c ON c.id = t.channel_id \
         JOIN recipients r ON r.id = t.recipient_id \
         WHERE t.recipient_id IS NOT NULL AND r.owner_user_id <> c.owner_user_id",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("通道目标归属不一致数", 0, mismatched_targets)?;

    let mut verified_destinations = 0_i64;
    let mut verified_recipient_targets = 0_i64;
    let mut verified_group_targets = 0_i64;
    for channel in channels {
        let Some(bot_id) = channel.bot_profile_id else {
            continue;
        };
        let account_id = account_by_bot[&bot_id];
        match destination_by_key.get(&(channel.id, "qq".to_string())) {
            Some(&actual_account_id) if actual_account_id == account_id => {
                verified_destinations += 1;
            }
            Some(&actual_account_id) => {
                return Err(LegacyIdentityMigrationError::Verification(format!(
                    "通道 {} 的 QQ destination 指向投递账号 {actual_account_id}，与 legacy 机器人 {bot_id} 的映射 {account_id} 不一致",
                    channel.id
                )));
            }
            None => {
                return Err(LegacyIdentityMigrationError::Verification(format!(
                    "通道 {} 缺少 QQ destination（legacy 机器人 {bot_id}）",
                    channel.id
                )));
            }
        }

        let bot = bots_by_id[&bot_id];
        for openid in &openids_by_bot[&bot_id] {
            let identity_hash = hash_token(openid);
            let recipient_id = recipient_by_key[&(bot.owner_user_id, identity_hash)];
            if !recipient_targets.contains(&(channel.id, recipient_id)) {
                return Err(LegacyIdentityMigrationError::Verification(format!(
                    "通道 {} 缺少接收人 {recipient_id} 的目标（legacy 机器人 {bot_id}）",
                    channel.id
                )));
            }
            verified_recipient_targets += 1;
        }
        if let Some(group_openid) = bot
            .default_group_openid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !group_targets.contains(&(channel.id, group_openid.to_string())) {
                return Err(LegacyIdentityMigrationError::Verification(format!(
                    "通道 {} 缺少 QQ 群目标 {group_openid}（legacy 机器人 {bot_id}）",
                    channel.id
                )));
            }
            verified_group_targets += 1;
        }
    }
    report.channel_destinations = verified_destinations;
    report.recipient_targets = verified_recipient_targets;
    report.group_targets = verified_group_targets;

    let unlinked_push_logs: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs p \
         LEFT JOIN delivery_accounts a ON a.id = p.delivery_account_id \
         WHERE p.bot_profile_id IS NOT NULL \
           AND (p.delivery_account_id IS NULL \
                OR a.legacy_bot_profile_id IS NULL \
                OR a.legacy_bot_profile_id <> p.bot_profile_id)",
    )
    .fetch_one(&mut *conn)
    .await?;
    expect_equal("push_logs 关联缺失/冲突数", 0, unlinked_push_logs)?;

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
                        "legacy 身份迁移使用了未知名称表".to_string(),
                    ));
                }
            };
        if exists.is_none() {
            return Ok(candidate);
        }
    }
    Err(sqlx::Error::Protocol(
        "legacy 身份迁移生成唯一名称超过上限".to_string(),
    ))
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn truncated_now() -> NaiveDateTime {
    Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("0 是合法纳秒")
}

fn normalize_legacy_openids(value: &Value) -> Result<Vec<String>, LegacyIdentityMigrationError> {
    let Value::Array(items) = value else {
        return Err(LegacyIdentityMigrationError::InvalidLegacyData(
            "default_openids 必须是 JSON 数组".to_string(),
        ));
    };
    let mut openids = BTreeSet::new();
    for item in items {
        let Value::String(openid) = item else {
            return Err(LegacyIdentityMigrationError::InvalidLegacyData(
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

fn expect_equal(
    label: &str,
    expected: i64,
    actual: i64,
) -> Result<(), LegacyIdentityMigrationError> {
    if expected == actual {
        Ok(())
    } else {
        Err(LegacyIdentityMigrationError::Verification(format!(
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
        assert!(matches!(
            error,
            LegacyIdentityMigrationError::InvalidLegacyData(_)
        ));
    }

    #[test]
    fn truncates_names_by_char_count() {
        assert_eq!(truncate_chars("投递账号", 2), "投递");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn schema_completeness_reports_missing_parts() {
        let empty = LegacySchema::default();
        assert!(!empty.any());
        assert!(!empty.complete());
        assert_eq!(empty.missing().len(), 6);

        let complete = LegacySchema {
            bot_profiles_table: true,
            qq_bind_sessions_table: true,
            channels_bot_profile_id_column: true,
            delivery_accounts_legacy_bot_profile_id_column: true,
            recipients_legacy_identity_hash_column: true,
            push_logs_bot_profile_id_column: true,
        };
        assert!(complete.any());
        assert!(complete.complete());
        assert!(complete.missing().is_empty());
    }
}
