//! 首次启动引导：创建或恢复唯一所有者。
//!
//! 语义：
//! - 只读取 `BOOTSTRAP_OWNER_EMAIL` 与 `BOOTSTRAP_OWNER_PASSWORD`（两者同时非空才执行）；
//! - 已存在活跃 `owner` 时一律跳过，不修改任何账号；
//! - 无活跃 `owner` 但存在停用 `owner` 行时，只允许通过同邮箱且密码匹配恢复该行，
//!   不创建第二个 owner；
//! - 没有 `owner` 行时，邮箱不存在则创建 owner；邮箱已存在且密码匹配则提升或恢复为
//!   启用的 owner；密码不匹配则跳过；
//! - 不创建投递账号、逻辑接收人、绑定或通道，这些资源登录后在控制台创建。

use chrono::Utc;
use sqlx::MySqlPool;

use crate::auth::passwords::{hash_password_async, verify_password_async};
use crate::config::Config;
use crate::db::models::{ROLE_OWNER, STATUS_ACTIVE};
use crate::db::queries;
use crate::db::queries::users::NewUser;
use crate::error::AppError;
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::users::{normalize_email, unique_name, validate_email, validate_password};

/// 本次引导创建或提升/恢复的实体摘要（用于启动日志与测试）。
#[derive(Debug, Default)]
pub struct BootstrapSummary {
    /// 新建的所有者邮箱。
    pub owner_created: Option<String>,
    /// 被提升或恢复为所有者的既有账号邮箱。
    pub owner_promoted: Option<String>,
}

/// 校验既有账号密码是否与引导密码匹配；无密码账号视为不匹配。
async fn password_matches(user_password_hash: Option<&str>, bootstrap_password: &str) -> bool {
    match user_password_hash {
        Some(stored) => verify_password_async(bootstrap_password, stored).await,
        None => false,
    }
}

/// 执行幂等引导。
pub async fn run(
    pool: &MySqlPool,
    config: &Config,
    _runtime: &RuntimeSettings,
) -> Result<BootstrapSummary, AppError> {
    let mut summary = BootstrapSummary::default();

    if config.bootstrap_owner_email.is_empty() || config.bootstrap_owner_password.is_empty() {
        tracing::warn!("未配置 BOOTSTRAP_OWNER_EMAIL/PASSWORD，系统可能没有所有者");
        return Ok(summary);
    }

    let email = normalize_email(&config.bootstrap_owner_email);
    validate_email(&email)?;
    validate_password(&config.bootstrap_owner_password).map_err(|err| {
        AppError::bad_request(format!(
            "BOOTSTRAP_OWNER_PASSWORD 不符合密码策略：{}",
            err.detail()
        ))
    })?;

    // 已有活跃所有者：完全跳过，即使配置邮箱指向其他账号。
    if queries::users::find_active_owner(pool).await?.is_some() {
        return Ok(summary);
    }

    // 存在停用或异常的非活跃 owner 行：唯一约束不允许再出现第二个 owner，
    // 只允许同邮箱且密码匹配时恢复该行。
    if let Some(owner) = queries::users::find_owner(pool).await? {
        if owner.email != email {
            tracing::warn!(
                configured_email = %email,
                owner_email = %owner.email,
                "存在非活跃所有者账号且引导邮箱不匹配，跳过引导"
            );
            return Ok(summary);
        }
        if !password_matches(
            owner.password_hash.as_deref(),
            &config.bootstrap_owner_password,
        )
        .await
        {
            tracing::warn!(
                email = %email,
                "既有所有者账号的密码与 BOOTSTRAP_OWNER_PASSWORD 不匹配，跳过恢复"
            );
            return Ok(summary);
        }
        sqlx::query("UPDATE users SET status = ? WHERE id = ?")
            .bind(STATUS_ACTIVE)
            .bind(owner.id)
            .execute(pool)
            .await?;
        tracing::warn!(email = %email, "系统中没有可用所有者，已恢复停用的所有者账号");
        summary.owner_promoted = Some(email.clone());
        return Ok(summary);
    }

    // 没有任何 owner 行：按邮箱复用或创建账号。
    match queries::users::find_by_email(pool, &email).await? {
        Some(user) => {
            // 提升靠邮箱匹配还不够：必须证明持有该账号的密码，
            // 避免管理员邮箱被抢注后靠重启获得所有者权限。
            if !password_matches(
                user.password_hash.as_deref(),
                &config.bootstrap_owner_password,
            )
            .await
            {
                tracing::warn!(
                    email = %email,
                    "既有账号的密码与 BOOTSTRAP_OWNER_PASSWORD 不匹配，跳过角色提升或恢复"
                );
                return Ok(summary);
            }
            sqlx::query("UPDATE users SET role = ?, status = ? WHERE id = ?")
                .bind(ROLE_OWNER)
                .bind(STATUS_ACTIVE)
                .bind(user.id)
                .execute(pool)
                .await?;
            tracing::warn!(
                email = %email,
                "系统中没有可用所有者，已将该账号提升或恢复为启用的所有者"
            );
            summary.owner_promoted = Some(email.clone());
        }
        None => {
            let preferred = email.split('@').next().unwrap_or_default();
            let name = unique_name(pool, preferred).await?;
            let password_hash = hash_password_async(&config.bootstrap_owner_password).await?;
            queries::users::insert(
                pool,
                &NewUser {
                    email: &email,
                    name: &name,
                    password_hash: Some(&password_hash),
                    role: ROLE_OWNER,
                    status: STATUS_ACTIVE,
                    created_at: Utc::now().naive_utc(),
                },
            )
            .await?;
            tracing::info!(email = %email, "已创建初始所有者账号");
            summary.owner_created = Some(email.clone());
        }
    }

    Ok(summary)
}
