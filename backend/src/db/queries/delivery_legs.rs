use super::{DeliveryLeg, Executor, FromRow, MySql, NaiveDateTime, Row};

/// 新 leg。
#[derive(Debug, Clone)]
pub struct NewDeliveryLeg<'a> {
    /// delivery。
    pub delivery_id: i64,
    /// 所有者。
    pub owner_user_id: i64,
    /// provider。
    pub provider: &'a str,
    /// 账号。
    pub delivery_account_id: Option<i64>,
    /// 角色。
    pub leg_role: &'a str,
    /// target 数。
    pub target_count: i32,
    /// 初始状态；主备无需执行的备用 leg 使用 `not_needed`。
    pub status: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<DeliveryLeg>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLeg>(
        "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
         dispatch_state, dispatch_attempts, attempt_count, target_count, \
         delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
         error_code, error_message, last_dispatched_at, started_at, completed_at, \
         created_at, updated_at FROM delivery_legs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按 delivery 列出全部 leg。
pub async fn list_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
) -> Result<Vec<DeliveryLeg>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLeg>(
        "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
         dispatch_state, dispatch_attempts, attempt_count, target_count, \
         delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
         error_code, error_message, last_dispatched_at, started_at, completed_at, \
         created_at, updated_at FROM delivery_legs \
         WHERE delivery_id = ? ORDER BY id",
    )
    .bind(delivery_id)
    .fetch_all(executor)
    .await
}

/// 与 leg 创建或部分重投的重新开放同事务写入，保证补派扫描从未见到无租约的待处理行。
/// 仅在新建或已完成的 leg 上调用；替换行生成新 ID，旧请求不能续租新请求的占位。
pub(crate) async fn reserve_sync_dispatch(
    tx: &mut sqlx::Transaction<'_, MySql>,
    leg_id: i64,
    ttl_seconds: u64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "REPLACE INTO sent_guards (guard_key, expires_at, created_at) \
         VALUES (CONCAT('dispatch:', ?), TIMESTAMPADD(SECOND, ?, UTC_TIMESTAMP()), UTC_TIMESTAMP())",
    )
    .bind(leg_id)
    .bind(ttl_seconds)
    .execute(&mut **tx)
    .await?;
    Ok(result.last_insert_id())
}

/// 过期后补派可能已经接管，不允许旧请求恢复租约。
pub(crate) async fn renew_sync_dispatch(
    pool: &sqlx::MySqlPool,
    lease_id: u64,
    ttl_seconds: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE sent_guards SET expires_at = TIMESTAMPADD(SECOND, ?, UTC_TIMESTAMP()) \
         WHERE id = ? AND expires_at > UTC_TIMESTAMP()",
    )
    .bind(ttl_seconds)
    .bind(lease_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// worker 恢复派发：未完成的 leg 且派发状态为 ready/failed。
///
/// 分别按状态走索引取候选后合并，`last_dispatched_at` 为空的记录优先，其余按
/// 尝试次数与主键稳定轮转，避免持续失败或跳过的记录长期占据扫描上限。
pub async fn list_ready_for_dispatch<'e, E>(
    executor: E,
    limit: i64,
) -> Result<Vec<DeliveryLeg>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLeg>(
        "(SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, \
         status, dispatch_state, dispatch_attempts, attempt_count, target_count, \
         delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
         error_code, error_message, last_dispatched_at, started_at, completed_at, \
         created_at, updated_at FROM delivery_legs l \
         WHERE dispatch_state = 'ready' AND completed_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM sent_guards g \
                           WHERE g.guard_key = CONCAT('dispatch:', l.id) AND g.expires_at > UTC_TIMESTAMP()) \
         ORDER BY last_dispatched_at, dispatch_attempts, id LIMIT ?) \
         UNION ALL \
         (SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, \
         status, dispatch_state, dispatch_attempts, attempt_count, target_count, \
         delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
         error_code, error_message, last_dispatched_at, started_at, completed_at, \
         created_at, updated_at FROM delivery_legs l \
         WHERE dispatch_state = 'failed' AND completed_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM sent_guards g \
                           WHERE g.guard_key = CONCAT('dispatch:', l.id) AND g.expires_at > UTC_TIMESTAMP()) \
         ORDER BY last_dispatched_at, dispatch_attempts, id LIMIT ?) \
         ORDER BY last_dispatched_at, dispatch_attempts, id LIMIT ?",
    )
    .bind(limit)
    .bind(limit)
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 按 delivery 列出 leg 与账号名称，供详情时间线使用。
pub async fn list_detail_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
) -> Result<Vec<(DeliveryLeg, Option<String>)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query(
        "SELECT l.id, l.delivery_id, l.owner_user_id, l.provider, \
         l.delivery_account_id, l.leg_role, l.status, l.dispatch_state, \
         l.dispatch_attempts, l.attempt_count, l.target_count, l.delivered_targets, \
         l.unconfirmed_targets, l.failed_targets, l.pending_targets, l.error_code, \
         l.error_message, l.last_dispatched_at, l.started_at, l.completed_at, \
         l.created_at, l.updated_at, a.name AS delivery_account_name \
         FROM delivery_legs l LEFT JOIN delivery_accounts a ON a.id = l.delivery_account_id \
         WHERE l.delivery_id = ? ORDER BY l.id",
    )
    .bind(delivery_id)
    .fetch_all(executor)
    .await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push((
            DeliveryLeg::from_row(&row)?,
            row.try_get("delivery_account_name")?,
        ));
    }
    Ok(result)
}

/// 插入 delivery leg，返回自增主键。
pub async fn insert<'e, E>(executor: E, leg: &NewDeliveryLeg<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let dispatch_state = if leg.status == "not_needed" {
        "queued"
    } else {
        "ready"
    };
    let result = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at, completed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(leg.delivery_id)
    .bind(leg.owner_user_id)
    .bind(leg.provider)
    .bind(leg.delivery_account_id)
    .bind(leg.leg_role)
    .bind(leg.status)
    .bind(dispatch_state)
    .bind(leg.target_count)
    .bind(leg.created_at)
    .bind(leg.created_at)
    .bind((leg.status == "not_needed").then_some(leg.created_at))
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 标记 leg 开始执行并增加尝试次数。
pub async fn mark_running<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_legs SET status = 'running', attempt_count = attempt_count + 1, \
         started_at = COALESCE(started_at, ?), error_code = NULL, error_message = NULL, \
         updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 记录一次派发结果；`queued` 表示队列已接收，`failed` 等待维护补派。
pub async fn update_dispatch<'e, E>(
    executor: E,
    id: i64,
    dispatch_state: &str,
    error_code: Option<&str>,
    error_message: Option<&str>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_legs SET dispatch_state = ?, \
         dispatch_attempts = dispatch_attempts + 1, last_dispatched_at = ?, \
         error_code = ?, error_message = ?, updated_at = ? WHERE id = ?",
    )
    .bind(dispatch_state)
    .bind(now)
    .bind(error_code)
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 记录一次未实际入队的派发尝试；只推进轮转顺序，不改变派发状态与错误信息。
pub async fn touch_dispatch_attempt<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_legs SET dispatch_attempts = dispatch_attempts + 1, \
         last_dispatched_at = ?, updated_at = ? \
         WHERE id = ? AND completed_at IS NULL \
           AND dispatch_state IN ('ready', 'failed')",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 更新 leg 汇总状态与计数。
#[allow(clippy::too_many_arguments)]
pub async fn update_summary<'e, E>(
    executor: E,
    id: i64,
    status: &str,
    target_count: i32,
    delivered: i32,
    unconfirmed: i32,
    failed: i32,
    pending: i32,
    error_code: Option<&str>,
    error_message: Option<&str>,
    completed_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_legs SET status = ?, target_count = ?, delivered_targets = ?, \
         unconfirmed_targets = ?, failed_targets = ?, pending_targets = ?, \
         error_code = ?, error_message = ?, completed_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(status)
    .bind(target_count)
    .bind(delivered)
    .bind(unconfirmed)
    .bind(failed)
    .bind(pending)
    .bind(error_code)
    .bind(error_message)
    .bind(completed_at)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 按 delivery、provider 与角色查询 leg。
pub async fn find_by_delivery_provider_role<'e, E>(
    executor: E,
    delivery_id: i64,
    provider: &str,
    leg_role: &str,
) -> Result<Option<DeliveryLeg>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLeg>(
        "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
         dispatch_state, dispatch_attempts, attempt_count, target_count, \
         delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
         error_code, error_message, last_dispatched_at, started_at, completed_at, \
         created_at, updated_at FROM delivery_legs \
         WHERE delivery_id = ? AND provider = ? AND leg_role = ?",
    )
    .bind(delivery_id)
    .bind(provider)
    .bind(leg_role)
    .fetch_optional(executor)
    .await
}

/// leg 运维统计。
#[derive(Debug, Clone, Default)]
pub struct DeliveryLegCounts {
    /// leg 总数，不包含无需执行的备用 leg。
    pub total: i64,
    /// 成功。
    pub succeeded: i64,
    /// 失败。
    pub failed: i64,
    /// 跳过/不需要。
    pub skipped: i64,
    /// 实际进入执行的 fallback leg 数。
    pub fallback: i64,
    /// 实际进入执行且成功的 fallback leg 数。
    pub fallback_succeeded: i64,
}

/// 指定交付创建时间区间内的 leg 统计。
pub async fn status_counts_between<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<DeliveryLegCounts, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row = sqlx::query(
        "SELECT COALESCE(CAST(SUM(l.status <> 'not_needed') AS SIGNED), 0) AS total, \
         COALESCE(CAST(SUM(l.status = 'succeeded') AS SIGNED), 0) AS succeeded, \
         COALESCE(CAST(SUM(l.status = 'failed') AS SIGNED), 0) AS failed, \
         COALESCE(CAST(SUM(l.status IN ('skipped', 'not_needed')) AS SIGNED), 0) AS skipped, \
         COALESCE( \
           CAST(SUM(l.leg_role = 'fallback' AND l.status <> 'not_needed') AS SIGNED), 0 \
         ) AS fallback, \
         COALESCE( \
           CAST(SUM(l.leg_role = 'fallback' AND l.status = 'succeeded') AS SIGNED), 0 \
         ) AS fallback_succeeded \
         FROM delivery_legs l JOIN deliveries d ON d.id = l.delivery_id \
         WHERE d.created_at >= ? AND d.created_at < ? \
         AND (? IS NULL OR l.owner_user_id = ?)",
    )
    .bind(start)
    .bind(end)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_one(executor)
    .await?;
    Ok(DeliveryLegCounts {
        total: row.try_get("total")?,
        succeeded: row.try_get("succeeded")?,
        failed: row.try_get("failed")?,
        skipped: row.try_get("skipped")?,
        fallback: row.try_get("fallback")?,
        fallback_succeeded: row.try_get("fallback_succeeded")?,
    })
}
