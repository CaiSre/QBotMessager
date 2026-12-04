//! 邮箱验证码的签发与校验。
//!
//! 验证码只保存 PBKDF2 哈希；同一邮箱同一用途同时只有最新一条有效，
//! 过期、尝试次数用尽或校验成功后立即作废。
//!
//! 冷却与小时配额超限都映射为
//! 429（带 `Retry-After`），由 [`crate::error::AppError::rate_limited`] 统一表达。

use chrono::{Duration, NaiveDateTime, Utc};
use sqlx::MySqlPool;

use crate::auth::passwords::{hash_password_async, verify_password_async};
use crate::error::AppError;

/// 注册用途。
pub const PURPOSE_REGISTER: &str = "register";
/// 重置密码用途。
pub const PURPOSE_RESET_PASSWORD: &str = "reset_password";
/// 设置密码用途。
pub const PURPOSE_SET_PASSWORD: &str = "set_password";
/// 更换邮箱用途。
pub const PURPOSE_CHANGE_EMAIL: &str = "change_email";
/// 全部合法用途。
pub const PURPOSES: [&str; 4] = [
    PURPOSE_REGISTER,
    PURPOSE_RESET_PASSWORD,
    PURPOSE_SET_PASSWORD,
    PURPOSE_CHANGE_EMAIL,
];

/// 单条验证码的最大失败次数。
pub const MAX_ATTEMPTS: i32 = 5;

/// 用途是否合法。
pub fn is_valid_purpose(purpose: &str) -> bool {
    PURPOSES.contains(&purpose)
}

/// 用途的展示名。
pub fn purpose_label(purpose: &str) -> &'static str {
    match purpose {
        PURPOSE_REGISTER => "注册账号",
        PURPOSE_RESET_PASSWORD => "重置密码",
        PURPOSE_SET_PASSWORD => "设置登录密码",
        PURPOSE_CHANGE_EMAIL => "更换登录邮箱",
        _ => "验证身份",
    }
}

/// 生成 6 位数字验证码。
pub fn generate_code() -> String {
    // 取模会让 2^32 不能整除的区间概率偏高；random_range 在 [0, 1_000_000) 上均匀采样。
    let n: u32 = rand::random_range(0..1_000_000);
    format!("{n:06}")
}

/// 签发验证码。
///
/// 冷却期（`resend_seconds`）内或小时配额（`hourly_limit`）用尽时返回 429；
/// 签发新码前把同 `(email, purpose)` 的未消费记录置为已消费。
///
/// 同一 `(email, purpose)` 的签发在 `email_code_guards` 的行锁上串行化，
/// 并发请求排队执行，冷却与配额判定不会因为读到同一份旧快照而互相绕过。
pub async fn issue_code(
    pool: &MySqlPool,
    email: &str,
    purpose: &str,
    ttl_minutes: i64,
    resend_seconds: u64,
    hourly_limit: i64,
    ip: Option<&str>,
) -> Result<String, AppError> {
    let now = Utc::now().naive_utc();
    // PBKDF2 放在事务外：单次哈希约百毫秒，若在行锁与连接占用期间执行，
    // 未登录的发码请求就能拖住连接池。行锁只覆盖计数判定与写入。
    let code = generate_code();
    let code_hash = hash_password_async(&code).await?;
    let mut tx = pool.begin().await?;

    // 行锁充当互斥量：并发事务在同一行上排队，后到者要等前一个事务提交
    // 才能读到它的签发结果。必须作为事务里的第一条语句，读视图才会建立在
    // 拿到锁之后，否则快照读仍会看到过期的计数。
    sqlx::query(
        "INSERT INTO email_code_guards (email, purpose, updated_at) VALUES (?, ?, ?) \
         ON DUPLICATE KEY UPDATE updated_at = VALUES(updated_at)",
    )
    .bind(email)
    .bind(purpose)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let latest: Option<(NaiveDateTime,)> = sqlx::query_as(
        "SELECT created_at FROM email_verification_codes \
         WHERE email = ? AND purpose = ? AND consumed_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(email)
    .bind(purpose)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((created_at,)) = latest {
        let wait = too_frequent_wait(created_at, now, resend_seconds);
        if wait > 0 {
            return Err(AppError::rate_limited(
                format!("发送过于频繁，请 {wait} 秒后再试"),
                wait as u64,
            ));
        }
    }

    // COUNT(*) 在 MySQL 里是 BIGINT UNSIGNED；转成 SIGNED 以匹配 i64 解码。
    let sent: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM email_verification_codes \
         WHERE email = ? AND purpose = ? AND created_at >= ?",
    )
    .bind(email)
    .bind(purpose)
    .bind(now - Duration::hours(1))
    .fetch_one(&mut *tx)
    .await?;
    if sent >= hourly_limit.max(0) {
        let earliest: Option<(NaiveDateTime,)> = sqlx::query_as(
            "SELECT created_at FROM email_verification_codes \
             WHERE email = ? AND purpose = ? AND created_at >= ? \
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(email)
        .bind(purpose)
        .bind(now - Duration::hours(1))
        .fetch_optional(&mut *tx)
        .await?;
        return Err(AppError::rate_limited(
            "发送次数过多，请稍后再试",
            hourly_retry_seconds(
                earliest.map(|(created_at,)| created_at),
                now,
                resend_seconds,
            ),
        ));
    }

    // 新码签发后旧码立即失效
    sqlx::query(
        "UPDATE email_verification_codes SET consumed_at = ? \
         WHERE email = ? AND purpose = ? AND consumed_at IS NULL",
    )
    .bind(now)
    .bind(email)
    .bind(purpose)
    .execute(&mut *tx)
    .await?;

    let expires_at = now + Duration::minutes(ttl_minutes);

    sqlx::query(
        "INSERT INTO email_verification_codes \
         (email, purpose, code_hash, expires_at, attempts, ip, created_at) \
         VALUES (?, ?, ?, ?, 0, ?, ?)",
    )
    .bind(email)
    .bind(purpose)
    .bind(&code_hash)
    .bind(expires_at)
    .bind(ip)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(code)
}

/// 只读检查冷却与小时配额，命中时返回与 [`issue_code`] 相同的 429。
///
/// 供「不实际发信也要给出相同响应」的静默分支使用（如邮箱已注册、账号不存在），
/// 否则静默路径的 200 与真实路径的 429 之差本身就是账号枚举信道。
/// 这里不加行锁也不写库，只做判定；真正的签发仍以 [`issue_code`] 事务内的判定为准。
pub async fn check_issue_allowed(
    pool: &MySqlPool,
    email: &str,
    purpose: &str,
    resend_seconds: u64,
    hourly_limit: i64,
) -> Result<(), AppError> {
    let now = Utc::now().naive_utc();
    let latest: Option<(NaiveDateTime,)> = sqlx::query_as(
        "SELECT created_at FROM email_verification_codes \
         WHERE email = ? AND purpose = ? AND consumed_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(email)
    .bind(purpose)
    .fetch_optional(pool)
    .await?;
    if let Some((created_at,)) = latest {
        let wait = too_frequent_wait(created_at, now, resend_seconds);
        if wait > 0 {
            return Err(AppError::rate_limited(
                format!("发送过于频繁，请 {wait} 秒后再试"),
                wait as u64,
            ));
        }
    }

    let sent: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM email_verification_codes \
         WHERE email = ? AND purpose = ? AND created_at >= ?",
    )
    .bind(email)
    .bind(purpose)
    .bind(now - Duration::hours(1))
    .fetch_one(pool)
    .await?;
    if sent >= hourly_limit.max(0) {
        let earliest: Option<(NaiveDateTime,)> = sqlx::query_as(
            "SELECT created_at FROM email_verification_codes \
             WHERE email = ? AND purpose = ? AND created_at >= ? \
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(email)
        .bind(purpose)
        .bind(now - Duration::hours(1))
        .fetch_optional(pool)
        .await?;
        return Err(AppError::rate_limited(
            "发送次数过多，请稍后再试",
            hourly_retry_seconds(
                earliest.map(|(created_at,)| created_at),
                now,
                resend_seconds,
            ),
        ));
    }
    Ok(())
}

/// 校验并一次性消费验证码；失败会累计尝试次数。
///
/// 尝试计数由数据库原子完成：失败分支用
/// `attempts = attempts + 1 WHERE attempts < MAX_ATTEMPTS` 条件更新，
/// 并发提交失败时一次只能推进一格，不会因为竞争读到旧值而突破上限。
pub async fn verify_code(
    pool: &MySqlPool,
    email: &str,
    purpose: &str,
    code: &str,
) -> Result<bool, AppError> {
    let now = Utc::now().naive_utc();
    let row: Option<(i64, String, NaiveDateTime, i32)> = sqlx::query_as(
        "SELECT id, code_hash, expires_at, attempts FROM email_verification_codes \
         WHERE email = ? AND purpose = ? AND consumed_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(email)
    .bind(purpose)
    .fetch_optional(pool)
    .await?;

    let Some((id, code_hash, expires_at, attempts)) = row else {
        return Ok(false);
    };

    // attempts 只用于这条已锁却未消费的兜底判定，不参与计数写入。
    if expires_at <= now || attempts >= MAX_ATTEMPTS {
        sqlx::query("UPDATE email_verification_codes SET consumed_at = ? WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(pool)
            .await?;
        return Ok(false);
    }

    if !verify_password_async(code.trim(), &code_hash).await {
        // rows_affected == 0 表示并发下另一分支已先计满本轮额度，直接按失败返回。
        let result = sqlx::query(
            "UPDATE email_verification_codes SET attempts = attempts + 1 \
             WHERE id = ? AND attempts < ?",
        )
        .bind(id)
        .bind(MAX_ATTEMPTS)
        .execute(pool)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        // 条件更新成功且计数已达上限时补写作废时间；仍小于上限则留给后继轮次。
        sqlx::query(
            "UPDATE email_verification_codes SET consumed_at = ? \
             WHERE id = ? AND attempts >= ?",
        )
        .bind(now)
        .bind(id)
        .bind(MAX_ATTEMPTS)
        .execute(pool)
        .await?;
        return Ok(false);
    }

    // 条件消费：并发校验时只有一个请求能拿到这一行，其余按已使用处理。
    let result = sqlx::query(
        "UPDATE email_verification_codes SET consumed_at = ? \
         WHERE id = ? AND consumed_at IS NULL",
    )
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// 邮件发送失败时作废刚签发的验证码，允许用户立即重试。
pub async fn discard_latest(pool: &MySqlPool, email: &str, purpose: &str) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE email_verification_codes SET consumed_at = ? \
         WHERE email = ? AND purpose = ? AND consumed_at IS NULL",
    )
    .bind(Utc::now().naive_utc())
    .bind(email)
    .bind(purpose)
    .execute(pool)
    .await?;
    Ok(())
}

/// 距离可以再次发送还需等待的秒数；`<= 0` 表示已经可以发送。
///
/// 向零截断，不足 1 秒按 0 处理。
fn too_frequent_wait(created_at: NaiveDateTime, now: NaiveDateTime, resend_seconds: u64) -> i64 {
    // 设置面板已有 30~600 的上下限；这里夹一天作为防御，避免极端值换算溢出。
    let resend_seconds = i64::try_from(resend_seconds.min(86_400)).unwrap_or(86_400);
    (created_at + Duration::seconds(resend_seconds) - now).num_seconds()
}

/// 小时配额命中时的重试秒数：窗口内最早一条记录滑出 1 小时窗口的剩余时间。
///
/// 配额按最近 1 小时计数，等 `resend_seconds` 再试通常仍会命中，客户端会反复
/// 429；窗口内查不到记录（如配额被设为 0 的边界）时退回 `resend_seconds`。
fn hourly_retry_seconds(
    earliest: Option<NaiveDateTime>,
    now: NaiveDateTime,
    resend_seconds: u64,
) -> u64 {
    let Some(earliest) = earliest else {
        return resend_seconds;
    };
    (earliest + Duration::hours(1) - now).num_seconds().max(1) as u64
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn code_is_six_digits_in_range() {
        for _ in 0..200 {
            let code = generate_code();
            assert_eq!(code.len(), 6, "{code}");
            assert!(code.chars().all(|ch| ch.is_ascii_digit()), "{code}");
            assert!(code.parse::<u32>().unwrap() < 1_000_000, "{code}");
        }
    }

    #[test]
    fn purposes_are_validated() {
        assert!(is_valid_purpose(PURPOSE_REGISTER));
        assert!(is_valid_purpose(PURPOSE_RESET_PASSWORD));
        assert!(is_valid_purpose(PURPOSE_SET_PASSWORD));
        assert!(is_valid_purpose(PURPOSE_CHANGE_EMAIL));
        assert!(!is_valid_purpose("login"));
        assert!(!is_valid_purpose(""));
    }

    #[test]
    fn purpose_labels_are_chinese() {
        assert_eq!(purpose_label(PURPOSE_REGISTER), "注册账号");
        assert_eq!(purpose_label(PURPOSE_RESET_PASSWORD), "重置密码");
        assert_eq!(purpose_label(PURPOSE_SET_PASSWORD), "设置登录密码");
        assert_eq!(purpose_label(PURPOSE_CHANGE_EMAIL), "更换登录邮箱");
        assert_eq!(purpose_label("other"), "验证身份");
    }

    #[test]
    fn resend_wait_counts_down_and_truncates() {
        let now = Utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .unwrap()
            .naive_utc();
        // 刚签发：完整等待 60 秒
        assert_eq!(too_frequent_wait(now, now, 60), 60);
        // 已过 30 秒：还需 30 秒
        assert_eq!(too_frequent_wait(now - Duration::seconds(30), now, 60), 30);
        // 已过 60 秒：可以再次发送
        assert_eq!(too_frequent_wait(now - Duration::seconds(60), now, 60), 0);
        // 不足 1 秒的剩余时间向零截断为 0
        assert_eq!(
            too_frequent_wait(now - Duration::milliseconds(59_500), now, 60),
            0
        );
        // 更早的记录不会产生负数
        assert!(too_frequent_wait(now - Duration::seconds(120), now, 60) < 0);
    }

    #[test]
    fn hourly_retry_counts_down_from_oldest_record() {
        let now = Utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .unwrap()
            .naive_utc();
        // 取窗口内最早一条滑出的剩余秒数，而不是固定的 resend_seconds
        assert_eq!(
            hourly_retry_seconds(Some(now - Duration::seconds(1800)), now, 60),
            1800
        );
        // 窗口内查不到记录时退回 resend_seconds
        assert_eq!(hourly_retry_seconds(None, now, 60), 60);
        // 刚写入的记录仍需等满 1 小时
        assert_eq!(hourly_retry_seconds(Some(now), now, 60), 3600);
    }

    #[test]
    fn max_attempts_is_five() {
        assert_eq!(MAX_ATTEMPTS, 5);
    }
}
