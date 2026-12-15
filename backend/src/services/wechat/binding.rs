//! 微信/QQ 通用的一次性接收人绑定码状态机。
//!
//! 绑定码为 8 位数字，默认 600 秒有效；数据库只保存 SHA-256，明文只用于生成后
//! 一次性展示。真实并发消费由数据库的“条件更新并检查影响行数”保证，本模块提供
//! 同一状态机与配额判断，供 API、poller 和单元测试共用。

use std::fmt;

use chrono::{DateTime, Duration, Utc};

use crate::crypto::hash_token;

/// 绑定码有效期（秒）。
pub const BIND_CODE_TTL_SECONDS: i64 = 600;
/// 绑定码位数。
pub const BIND_CODE_LEN: usize = 8;
/// 同一机器人最多保留的未使用绑定码数量。
pub const MAX_UNUSED_BIND_CODES: usize = 5;
/// 连续失败达到该次数后绑定码立即失效。
pub const MAX_BIND_FAILURES: u8 = 5;

/// 绑定码明文。`Debug` 永远不输出绑定码。
#[derive(Clone, PartialEq, Eq)]
pub struct BindCode(String);

impl BindCode {
    /// 生成 8 位数字绑定码。
    pub fn generate() -> Self {
        let value = rand::random_range(0..100_000_000_u32);
        Self(format!("{value:08}"))
    }

    /// 从入站消息中提取一个 8 位数字片段。
    pub fn from_message(text: &str) -> Option<Self> {
        text.split(|ch: char| !ch.is_ascii_digit())
            .find(|token| token.len() == BIND_CODE_LEN)
            .map(|token| Self(token.to_string()))
    }

    /// 绑定码明文，只允许在创建响应中交出一次。
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// 数据库存储的 SHA-256。
    pub fn hash(&self) -> String {
        hash_token(&self.0)
    }
}

impl fmt::Debug for BindCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BindCode([redacted])")
    }
}

/// 绑定会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingStatus {
    /// 可消费。
    Pending,
    /// 已成功消费。
    Used,
    /// 自然过期。
    Expired,
    /// 连续失败或主动取消后失效。
    Invalidated,
}

/// 一次性绑定会话；不保存绑定码明文。
#[derive(Clone, PartialEq, Eq)]
pub struct BindingSession {
    /// 数据库 ID。
    pub id: i64,
    /// 投递账号 ID。
    pub delivery_account_id: i64,
    /// 逻辑接收人 ID。
    pub recipient_id: i64,
    /// 绑定码 SHA-256。
    pub code_hash: String,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 过期时间。
    pub expires_at: DateTime<Utc>,
    /// 当前状态。
    pub status: BindingStatus,
    /// 未使用期间连续失败次数。
    pub failed_attempts: u8,
}

impl BindingSession {
    /// 创建 600 秒有效的新会话。
    pub fn new(
        id: i64,
        delivery_account_id: i64,
        recipient_id: i64,
        code: &BindCode,
        created_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            delivery_account_id,
            recipient_id,
            code_hash: code.hash(),
            created_at,
            expires_at: created_at + Duration::seconds(BIND_CODE_TTL_SECONDS),
            status: BindingStatus::Pending,
            failed_attempts: 0,
        }
    }

    /// 从数据库字段恢复。
    #[allow(clippy::too_many_arguments)]
    pub fn from_stored(
        id: i64,
        delivery_account_id: i64,
        recipient_id: i64,
        code_hash: String,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        status: BindingStatus,
        failed_attempts: u8,
    ) -> Self {
        Self {
            id,
            delivery_account_id,
            recipient_id,
            code_hash,
            created_at,
            expires_at,
            status,
            failed_attempts,
        }
    }

    /// 是否还是可消费会话。
    pub fn is_pending_at(&self, now: DateTime<Utc>) -> bool {
        self.status == BindingStatus::Pending && now < self.expires_at
    }

    /// 尝试消费。
    ///
    /// 已在其他事务成功消费的绑定码对相同明文返回 `AlreadyBound`，便于平台重试
    /// 幂等返回；不同明文不会泄露该会话存在。
    pub fn attempt(&mut self, code: &BindCode, now: DateTime<Utc>) -> BindingAttempt {
        if self.status == BindingStatus::Pending && now >= self.expires_at {
            self.status = BindingStatus::Expired;
        }
        match self.status {
            BindingStatus::Used => {
                if self.code_hash == code.hash() {
                    BindingAttempt::AlreadyBound
                } else {
                    BindingAttempt::Unavailable
                }
            }
            BindingStatus::Expired | BindingStatus::Invalidated => BindingAttempt::Unavailable,
            BindingStatus::Pending => {
                if self.code_hash == code.hash() {
                    self.status = BindingStatus::Used;
                    BindingAttempt::Bound
                } else {
                    self.failed_attempts = self.failed_attempts.saturating_add(1);
                    if self.failed_attempts >= MAX_BIND_FAILURES {
                        self.status = BindingStatus::Invalidated;
                        BindingAttempt::Unavailable
                    } else {
                        BindingAttempt::Mismatch {
                            remaining: MAX_BIND_FAILURES - self.failed_attempts,
                        }
                    }
                }
            }
        }
    }
}

impl fmt::Debug for BindingSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BindingSession")
            .field("id", &self.id)
            .field("delivery_account_id", &self.delivery_account_id)
            .field("recipient_id", &self.recipient_id)
            .field("has_code_hash", &!self.code_hash.is_empty())
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("status", &self.status)
            .field("failed_attempts", &self.failed_attempts)
            .finish()
    }
}

/// 消费结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingAttempt {
    /// 首次消费成功。
    Bound,
    /// 已成功消费，重复请求幂等。
    AlreadyBound,
    /// 绑定码不匹配；内部状态保留剩余次数。
    Mismatch {
        /// 失效前剩余失败次数。
        remaining: u8,
    },
    /// 不存在、跨账号、过期或已失效；对外统一不可用。
    Unavailable,
}

/// 绑定码配额错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BindingError {
    /// 未使用且未过期的绑定码达到上限。
    #[error("未使用的绑定码已达到上限")]
    TooManyUnused,
}

/// 创建新绑定码前检查配额。
pub fn ensure_can_issue(
    sessions: &[BindingSession],
    now: DateTime<Utc>,
) -> Result<(), BindingError> {
    let active = sessions
        .iter()
        .filter(|session| session.is_pending_at(now))
        .count();
    if active >= MAX_UNUSED_BIND_CODES {
        Err(BindingError::TooManyUnused)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::thread;

    use chrono::TimeZone;

    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    fn fixed(code: &str) -> BindCode {
        BindCode(code.to_string())
    }

    #[test]
    fn generated_code_is_eight_digits_and_redacted() {
        for _ in 0..256 {
            let code = BindCode::generate();
            assert_eq!(code.expose().len(), BIND_CODE_LEN);
            assert!(code.expose().bytes().all(|byte| byte.is_ascii_digit()));
            assert!(!format!("{code:?}").contains(code.expose()));
        }
    }

    #[test]
    fn code_is_extracted_from_binding_message() {
        assert_eq!(
            BindCode::from_message("绑定码：12345678").unwrap().expose(),
            "12345678"
        );
        assert_eq!(
            BindCode::from_message("请绑定 01234567").unwrap().expose(),
            "01234567"
        );
        assert!(BindCode::from_message("1234567").is_none());
        assert!(BindCode::from_message("123456789").is_none());
    }

    #[test]
    fn session_stores_only_hash_and_has_600_second_ttl() {
        let code = fixed("12345678");
        let session = BindingSession::new(1, 2, 3, &code, at(100));
        assert_eq!(session.code_hash, code.hash());
        assert_ne!(session.code_hash, code.expose());
        assert_eq!(
            session.expires_at,
            at(100) + Duration::seconds(BIND_CODE_TTL_SECONDS)
        );
        let rendered = format!("{session:?}");
        assert!(!rendered.contains("12345678"));
    }

    #[test]
    fn code_is_one_time_and_idempotent() {
        let code = fixed("87654321");
        let mut session = BindingSession::new(1, 2, 3, &code, at(0));
        assert_eq!(session.attempt(&code, at(1)), BindingAttempt::Bound);
        assert_eq!(session.attempt(&code, at(2)), BindingAttempt::AlreadyBound);
        assert_eq!(
            session.attempt(&fixed("00000000"), at(3)),
            BindingAttempt::Unavailable
        );
    }

    #[test]
    fn five_wrong_attempts_invalidate_code() {
        let code = fixed("12345678");
        let wrong = fixed("00000000");
        let mut session = BindingSession::new(1, 2, 3, &code, at(0));
        for attempt in 0..MAX_BIND_FAILURES - 1 {
            assert_eq!(
                session.attempt(&wrong, at(i64::from(attempt))),
                BindingAttempt::Mismatch {
                    remaining: MAX_BIND_FAILURES - attempt - 1
                }
            );
        }
        assert_eq!(session.attempt(&wrong, at(10)), BindingAttempt::Unavailable);
        assert_eq!(session.status, BindingStatus::Invalidated);
        assert_eq!(session.attempt(&code, at(11)), BindingAttempt::Unavailable);
    }

    #[test]
    fn expired_code_cannot_be_used() {
        let code = fixed("12345678");
        let mut session = BindingSession::new(1, 2, 3, &code, at(0));
        assert_eq!(
            session.attempt(&code, at(BIND_CODE_TTL_SECONDS)),
            BindingAttempt::Unavailable
        );
        assert_eq!(session.status, BindingStatus::Expired);
    }

    #[test]
    fn quota_ignores_used_and_expired_codes() {
        let code = fixed("12345678");
        let mut sessions: Vec<_> = (0..MAX_UNUSED_BIND_CODES)
            .map(|id| BindingSession::new(id as i64, 1, id as i64, &code, at(0)))
            .collect();
        assert_eq!(
            ensure_can_issue(&sessions, at(1)),
            Err(BindingError::TooManyUnused)
        );
        sessions[0].status = BindingStatus::Used;
        assert!(ensure_can_issue(&sessions, at(1)).is_ok());
        assert!(ensure_can_issue(&sessions, at(BIND_CODE_TTL_SECONDS)).is_ok());
    }

    #[test]
    fn concurrent_attempts_under_atomic_lock_bind_once() {
        let code = fixed("24681357");
        let session = Arc::new(Mutex::new(BindingSession::new(1, 2, 3, &code, at(0))));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let session = session.clone();
            let code = code.clone();
            handles.push(thread::spawn(move || {
                session.lock().unwrap().attempt(&code, at(1))
            }));
        }
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == BindingAttempt::Bound)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == BindingAttempt::AlreadyBound)
                .count(),
            15
        );
    }

    #[test]
    fn different_recipients_can_be_bound_to_same_account() {
        let first = BindingSession::new(1, 7, 10, &fixed("11111111"), at(0));
        let second = BindingSession::new(2, 7, 11, &fixed("22222222"), at(0));
        assert!(first.is_pending_at(at(1)));
        assert!(second.is_pending_at(at(1)));
        assert_eq!(first.delivery_account_id, second.delivery_account_id);
        assert_ne!(first.recipient_id, second.recipient_id);
    }
}
