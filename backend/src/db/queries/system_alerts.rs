use super::{Executor, MySql, NaiveDateTime, SystemAlert, Value};

/// 新建 firing 告警。
#[derive(Debug, Clone)]
pub struct NewSystemAlert<'a> {
    /// `P0` / `P1` / `P2`。
    pub severity: &'a str,
    /// 告警类型。
    pub alert_type: &'a str,
    /// 去重键。
    pub dedupe_key: &'a str,
    /// 标题。
    pub title: &'a str,
    /// 正文。
    pub body: &'a str,
    /// 结构化上下文。
    pub detail: Option<&'a Value>,
}

/// 写入或刷新 firing 告警；已恢复后再次触发时开启新一次事件。
pub async fn upsert_firing<'e, E>(
    executor: E,
    alert: &NewSystemAlert<'_>,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "INSERT INTO system_alerts \
         (severity, alert_type, dedupe_key, status, title, body, detail, first_seen_at, \
          last_seen_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'firing', ?, ?, ?, ?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE \
           first_seen_at = IF(status = 'resolved', VALUES(first_seen_at), first_seen_at), \
           status = 'firing', severity = VALUES(severity), \
           alert_type = VALUES(alert_type), title = VALUES(title), body = VALUES(body), \
           detail = VALUES(detail), last_seen_at = VALUES(last_seen_at), \
           resolved_at = NULL, updated_at = VALUES(updated_at)",
    )
    .bind(alert.severity)
    .bind(alert.alert_type)
    .bind(alert.dedupe_key)
    .bind(alert.title)
    .bind(alert.body)
    .bind(alert.detail)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(())
}

/// 解除一条 firing 告警；不存在或已解除时返回 0。
pub async fn resolve<'e, E>(
    executor: E,
    dedupe_key: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE system_alerts SET status = 'resolved', resolved_at = ?, updated_at = ? \
         WHERE dedupe_key = ? AND status = 'firing'",
    )
    .bind(now)
    .bind(now)
    .bind(dedupe_key)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 按去重键查询。
pub async fn find_by_dedupe_key<'e, E>(
    executor: E,
    dedupe_key: &str,
) -> Result<Option<SystemAlert>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, SystemAlert>(
        "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
         first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
         FROM system_alerts WHERE dedupe_key = ?",
    )
    .bind(dedupe_key)
    .fetch_optional(executor)
    .await
}

/// 最近告警。
pub async fn list_recent<'e, E>(executor: E, limit: i64) -> Result<Vec<SystemAlert>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, SystemAlert>(
        "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
         first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
         FROM system_alerts ORDER BY id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 锁定一条告警，供状态转换串行化。
pub async fn find_by_dedupe_key_for_update<'e, E>(
    executor: E,
    dedupe_key: &str,
) -> Result<Option<SystemAlert>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, SystemAlert>(
        "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
         first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
         FROM system_alerts WHERE dedupe_key = ? FOR UPDATE",
    )
    .bind(dedupe_key)
    .fetch_optional(executor)
    .await
}

/// 插入新的 firing 告警。
pub async fn insert_firing<'e, E>(
    executor: E,
    alert: &NewSystemAlert<'_>,
    now: NaiveDateTime,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO system_alerts \
         (severity, alert_type, dedupe_key, status, title, body, detail, first_seen_at, \
          last_seen_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'firing', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(alert.severity)
    .bind(alert.alert_type)
    .bind(alert.dedupe_key)
    .bind(alert.title)
    .bind(alert.body)
    .bind(alert.detail)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 刷新仍在 firing 的告警，不改变首次发生时间与通知时间。
pub async fn touch_firing<'e, E>(
    executor: E,
    id: i64,
    title: &str,
    body: &str,
    detail: Option<&Value>,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "UPDATE system_alerts \
         SET status = 'firing', title = ?, body = ?, detail = ?, last_seen_at = ?, \
             resolved_at = NULL, updated_at = ? \
         WHERE id = ?",
    )
    .bind(title)
    .bind(body)
    .bind(detail)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(())
}

/// 已恢复的同一告警再次触发时开启新一次事件。
pub async fn reopen_firing<'e, E>(
    executor: E,
    id: i64,
    title: &str,
    body: &str,
    detail: Option<&Value>,
    now: NaiveDateTime,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "UPDATE system_alerts \
         SET status = 'firing', title = ?, body = ?, detail = ?, first_seen_at = ?, \
             last_seen_at = ?, resolved_at = NULL, last_notified_at = NULL, updated_at = ? \
         WHERE id = ?",
    )
    .bind(title)
    .bind(body)
    .bind(detail)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(())
}

/// 标记告警恢复。
pub async fn mark_resolved<'e, E>(
    executor: E,
    id: i64,
    resolved_at: NaiveDateTime,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "UPDATE system_alerts \
         SET status = 'resolved', resolved_at = ?, updated_at = ? \
         WHERE id = ? AND status = 'firing'",
    )
    .bind(resolved_at)
    .bind(resolved_at)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(())
}

/// 记录一次邮件通知尝试，供 P1 冷却与 P0 去重。
pub async fn mark_notified<'e, E>(
    executor: E,
    id: i64,
    notified_at: NaiveDateTime,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query("UPDATE system_alerts SET last_notified_at = ? WHERE id = ?")
        .bind(notified_at)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(())
}

/// 当前仍在 firing 的告警，供指标恢复时自动解除。
pub async fn list_firing<'e, E>(executor: E) -> Result<Vec<SystemAlert>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, SystemAlert>(
        "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
         first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
         FROM system_alerts WHERE status = 'firing' ORDER BY id",
    )
    .fetch_all(executor)
    .await
}
