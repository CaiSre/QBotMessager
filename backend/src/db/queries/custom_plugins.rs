use super::{
    CustomPluginRow, Executor, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime, QueryBuilder, Value,
    warn_if_list_truncated,
};

/// 新自定义插件的插入参数。
#[derive(Debug, Clone)]
pub struct NewCustomPlugin<'a> {
    /// URL 片段。
    pub slug: &'a str,
    /// 展示名称。
    pub name: &'a str,
    /// 说明。
    pub description: &'a str,
    /// 是否启用。
    pub enabled: bool,
    /// 覆盖全局请求体上限。
    pub body_limit: Option<i32>,
    /// 投递 ID 请求头数组。
    pub delivery_headers: &'a Value,
    /// 字段映射。
    pub message_rules: &'a Value,
    /// 创建者。
    pub created_by: i64,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 自定义插件更新参数；`None` 表示保持原值。
#[derive(Debug, Clone)]
pub struct CustomPluginPatch<'a> {
    /// 展示名称。
    pub name: Option<&'a str>,
    /// 说明。
    pub description: Option<&'a str>,
    /// 是否启用。
    pub enabled: Option<bool>,
    /// 请求体上限；`Some(None)` 表示清除覆盖。
    pub body_limit: Option<Option<i32>>,
    /// 投递 ID 请求头数组。
    pub delivery_headers: Option<&'a Value>,
    /// 字段映射。
    pub message_rules: Option<&'a Value>,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 全部自定义插件，受无分页列表硬上限约束。
pub async fn list<'e, E>(executor: E) -> Result<Vec<CustomPluginRow>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, CustomPluginRow>(
        "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
         message_rules, created_by, created_at, updated_at FROM custom_plugins \
         ORDER BY id LIMIT ?",
    )
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("custom_plugins", &rows);
    Ok(rows)
}

/// 启用中的自定义插件（注册表热加载用），受无分页列表硬上限约束。
pub async fn list_enabled<'e, E>(executor: E) -> Result<Vec<CustomPluginRow>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, CustomPluginRow>(
        "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
         message_rules, created_by, created_at, updated_at FROM custom_plugins \
         WHERE enabled = TRUE ORDER BY id LIMIT ?",
    )
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("custom_plugins_enabled", &rows);
    Ok(rows)
}

/// 按 slug 查询。
pub async fn find_by_slug<'e, E>(
    executor: E,
    slug: &str,
) -> Result<Option<CustomPluginRow>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, CustomPluginRow>(
        "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
         message_rules, created_by, created_at, updated_at FROM custom_plugins WHERE slug = ?",
    )
    .bind(slug)
    .fetch_optional(executor)
    .await
}

/// 插入自定义插件，返回自增主键。
pub async fn insert<'e, E>(executor: E, plugin: &NewCustomPlugin<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO custom_plugins (slug, name, description, enabled, body_limit, \
         delivery_headers, message_rules, created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(plugin.slug)
    .bind(plugin.name)
    .bind(plugin.description)
    .bind(plugin.enabled)
    .bind(plugin.body_limit)
    .bind(plugin.delivery_headers)
    .bind(plugin.message_rules)
    .bind(plugin.created_by)
    .bind(plugin.created_at)
    .bind(plugin.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 按 slug 更新；返回受影响行数。
pub async fn update<'e, E>(
    executor: E,
    slug: &str,
    patch: &CustomPluginPatch<'_>,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut query = QueryBuilder::<MySql>::new("UPDATE custom_plugins SET ");
    query.push("updated_at = ").push_bind(patch.updated_at);
    if let Some(value) = patch.name {
        query.push(", name = ").push_bind(value);
    }
    if let Some(value) = patch.description {
        query.push(", description = ").push_bind(value);
    }
    if let Some(value) = patch.enabled {
        query.push(", enabled = ").push_bind(value);
    }
    if let Some(value) = patch.body_limit {
        query.push(", body_limit = ").push_bind(value);
    }
    if let Some(value) = patch.delivery_headers {
        query.push(", delivery_headers = ").push_bind(value);
    }
    if let Some(value) = patch.message_rules {
        query.push(", message_rules = ").push_bind(value);
    }
    query.push(" WHERE slug = ").push_bind(slug);
    let result = query.build().execute(executor).await?;
    Ok(result.rows_affected())
}

/// 按 slug 删除；返回受影响行数。
pub async fn delete<'e, E>(executor: E, slug: &str) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM custom_plugins WHERE slug = ?")
        .bind(slug)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}
