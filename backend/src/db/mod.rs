//! 数据库层：行结构体与 SQL 查询。
//!
//! 落地行结构体（`models`）、内嵌建表脚本与跨服务复用的参数化查询（`queries`）。

pub mod backfill;
pub mod models;
pub mod queries;

pub use models::*;

use sqlx::migrate::{Migration, Migrator};
use sqlx::{AssertSqlSafe, MySqlPool, SqlSafeStr};

/// 初始迁移的版本号（`20260101000000_init.sql`）。
const INIT_MIGRATION_VERSION: i64 = 20260101000000;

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

/// 按服务端方言执行全部迁移。
///
/// MySQL 与 MariaDB 的差异只有初始迁移里的那一处索引定义，`SELECT VERSION()`
/// 的返回里带 `MariaDB` 即可判定；连接失败按迁移失败向上返回。
pub async fn run_migrations(pool: &MySqlPool) -> Result<(), sqlx::Error> {
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(pool)
        .await?;
    let is_mariadb = version.contains("MariaDB");
    tracing::info!(version = %version, is_mariadb, "执行数据库迁移");
    migrator(is_mariadb).run(pool).await?;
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
