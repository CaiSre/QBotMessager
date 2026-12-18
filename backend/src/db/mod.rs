//! 数据库层：行结构体与 SQL 查询。
//!
//! 落地行结构体（`models`）、内嵌建表脚本与跨服务复用的参数化查询（`queries`）。

pub mod backfill;
pub mod models;
pub mod queries;

pub use models::*;

use sha2::{Digest, Sha256};
use sqlx::migrate::{Migration, Migrator};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, MySqlPool, SqlSafeStr};
use thiserror::Error;

/// 初始迁移的版本号（`20260101000000_init.sql`）。
const INIT_MIGRATION_VERSION: i64 = 20260101000000;

/// 破坏性 cleanup 迁移的起始版本（`20261219000000_drop_legacy_identity.sql`）。
pub const CLEANUP_MIGRATION_VERSION: i64 = 20261219000000;

/// cleanup 前最后一个迁移的版本；两阶段迁移在此后运行身份迁移 adapter。
pub const PRE_CLEANUP_MIGRATION_VERSION: i64 = CLEANUP_MIGRATION_VERSION - 1;

/// 删除兼容 `push_logs` 投影表的迁移版本（`20261220000000_drop_push_logs.sql`）。
pub const DROP_PUSH_LOGS_MIGRATION_VERSION: i64 = 20261220000000;

/// 初始迁移中用户名唯一索引的 MySQL 写法：函数索引（8.0.13+）。
const MYSQL_NAME_INDEX: &str = concat!(
    "  -- 函数索引：用户名忽略大小写唯一（MySQL 8.0.13+）\n",
    "  UNIQUE KEY uq_users_name_lower ((lower(name)))",
);

/// MariaDB 不支持函数索引，等价的「生成列 + 唯一索引」写法。
const MARIADB_NAME_INDEX: &str = concat!(
    "  -- 生成列：用户名忽略大小写唯一（MySQL 8.0 与 MariaDB 均支持）\n",
    "  name_lower VARCHAR(128) GENERATED ALWAYS AS (lower(name)) STORED,\n",
    "  UNIQUE KEY uq_users_name_lower (name_lower)",
);

/// 内嵌的建表脚本（schema 初始化）。
///
/// 记录表使用独立的 `_qbot_migrations`：`PushQueue::connect` 会执行 apalis 自带的
/// 建表脚本并记录在默认的 `_sqlx_migrations`。两者共用同一张记录表时，后运行的
/// 一方会把对方的版本视为「已应用但不在当前集合」，启动直接失败。
///
/// MariaDB 不支持 MySQL 8 的函数索引，`is_mariadb` 为真时把初始迁移里的
/// 用户名唯一索引改写成等价的生成列 + 唯一索引。改写只发生在应用迁移之前，
/// MySQL 仍使用原 SQL：两种方言各自记录自己的校验和，已有 MySQL 部署升级时
/// 不会因 SQL 变更触发 `VersionMismatch`。
pub fn migrator(is_mariadb: bool) -> Migrator {
    let mut migrator = sqlx::migrate!();
    migrator.dangerous_set_table_name("_qbot_migrations");
    if is_mariadb {
        rewrite_init_migration_for_mariadb(&mut migrator);
    }
    migrator
}

/// 把初始迁移里的用户名唯一索引改写成 MariaDB 支持的生成列写法。
///
/// 改写以版本号定位初始迁移，因此未命中意味着迁移被改名或改版本号，改写会被
/// 静默跳过，MariaDB 只会在执行迁移时报 1064。这里用 `assert!`（而非
/// `debug_assert!`）显式中止，保证 release 构建同样在启动阶段给出明确原因。
fn rewrite_init_migration_for_mariadb(migrator: &mut Migrator) {
    let mut matched = false;
    for migration in migrator.migrations.to_mut() {
        if migration.version != INIT_MIGRATION_VERSION {
            continue;
        }
        matched = true;
        let sql = migration
            .sql
            .as_str()
            .replace(MYSQL_NAME_INDEX, MARIADB_NAME_INDEX);
        // 命中与否决定 MariaDB 能否建表：文本漂移（例如换行符被改）时立即中止，
        // 而不是让启动停在 MariaDB 的 1064 语法错误上。
        assert_ne!(
            sql.as_str(),
            migration.sql.as_str(),
            "初始迁移中的用户名唯一索引写法已变更，MariaDB 改写未命中"
        );
        *migration = Migration::new(
            migration.version,
            migration.description.clone(),
            migration.migration_type,
            AssertSqlSafe(sql).into_sql_str(),
            migration.no_tx,
        );
    }
    assert!(
        matched,
        "初始迁移（版本 {}）未找到，MariaDB 改写未执行",
        INIT_MIGRATION_VERSION
    );
}

/// 跨实例迁移互斥锁的最长等待时间（秒）。
const MIGRATION_LOCK_TIMEOUT_SECS: u64 = 600;

/// 跨实例迁移互斥锁：按当前库隔离，避免同服务器不同库互相阻塞。
const MIGRATION_LOCK_ACQUIRE_SQL: &str = "SELECT GET_LOCK(?, ?)";
const MIGRATION_LOCK_RELEASE_SQL: &str = "SELECT RELEASE_LOCK(?)";

/// 计算当前库使用的迁移锁名称。
///
/// 锁名在应用侧哈希，不依赖数据库内置哈希函数（部分版本无 `MD5`），
/// 截断到 32 位十六进制并控制在 MySQL `GET_LOCK` 的 64 字符上限内。
pub fn migration_lock_name(database: &str) -> String {
    let digest = crate::crypto::hex_lower(&Sha256::digest(database.as_bytes()));
    format!("qbotmessager:migrate:{}", &digest[..32])
}

/// 数据库迁移失败。
#[derive(Debug, Error)]
pub enum MigrationError {
    /// 数据库连接或 SQL 执行失败。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// sqlx 迁移器校验或应用失败。
    #[error(transparent)]
    Migrator(#[from] sqlx::migrate::MigrateError),
    /// 一次性 legacy 身份迁移失败。
    #[error(transparent)]
    Identity(#[from] backfill::LegacyIdentityMigrationError),
    /// 等待其他实例释放迁移锁超时。
    #[error("等待数据库迁移锁超时（{0} 秒），可能有其他实例正在执行迁移")]
    LockTimeout(u64),
    /// 数据库未返回迁移锁结果。
    #[error("获取数据库迁移锁失败")]
    LockFailed,
}

/// 按服务端方言执行全部迁移。
///
/// MySQL 与 MariaDB 的差异只有初始迁移里的那一处索引定义，`SELECT VERSION()`
/// 的返回里带 `MariaDB` 即可判定；连接失败按迁移失败向上返回。
///
/// 迁移分为三段并共用 `_qbot_migrations`：
/// 1. 应用 cleanup 边界前的历史迁移（旧表与投递聚合并存）；
/// 2. 执行一次性的 legacy 身份迁移 adapter 并核对映射；
/// 3. 仅在校验通过后应用 cleanup 边界及其后的迁移，删除旧表、旧列、旧完成标记
///    与已退役的兼容 `push_logs` 表。
///
/// 整个三段流程由 MySQL/MariaDB 会话级命名锁（`GET_LOCK`）串行化，锁持有在
/// 池外的独立连接上（单次最多等待 600 秒，超时中止启动）：多实例同时启动时后到者等待先到者完成全部迁移，避免
/// pre-cleanup 与 cleanup 之间出现并发写映射或 DDL 交叉窗口。锁随连接关闭自动
/// 释放；显式 `RELEASE_LOCK` 失败也由关闭连接兜底。
pub async fn run_migrations(pool: &MySqlPool) -> Result<(), MigrationError> {
    run_migrations_with_secret(pool, None).await
}

/// 携带 Fernet 密钥执行全部迁移。
///
/// legacy 默认 openid 必须在应用侧加密后才能写入 `recipient_bindings`，因此生产
/// 启动入口应传入 `APP_SECRET_KEY`；未传密钥时仅适用于空库或测试环境。
pub async fn run_migrations_with_secret(
    pool: &MySqlPool,
    secret_key: Option<&str>,
) -> Result<(), MigrationError> {
    // 锁连接独立于连接池，避免 max_connections=1 的测试池在迁移期间自锁。
    let mut lock_conn = pool.connect_options().connect().await?;
    let database: String = sqlx::query_scalar("SELECT COALESCE(DATABASE(), '')")
        .fetch_one(&mut lock_conn)
        .await?;
    let lock_name = migration_lock_name(&database);
    let acquired: Option<i64> = sqlx::query_scalar(MIGRATION_LOCK_ACQUIRE_SQL)
        .bind(&lock_name)
        .bind(MIGRATION_LOCK_TIMEOUT_SECS as i64)
        .fetch_one(&mut lock_conn)
        .await?;
    match acquired {
        Some(1) => {}
        Some(_) => return Err(MigrationError::LockTimeout(MIGRATION_LOCK_TIMEOUT_SECS)),
        None => return Err(MigrationError::LockFailed),
    }

    let result = run_migrations_locked(pool, secret_key).await;

    match sqlx::query_scalar::<_, Option<i64>>(MIGRATION_LOCK_RELEASE_SQL)
        .bind(&lock_name)
        .fetch_one(&mut lock_conn)
        .await
    {
        Ok(Some(1)) => {}
        Ok(other) => tracing::warn!(released = ?other, "释放数据库迁移锁返回非预期结果"),
        Err(error) => tracing::warn!(%error, "释放数据库迁移锁失败，将在关闭连接时兜底释放"),
    }
    if let Err(error) = lock_conn.close().await {
        tracing::warn!(%error, "关闭数据库迁移锁连接失败");
    }
    result
}

async fn run_migrations_locked(
    pool: &MySqlPool,
    secret_key: Option<&str>,
) -> Result<(), MigrationError> {
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(pool)
        .await?;
    let is_mariadb = version.contains("MariaDB");
    tracing::info!(version = %version, is_mariadb, "执行数据库迁移");

    let migrator = migrator(is_mariadb);
    migrator.run_to(PRE_CLEANUP_MIGRATION_VERSION, pool).await?;

    let report = backfill::run_legacy_identity_migration(pool, secret_key).await?;
    if report.skipped {
        tracing::debug!("未发现 legacy 身份 schema，跳过一次性迁移");
    } else {
        tracing::info!(
            bot_profiles = report.bot_profiles,
            delivery_accounts_created = report.delivery_accounts_created,
            qq_accounts_created = report.qq_accounts_created,
            recipients = report.recipients,
            recipients_created = report.recipients_created,
            recipient_bindings = report.recipient_bindings,
            recipient_bindings_created = report.recipient_bindings_created,
            channel_destinations = report.channel_destinations,
            channel_destinations_created = report.channel_destinations_created,
            recipient_targets = report.recipient_targets,
            recipient_targets_created = report.recipient_targets_created,
            group_targets = report.group_targets,
            group_targets_created = report.group_targets_created,
            qq_bind_sessions_discarded = report.qq_bind_sessions_discarded,
            "legacy 投递身份迁移已核对"
        );
    }

    migrator.run(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_sql(is_mariadb: bool) -> String {
        let migrator = migrator(is_mariadb);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == INIT_MIGRATION_VERSION)
            .expect("初始迁移应存在");
        migration.sql.as_str().to_owned()
    }

    #[test]
    fn mysql_keeps_functional_index() {
        let sql = init_sql(false);
        assert!(sql.contains(MYSQL_NAME_INDEX));
        assert!(!sql.contains("GENERATED ALWAYS AS"));
    }

    #[test]
    fn mariadb_uses_generated_column() {
        let sql = init_sql(true);
        assert!(sql.contains(MARIADB_NAME_INDEX));
        assert!(!sql.contains("((lower(name)))"));
    }

    #[test]
    fn dialects_get_distinct_checksums() {
        let checksum = |is_mariadb: bool| {
            migrator(is_mariadb)
                .migrations
                .iter()
                .find(|migration| migration.version == INIT_MIGRATION_VERSION)
                .expect("初始迁移应存在")
                .checksum
                .clone()
        };
        assert_ne!(checksum(false), checksum(true));
    }

    #[test]
    fn wechat_delivery_contract_migration_is_embedded() {
        let migrator = migrator(false);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == 20261218000000)
            .expect("微信投递契约迁移应存在");
        let sql = migration.sql.as_str();
        for field in [
            "keepalive_enabled",
            "context_recovery_pending",
            "cancel_reason",
            "lease_until",
            "attempts",
        ] {
            assert!(sql.contains(field), "微信投递契约迁移缺少字段 {field}");
        }
    }

    #[test]
    fn embedded_migrations_are_complete_and_ordered() {
        for is_mariadb in [false, true] {
            let migrator = migrator(is_mariadb);
            let migrations = &migrator.migrations;
            assert!(!migrations.is_empty(), "迁移集合不应为空");
            assert!(
                migrations.iter().all(|migration| migration.version > 0),
                "迁移版本号必须为正数"
            );
            assert!(
                migrations
                    .windows(2)
                    .all(|pair| pair[0].version < pair[1].version),
                "迁移集合必须按版本严格递增且无重复"
            );
            assert_eq!(migrator.table_name.as_ref(), "_qbot_migrations");

            let boundary = migrations
                .iter()
                .find(|migration| migration.version == CLEANUP_MIGRATION_VERSION)
                .expect("cleanup 迁移应嵌入");
            let pre_cleanup: Vec<_> = migrations
                .iter()
                .filter(|migration| migration.version < CLEANUP_MIGRATION_VERSION)
                .collect();
            let post_cleanup: Vec<_> = migrations
                .iter()
                .filter(|migration| migration.version >= CLEANUP_MIGRATION_VERSION)
                .collect();
            assert!(!pre_cleanup.is_empty(), "cleanup 前迁移不能为空");
            assert_eq!(post_cleanup[0].version, boundary.version);
            assert!(
                pre_cleanup
                    .iter()
                    .all(|migration| migration.version <= PRE_CLEANUP_MIGRATION_VERSION),
                "cleanup 前迁移必须落在边界之前"
            );
            assert!(
                pre_cleanup
                    .iter()
                    .any(|migration| migration.version == 20261218000000),
                "最新历史迁移应保持在 cleanup 之前"
            );
        }
    }

    #[test]
    fn cleanup_migration_drops_legacy_identity_schema() {
        let migrator = migrator(false);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == CLEANUP_MIGRATION_VERSION)
            .expect("cleanup 迁移应存在");
        let sql = migration.sql.as_str();
        for fragment in [
            "fk_push_logs_bot_profile_id_bot_profiles",
            "fk_channels_bot_profile_id_bot_profiles",
            "ix_channels_bot_profile_id",
            "fk_delivery_accounts_legacy_bot_profile_id_bot_profiles",
            "uq_delivery_accounts_legacy_bot",
            "legacy_bot_profile_id",
            "uq_recipients_owner_legacy_identity",
            "legacy_identity_hash",
            "DROP TABLE IF EXISTS qq_bind_sessions",
            "DROP TABLE IF EXISTS bot_profiles",
            "DELETE FROM system_settings WHERE `key` = 'delivery_legacy_backfill_v1'",
        ] {
            assert!(
                sql.contains(fragment),
                "cleanup 迁移缺少预期语句片段 {fragment}"
            );
        }
    }

    #[test]
    fn deprecated_keepalive_column_migration_is_embedded() {
        let migrator = migrator(false);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == 20261223000000)
            .expect("废弃保活字段迁移应嵌入");
        let sql = migration.sql.as_str();
        assert!(
            sql.contains("MODIFY COLUMN keepalive_interval_seconds")
                && sql.contains("COMMENT '已废弃"),
            "废弃保活字段迁移应保留列并标注废弃"
        );
    }

    #[test]
    fn fallback_snapshot_migration_is_embedded() {
        let migrator = migrator(false);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == 20261221000000)
            .expect("备用快照迁移应嵌入");
        let sql = migration.sql.as_str();
        assert!(
            sql.contains("ADD COLUMN fallback_snapshot JSON NULL"),
            "备用快照迁移缺少列定义"
        );
    }

    #[test]
    fn drop_push_logs_migration_is_embedded() {
        let migrator = migrator(false);
        let migration = migrator
            .migrations
            .iter()
            .find(|migration| migration.version == DROP_PUSH_LOGS_MIGRATION_VERSION)
            .expect("drop push_logs 迁移应嵌入");
        assert!(migration.version > CLEANUP_MIGRATION_VERSION);
        assert!(
            migration
                .sql
                .as_str()
                .contains("DROP TABLE IF EXISTS push_logs;"),
            "drop push_logs 迁移缺少删表语句"
        );
    }

    /// 迁移集合里没有目标初始迁移时，MariaDB 改写必须显式中止；否则改写被静默
    /// 跳过，只会在执行迁移时暴露为 1064。
    #[test]
    #[should_panic(expected = "未找到，MariaDB 改写未执行")]
    fn mariadb_aborts_when_init_migration_missing() {
        let mut migrator = Migrator::with_migrations(vec![Migration::new(
            INIT_MIGRATION_VERSION + 1,
            "not_init".into(),
            sqlx::migrate::MigrationType::Simple,
            AssertSqlSafe("SELECT 1").into_sql_str(),
            false,
        )]);
        rewrite_init_migration_for_mariadb(&mut migrator);
    }
}
