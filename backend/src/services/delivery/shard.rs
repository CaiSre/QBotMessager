//! 投递账号到 worker 分片的稳定映射。

use sha2::{Digest, Sha256};

use crate::services::delivery::domain::Provider;
use crate::services::queue::MAX_SHARDS;

/// 计算分片所用的 provider 账号稳定身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountShardIdentity {
    /// QQ 使用协议、主机与 AppID。
    Qq {
        /// QQ API 主机。
        host: String,
        /// QQ AppID。
        app_id: String,
    },
    /// 微信使用 iLink 机器人标识。
    WechatIlink {
        /// iLink 机器人标识。
        ilink_bot_id: String,
    },
}

impl AccountShardIdentity {
    /// provider 账号稳定身份，也是分片使用的规范字符串。
    pub fn identity(&self) -> String {
        match self {
            Self::Qq { host, app_id } => format!(
                "qq:{}:{}",
                host.trim().trim_end_matches('/').to_ascii_lowercase(),
                app_id.trim()
            ),
            Self::WechatIlink { ilink_bot_id } => {
                format!("wechat_ilink:{}", ilink_bot_id.trim())
            }
        }
    }

    /// provider。
    pub const fn provider(&self) -> Provider {
        match self {
            Self::Qq { .. } => Provider::Qq,
            Self::WechatIlink { .. } => Provider::WechatIlink,
        }
    }
}

/// 计算 provider 账号稳定身份。
pub fn provider_account_identity(identity: &AccountShardIdentity) -> String {
    identity.identity()
}

/// 计算账号所属分片。
///
/// 使用 SHA-256 前 8 字节大端转 `u64` 后取模，保证 Web 与 worker 跨进程、
/// 跨 Rust 版本得到相同结果。`shards == 1` 时恒为 0。
pub fn account_shard_of(identity: &AccountShardIdentity, shards: u32) -> u32 {
    let shards = shards.clamp(1, MAX_SHARDS);
    if shards == 1 {
        return 0;
    }
    let mut hasher = Sha256::new();
    hasher.update(provider_account_identity(identity).as_bytes());
    let digest = hasher.finalize();
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(head) % u64::from(shards)) as u32
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn qq_shard_is_stable_and_normalized() {
        let first = AccountShardIdentity::Qq {
            host: " API.BOT.QQ.COM/ ".to_string(),
            app_id: " app-1 ".to_string(),
        };
        let second = AccountShardIdentity::Qq {
            host: "api.bot.qq.com".to_string(),
            app_id: "app-1".to_string(),
        };
        assert_eq!(first.identity(), "qq:api.bot.qq.com:app-1");
        assert_eq!(provider_account_identity(&first), "qq:api.bot.qq.com:app-1");
        for shards in 1..=MAX_SHARDS {
            assert_eq!(
                account_shard_of(&first, shards),
                account_shard_of(&second, shards)
            );
        }
    }

    #[test]
    fn wechat_shard_is_stable() {
        let identity = AccountShardIdentity::WechatIlink {
            ilink_bot_id: "bot-42".to_string(),
        };
        assert_eq!(provider_account_identity(&identity), "wechat_ilink:bot-42");
        assert_eq!(identity.provider(), Provider::WechatIlink);
        assert_eq!(
            account_shard_of(&identity, 64),
            account_shard_of(&identity, 64)
        );
    }

    #[test]
    fn every_shard_count_is_in_range_and_64_covers_range() {
        let mut seen = HashSet::new();
        for index in 0..10_000 {
            let identity = AccountShardIdentity::Qq {
                host: "api.bot.qq.com".to_string(),
                app_id: format!("app-{index}"),
            };
            let shard = account_shard_of(&identity, 64);
            assert!(shard < 64);
            seen.insert(shard);
            for shards in [1, 2, 3, 8, 63, 64] {
                assert!(account_shard_of(&identity, shards) < shards);
            }
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn empty_identity_is_stable() {
        let identity = AccountShardIdentity::Qq {
            host: String::new(),
            app_id: String::new(),
        };
        assert_eq!(account_shard_of(&identity, 1), 0);
        assert_eq!(
            account_shard_of(&identity, MAX_SHARDS),
            account_shard_of(&identity, MAX_SHARDS)
        );
    }
}
