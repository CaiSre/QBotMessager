use std::collections::HashMap;

use super::{Executor, MySql, NaiveDateTime, PluginRow};

/// 按 ID 查询安装状态。
pub async fn find<'e, E>(executor: E, id: &str) -> Result<Option<PluginRow>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, PluginRow>(
        "SELECT id, source, enabled, installed_at, updated_at FROM plugins WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 全部安装记录。
pub async fn list<'e, E>(executor: E) -> Result<Vec<PluginRow>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, PluginRow>(
        "SELECT id, source, enabled, installed_at, updated_at FROM plugins ORDER BY id",
    )
    .fetch_all(executor)
    .await
}

/// 安装内置插件；已存在时不覆盖启停状态。返回新增行数。
pub async fn insert_if_missing<'e, E>(
    executor: E,
    id: &str,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT IGNORE INTO plugins (id, source, enabled, installed_at, updated_at) \
         VALUES (?, 'builtin', ?, ?, ?)",
    )
    .bind(id)
    .bind(enabled)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 插件是否已安装且启用。
pub async fn is_enabled<'e, E>(executor: E, id: &str) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let enabled: Option<bool> = sqlx::query_scalar("SELECT enabled FROM plugins WHERE id = ?")
        .bind(id)
        .fetch_optional(executor)
        .await?;
    Ok(enabled.unwrap_or(false))
}

/// 启停插件；返回是否命中安装记录。
pub async fn set_enabled<'e, E>(
    executor: E,
    id: &str,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("UPDATE plugins SET enabled = ?, updated_at = ? WHERE id = ?")
        .bind(enabled)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 每个钩子类型的通道数量。
pub async fn channel_counts<'e, E>(executor: E) -> Result<HashMap<String, i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT hook_type, COUNT(*) FROM channels GROUP BY hook_type")
            .fetch_all(executor)
            .await?;
    Ok(rows.into_iter().collect())
}

/// 指定用户拥有的通道数；用于普通用户的插件列表，避免泄露全站统计。
pub async fn channel_counts_for_owner<'e, E>(
    executor: E,
    owner_user_id: i64,
) -> Result<HashMap<String, i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT hook_type, COUNT(*) FROM channels \
         WHERE owner_user_id = ? GROUP BY hook_type",
    )
    .bind(owner_user_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().collect())
}

/// 安装自定义插件；`source` 固定为 `custom`，已存在时不覆盖启停状态。
pub async fn insert_custom_if_missing<'e, E>(
    executor: E,
    id: &str,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT IGNORE INTO plugins (id, source, enabled, installed_at, updated_at) \
         VALUES (?, 'custom', ?, ?, ?)",
    )
    .bind(id)
    .bind(enabled)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 删除安装记录。
pub async fn delete<'e, E>(executor: E, id: &str) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM plugins WHERE id = ?")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}
