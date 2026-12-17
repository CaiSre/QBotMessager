use std::collections::HashMap;

use super::{
    AdminAuditLog, Executor, FromRow, MySql, NaiveDateTime, QueryBuilder, Row, Value, like_contains,
};

/// 一条审计记录的插入参数。
#[derive(Debug, Clone)]
pub struct NewAuditLog<'a> {
    /// 操作者。
    pub actor_user_id: Option<i64>,
    /// 动作。
    pub action: &'a str,
    /// 目标类型。
    pub target_type: Option<&'a str>,
    /// 目标 ID。
    pub target_id: Option<&'a str>,
    /// 详情（JSON）。
    pub detail: Option<&'a Value>,
    /// 客户端 IP。
    pub ip: Option<&'a str>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 查询过滤条件；所有字段均为可选。
#[derive(Debug, Clone, Default)]
pub struct AuditFilter<'a> {
    /// 动作精确匹配。
    pub action: Option<&'a str>,
    /// 操作者。
    pub actor_user_id: Option<i64>,
    /// 目标类型精确匹配。
    pub target_type: Option<&'a str>,
    /// 目标 ID 精确匹配。
    pub target_id: Option<&'a str>,
    /// 关键词（动作 / 目标 / IP 的模糊匹配）。
    pub keyword: Option<&'a str>,
    /// 起始时间（含）。
    pub since: Option<NaiveDateTime>,
    /// 结束时间（不含）。
    pub until: Option<NaiveDateTime>,
}

/// 插入审计记录。
pub async fn insert<'e, E>(executor: E, entry: &NewAuditLog<'_>) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO admin_audit_logs (actor_user_id, action, target_type, target_id, detail, \
         ip, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(entry.actor_user_id)
    .bind(entry.action)
    .bind(entry.target_type)
    .bind(entry.target_id)
    .bind(entry.detail)
    .bind(entry.ip)
    .bind(entry.created_at)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 追加过滤条件（固定 SQL 片段 + 绑定参数）。
fn push_filters(qb: &mut QueryBuilder<MySql>, filter: &AuditFilter<'_>) {
    qb.push(" WHERE 1 = 1");
    if let Some(action) = filter.action {
        qb.push(" AND l.action = ").push_bind(action);
    }
    if let Some(actor_user_id) = filter.actor_user_id {
        qb.push(" AND l.actor_user_id = ").push_bind(actor_user_id);
    }
    if let Some(target_type) = filter.target_type {
        qb.push(" AND l.target_type = ").push_bind(target_type);
    }
    if let Some(target_id) = filter.target_id {
        qb.push(" AND l.target_id = ").push_bind(target_id);
    }
    if let Some(keyword) = filter.keyword {
        let pattern = like_contains(keyword);
        qb.push(" AND (l.action LIKE ")
            .push_bind(pattern.clone())
            .push(" OR l.target_type LIKE ")
            .push_bind(pattern.clone())
            .push(" OR l.target_id LIKE ")
            .push_bind(pattern.clone())
            .push(" OR l.ip LIKE ")
            .push_bind(pattern)
            .push(")");
    }
    if let Some(since) = filter.since {
        qb.push(" AND l.created_at >= ").push_bind(since);
    }
    if let Some(until) = filter.until {
        qb.push(" AND l.created_at < ").push_bind(until);
    }
}

/// 统计满足条件的记录数。
pub async fn count<'e, E>(executor: E, filter: &AuditFilter<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb =
        QueryBuilder::<MySql>::new("SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs l");
    push_filters(&mut qb, filter);
    qb.build_query_scalar::<i64>().fetch_one(executor).await
}

/// 分页查询审计记录与操作者用户名（按 id 倒序）。
///
/// 操作者为系统时用户名为 `None`；用户名为空的账号回退到邮箱。
pub async fn list<'e, E>(
    executor: E,
    filter: &AuditFilter<'_>,
    limit: i64,
    offset: i64,
) -> Result<Vec<(AdminAuditLog, Option<String>)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT l.id, l.actor_user_id, l.action, l.target_type, l.target_id, l.detail, l.ip, \
         l.created_at, COALESCE(NULLIF(u.name, ''), u.email) AS actor_name \
         FROM admin_audit_logs l LEFT JOIN users u ON u.id = l.actor_user_id",
    );
    push_filters(&mut qb, filter);
    qb.push(" ORDER BY l.id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let log = AdminAuditLog::from_row(&row)?;
        let actor_name: Option<String> = row.try_get("actor_name")?;
        result.push((log, actor_name));
    }
    Ok(result)
}

/// 批量取用户显示名（用户名为空时回退邮箱），供目标描述使用。
pub async fn user_names<'e, E>(
    executor: E,
    ids: &[i64],
) -> Result<HashMap<i64, String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT id, COALESCE(NULLIF(name, ''), email) AS label FROM users WHERE id IN (",
    );
    let mut separated = qb.separated(", ");
    for id in ids {
        separated.push_bind(id);
    }
    qb.push(")");
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = HashMap::with_capacity(rows.len());
    for row in rows {
        result.insert(row.try_get("id")?, row.try_get("label")?);
    }
    Ok(result)
}

/// 批量取通道的接入平台。
pub async fn channel_refs<'e, E>(
    executor: E,
    ids: &[i64],
) -> Result<HashMap<i64, String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut qb = QueryBuilder::<MySql>::new("SELECT id, hook_type FROM channels WHERE id IN (");
    let mut separated = qb.separated(", ");
    for id in ids {
        separated.push_bind(id);
    }
    qb.push(")");
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = HashMap::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row.try_get("id")?;
        let hook_type: String = row.try_get("hook_type")?;
        result.insert(id, hook_type);
    }
    Ok(result)
}

/// 批量取自定义插件名称（按 slug）。
pub async fn custom_plugin_names<'e, E>(
    executor: E,
    slugs: &[&str],
) -> Result<HashMap<String, String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if slugs.is_empty() {
        return Ok(HashMap::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT slug, name AS label FROM custom_plugins WHERE slug IN (",
    );
    let mut separated = qb.separated(", ");
    for slug in slugs {
        separated.push_bind(slug);
    }
    qb.push(")");
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = HashMap::with_capacity(rows.len());
    for row in rows {
        result.insert(row.try_get("slug")?, row.try_get("label")?);
    }
    Ok(result)
}

/// 批量取 OAuth 提供方展示名（按 key）。
pub async fn oauth_provider_names<'e, E>(
    executor: E,
    keys: &[&str],
) -> Result<HashMap<String, String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT `key`, display_name AS label FROM oauth_providers WHERE `key` IN (",
    );
    let mut separated = qb.separated(", ");
    for key in keys {
        separated.push_bind(key);
    }
    qb.push(")");
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = HashMap::with_capacity(rows.len());
    for row in rows {
        result.insert(row.try_get("key")?, row.try_get("label")?);
    }
    Ok(result)
}
