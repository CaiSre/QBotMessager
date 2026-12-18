//! 微信扫码确认后的账号归并。
//!
//! 账号归并只处理 `delivery_accounts` 与 `wechat_ilink_accounts` 的持久化，
//! 不启动 poller，也不触发消息投递。相同机器人重新登录会原地更新凭据并把
//! 已有绑定的旧 `context_token` 标记 stale；不同机器人不会覆盖现有账号。

use chrono::{DateTime, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::crypto::try_encrypt_secret;
use crate::db::queries;
use crate::services::wechat::login::{
    ExistingWechatAccount, LoginCredentials, LoginReconcile, reconcile_login,
};

/// 账号归并结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginAccountOutcome {
    /// 创建了新的投递账号。
    Created,
    /// 相同机器人原地更新。
    Updated {
        /// 被标记 stale 的绑定数量。
        staled_bindings: u64,
    },
}

/// 持久化后的微信账号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmedLoginAccount {
    /// 投递账号 ID。
    pub delivery_account_id: i64,
    /// 本次归并结果。
    pub outcome: LoginAccountOutcome,
}

/// 账号归并错误。
#[derive(Debug, Error)]
pub enum WechatAccountError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 敏感字段加密失败。
    #[error("微信账号凭据加密失败")]
    Crypto,
    /// 登录会话关联的账号不存在或 provider 不匹配。
    #[error("微信登录会话关联的投递账号不可用")]
    AccountUnavailable,
    /// 扫码结果属于另一个机器人，不能覆盖现有账号。
    #[error("扫码结果属于另一个微信机器人，不能覆盖现有账号")]
    DifferentBot,
    /// 扫码者发生变化，需要调用方二次确认。
    #[error("微信机器人所有者已变化，需要二次确认")]
    OwnerChangeRequiresConfirmation,
}

/// 微信账号归并服务。
#[derive(Clone)]
pub struct WechatAccountService {
    pool: MySqlPool,
    secret_key: Option<String>,
}

impl WechatAccountService {
    /// 创建服务。
    pub fn new(pool: MySqlPool, secret_key: Option<String>) -> Self {
        Self { pool, secret_key }
    }

    /// 把已确认的扫码结果写入数据库。
    ///
    /// `linked_account_id` 来自登录会话；为空表示首次登录。扫码返回的机器人标识
    /// 若已存在，则按所有者规则归并到现有账号，不创建重复行。
    pub async fn apply_confirmed_login(
        &self,
        owner_user_id: i64,
        linked_account_id: Option<i64>,
        credentials: &LoginCredentials,
        owner_change_confirmed: bool,
        now: DateTime<Utc>,
    ) -> Result<ConfirmedLoginAccount, WechatAccountError> {
        let now = now.naive_utc();
        let bot_token =
            try_encrypt_secret(credentials.bot_token.expose(), self.secret_key.as_deref())
                .map_err(|_| WechatAccountError::Crypto)?;
        let ilink_user_id = try_encrypt_secret(
            credentials.ilink_user_id.expose(),
            self.secret_key.as_deref(),
        )
        .map_err(|_| WechatAccountError::Crypto)?;
        let mut transaction = self.pool.begin().await?;

        if let Some(linked_account_id) = linked_account_id {
            let Some(account) = queries::delivery_accounts::find_by_id_for_update(
                &mut *transaction,
                linked_account_id,
            )
            .await?
            else {
                return Err(WechatAccountError::AccountUnavailable);
            };
            if account.provider != "wechat_ilink" {
                return Err(WechatAccountError::AccountUnavailable);
            }
            let existing = queries::wechat_ilink_accounts::find_by_delivery_account_id_for_update(
                &mut *transaction,
                linked_account_id,
            )
            .await?;
            let result = match existing {
                Some(existing) => {
                    self.reconcile_existing(
                        &mut transaction,
                        &account,
                        &existing,
                        owner_user_id,
                        credentials,
                        &bot_token,
                        &ilink_user_id,
                        owner_change_confirmed,
                        now,
                    )
                    .await?
                }
                None => {
                    // 新创建的微信投递账号尚无私有配置：确认机器人未被其他账号占用
                    // 且所有者变化已确认后，为该账号写入首次登录配置。
                    if account.owner_user_id != owner_user_id && !owner_change_confirmed {
                        return Err(WechatAccountError::OwnerChangeRequiresConfirmation);
                    }
                    if queries::wechat_ilink_accounts::find_by_bot_id_for_update(
                        &mut *transaction,
                        &credentials.ilink_bot_id,
                    )
                    .await?
                    .is_some()
                    {
                        return Err(WechatAccountError::DifferentBot);
                    }
                    queries::delivery_accounts::update_owner_and_enabled(
                        &mut *transaction,
                        account.id,
                        owner_user_id,
                        true,
                        now,
                    )
                    .await
                    .map_err(map_unique_violation)?;
                    queries::wechat_ilink_accounts::insert(
                        &mut *transaction,
                        &queries::wechat_ilink_accounts::NewWechatIlinkAccount {
                            delivery_account_id: account.id,
                            ilink_bot_id: &credentials.ilink_bot_id,
                            ilink_user_id: Some(&ilink_user_id),
                            bot_token: &bot_token,
                            base_url: credentials.api_base.as_str(),
                            login_state: "active",
                            created_at: now,
                            updated_at: now,
                        },
                    )
                    .await
                    .map_err(map_unique_violation)?;
                    let staled_bindings =
                        queries::recipient_bindings::mark_context_stale_for_account(
                            &mut *transaction,
                            account.id,
                            now,
                        )
                        .await?;
                    ConfirmedLoginAccount {
                        delivery_account_id: account.id,
                        outcome: LoginAccountOutcome::Updated { staled_bindings },
                    }
                }
            };
            transaction.commit().await?;
            return Ok(result);
        }

        if let Some(existing) = queries::wechat_ilink_accounts::find_by_bot_id_for_update(
            &mut *transaction,
            &credentials.ilink_bot_id,
        )
        .await?
        {
            let Some(account) = queries::delivery_accounts::find_by_id_for_update(
                &mut *transaction,
                existing.delivery_account_id,
            )
            .await?
            else {
                return Err(WechatAccountError::AccountUnavailable);
            };
            let result = self
                .reconcile_existing(
                    &mut transaction,
                    &account,
                    &existing,
                    owner_user_id,
                    credentials,
                    &bot_token,
                    &ilink_user_id,
                    owner_change_confirmed,
                    now,
                )
                .await?;
            transaction.commit().await?;
            return Ok(result);
        }

        let name = format!(
            "微信机器人-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let delivery_account_id = queries::delivery_accounts::insert_wechat(
            &mut *transaction,
            owner_user_id,
            &name,
            true,
            now,
        )
        .await?;
        queries::wechat_ilink_accounts::insert(
            &mut *transaction,
            &queries::wechat_ilink_accounts::NewWechatIlinkAccount {
                delivery_account_id,
                ilink_bot_id: &credentials.ilink_bot_id,
                ilink_user_id: Some(&ilink_user_id),
                bot_token: &bot_token,
                base_url: credentials.api_base.as_str(),
                login_state: "active",
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .map_err(map_unique_violation)?;
        transaction.commit().await?;
        tracing::info!(delivery_account_id, owner_user_id, "微信投递账号已创建");
        Ok(ConfirmedLoginAccount {
            delivery_account_id,
            outcome: LoginAccountOutcome::Created,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_existing(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::MySql>,
        account: &crate::db::models::DeliveryAccount,
        existing: &crate::db::models::WechatIlinkAccount,
        owner_user_id: i64,
        credentials: &LoginCredentials,
        bot_token: &str,
        ilink_user_id: &str,
        owner_change_confirmed: bool,
        now: chrono::NaiveDateTime,
    ) -> Result<ConfirmedLoginAccount, WechatAccountError> {
        let existing_owner = ExistingWechatAccount {
            owner_user_id: account.owner_user_id,
            ilink_bot_id: existing.ilink_bot_id.clone(),
        };
        match reconcile_login(
            Some(&existing_owner),
            owner_user_id,
            credentials,
            owner_change_confirmed,
        ) {
            LoginReconcile::UpdateInPlace { .. } => {}
            LoginReconcile::ConflictDifferentBot => {
                return Err(WechatAccountError::DifferentBot);
            }
            LoginReconcile::OwnerChangeRequiresConfirmation => {
                return Err(WechatAccountError::OwnerChangeRequiresConfirmation);
            }
            LoginReconcile::Create => {
                return Err(WechatAccountError::AccountUnavailable);
            }
        }

        queries::delivery_accounts::update_owner_and_enabled(
            &mut **transaction,
            account.id,
            owner_user_id,
            true,
            now,
        )
        .await
        .map_err(map_unique_violation)?;
        queries::wechat_ilink_accounts::update_login(
            &mut **transaction,
            account.id,
            Some(ilink_user_id),
            bot_token,
            credentials.api_base.as_str(),
            "active",
            now,
        )
        .await?;
        let staled_bindings = queries::recipient_bindings::mark_context_stale_for_account(
            &mut **transaction,
            account.id,
            now,
        )
        .await?;
        tracing::info!(
            delivery_account_id = account.id,
            owner_user_id,
            staled_bindings,
            "微信投递账号已重新登录"
        );
        Ok(ConfirmedLoginAccount {
            delivery_account_id: account.id,
            outcome: LoginAccountOutcome::Updated { staled_bindings },
        })
    }
}

fn map_unique_violation(error: sqlx::Error) -> WechatAccountError {
    if let sqlx::Error::Database(database) = &error
        && database.is_unique_violation()
    {
        return WechatAccountError::DifferentBot;
    }
    WechatAccountError::Database(error)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::services::wechat::client::{ApiBase, BotToken, UserId};

    fn credentials() -> LoginCredentials {
        LoginCredentials {
            ilink_bot_id: "bot-1".to_string(),
            api_base: ApiBase::parse("https://ilinkai.weixin.qq.com").unwrap(),
            ilink_user_id: UserId::new("user-1").unwrap(),
            bot_token: BotToken::new("token-1").unwrap(),
        }
    }

    #[test]
    fn account_outcomes_do_not_render_credentials() {
        let credentials = credentials();
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("token-1"));
        assert!(!rendered.contains("user-1"));
        assert_eq!(
            LoginAccountOutcome::Updated { staled_bindings: 2 },
            LoginAccountOutcome::Updated { staled_bindings: 2 }
        );
        let _ = Utc.timestamp_opt(1, 0).single().unwrap();
    }
}
