//! 微信/QQ 通用的一次性接收人绑定码。
//!
//! 绑定码为 8 位数字，默认 600 秒有效；数据库只保存 SHA-256，明文只用于生成后
//! 一次性展示。真实并发消费与失败计数由数据库的条件更新保证，本模块提供绑定码
//! 生成/解析与配额常量。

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
            .finish()
    }
}

#[cfg(test)]
mod tests {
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
}
