//! 微信 iLink 登录凭据与账号归并语义。
//!
//! 登录会话的二维码/轮询状态转移与持久化由 API 生产路径负责；本模块保留
//! 登录结果凭据、账号归并决策与单元测试，避免与生产路径重复维护状态机。

use super::client::{ApiBase, BotCredentials, BotToken, UserId};

/// 二维码会话总时长。
pub const LOGIN_SESSION_TTL_SECONDS: i64 = 5 * 60;

/// 登录成功凭据。
#[derive(Clone, Debug)]
pub struct LoginCredentials {
    /// iLink 机器人 ID。
    pub ilink_bot_id: String,
    /// 该账号的 API 基地址。
    pub api_base: ApiBase,
    /// 扫码者微信用户 ID。
    pub ilink_user_id: UserId,
    /// Bot token。
    pub bot_token: BotToken,
}

impl LoginCredentials {
    /// 转为发送/轮询使用的凭据。
    pub fn bot_credentials(&self) -> BotCredentials {
        BotCredentials {
            token: self.bot_token.clone(),
            api_base: self.api_base.clone(),
        }
    }
}

/// 现有微信账号的最小归并信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingWechatAccount {
    /// 原账号归属。
    pub owner_user_id: i64,
    /// 原 iLink 机器人 ID。
    pub ilink_bot_id: String,
}

/// 登录成功后的账号归并决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginReconcile {
    /// 创建新账号。
    Create,
    /// 相同机器人原地更新，并把旧上下文标记 stale。
    UpdateInPlace {
        /// 必须把已有绑定的 context token 标记 stale。
        mark_context_stale: bool,
    },
    /// 不同机器人不能覆盖旧账号。
    ConflictDifferentBot,
    /// 扫码者归属变化，需要二次确认。
    OwnerChangeRequiresConfirmation,
}

/// 比较扫码结果与现有账号。
pub fn reconcile_login(
    existing: Option<&ExistingWechatAccount>,
    owner_user_id: i64,
    credentials: &LoginCredentials,
    owner_change_confirmed: bool,
) -> LoginReconcile {
    let Some(existing) = existing else {
        return LoginReconcile::Create;
    };
    if existing.ilink_bot_id != credentials.ilink_bot_id {
        return LoginReconcile::ConflictDifferentBot;
    }
    if existing.owner_user_id != owner_user_id && !owner_change_confirmed {
        return LoginReconcile::OwnerChangeRequiresConfirmation;
    }
    LoginReconcile::UpdateInPlace {
        mark_context_stale: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials() -> LoginCredentials {
        LoginCredentials {
            ilink_bot_id: "bot-1".to_string(),
            api_base: ApiBase::parse("https://ilinkai.weixin.qq.com").unwrap(),
            ilink_user_id: UserId::new("user-1").unwrap(),
            bot_token: BotToken::new("token").unwrap(),
        }
    }

    #[test]
    fn reconcile_same_bot_updates_and_stales_old_contexts() {
        let existing = ExistingWechatAccount {
            owner_user_id: 7,
            ilink_bot_id: "bot-1".to_string(),
        };
        assert_eq!(
            reconcile_login(Some(&existing), 7, &credentials(), false),
            LoginReconcile::UpdateInPlace {
                mark_context_stale: true
            }
        );
    }

    #[test]
    fn reconcile_different_bot_does_not_overwrite() {
        let existing = ExistingWechatAccount {
            owner_user_id: 7,
            ilink_bot_id: "bot-old".to_string(),
        };
        assert_eq!(
            reconcile_login(Some(&existing), 7, &credentials(), false),
            LoginReconcile::ConflictDifferentBot
        );
    }

    #[test]
    fn reconcile_owner_change_requires_confirmation_then_updates() {
        let existing = ExistingWechatAccount {
            owner_user_id: 8,
            ilink_bot_id: "bot-1".to_string(),
        };
        assert_eq!(
            reconcile_login(Some(&existing), 7, &credentials(), false),
            LoginReconcile::OwnerChangeRequiresConfirmation
        );
        assert_eq!(
            reconcile_login(Some(&existing), 7, &credentials(), true),
            LoginReconcile::UpdateInPlace {
                mark_context_stale: true
            }
        );
    }

    #[test]
    fn reconcile_without_existing_account_creates() {
        assert_eq!(
            reconcile_login(None, 7, &credentials(), false),
            LoginReconcile::Create
        );
    }
}
