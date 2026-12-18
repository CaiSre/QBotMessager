//! 首次启动引导：仅创建或提升初始超级管理员。
//!
//! 语义：
//! - `BOOTSTRAP_ADMIN_EMAIL` 与 `BOOTSTRAP_ADMIN_PASSWORD` 同时非空才创建；
//! - 邮箱已存在且已是启用的超管时不改密码、不重复写入；
//! - 仅当系统没有其他启用的超管且密码匹配时，把该账号提升为超管并恢复为启用；
//! - 不创建投递账号、逻辑接收人、绑定或通道，这些资源登录后在控制台创建。

use chrono::Utc;
use sqlx::MySqlPool;

use crate::auth::passwords::{hash_password_async, verify_password_async};
use crate::config::Config;
use crate::db::models::{ROLE_SUPER_ADMIN, STATUS_ACTIVE};
use crate::db::queries;
use crate::db::queries::users::NewUser;
use crate::error::AppError;
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::users::{
    is_super_admin, normalize_email, unique_name, validate_email, validate_password,
};

/// 本次引导创建或提升的实体摘要（用于启动日志与测试）。
#[derive(Debug, Default)]
pub struct BootstrapSummary {
    /// 新建的超管邮箱。
    pub admin_created: Option<String>,
    /// 被提升为超管的既有账号邮箱。
    pub admin_promoted: Option<String>,
}

/// 执行幂等引导。
pub async fn run(
    pool: &MySqlPool,
    config: &Config,
    _runtime: &RuntimeSettings,
) -> Result<BootstrapSummary, AppError> {
    let mut summary = BootstrapSummary::default();

    if !config.bootstrap_admin_email.is_empty() && !config.bootstrap_admin_password.is_empty() {
        let email = normalize_email(&config.bootstrap_admin_email);
        validate_email(&email)?;
        validate_password(&config.bootstrap_admin_password).map_err(|err| {
            AppError::bad_request(format!(
                "BOOTSTRAP_ADMIN_PASSWORD 不符合密码策略：{}",
                err.detail()
            ))
        })?;

        match queries::users::find_by_email(pool, &email).await? {
            Some(user) if is_super_admin(&user) && user.status == STATUS_ACTIVE => {}
            Some(user) => {
                let other_admins =
                    queries::users::count_other_active_super_admins(pool, user.id).await?;
                if other_admins > 0 {
                    tracing::warn!(
                        email = %email,
                        "已存在其他启用的超级管理员，跳过角色提升或恢复"
                    );
                } else {
                    // 提升靠邮箱匹配还不够：必须证明持有该账号的密码，
                    // 避免管理员邮箱被抢注后靠重启获得超管权限。
                    let password_matches = match user.password_hash.as_deref() {
                        Some(stored) => {
                            verify_password_async(&config.bootstrap_admin_password, stored).await
                        }
                        None => false,
                    };
                    if !password_matches {
                        tracing::warn!(
                            email = %email,
                            "既有账号的密码与 BOOTSTRAP_ADMIN_PASSWORD 不匹配，跳过角色提升或恢复"
                        );
                    } else {
                        // 同邮箱账号可能是被停用的超管，也可能只是被停用的普通账号；
                        // 两种情况都要同时恢复启用，否则系统仍没有可用超管。
                        sqlx::query("UPDATE users SET role = ?, status = ? WHERE id = ?")
                            .bind(ROLE_SUPER_ADMIN)
                            .bind(STATUS_ACTIVE)
                            .bind(user.id)
                            .execute(pool)
                            .await?;
                        tracing::warn!(
                            email = %email,
                            "系统中没有可用超级管理员，已将该账号提升或恢复为启用的超级管理员"
                        );
                        summary.admin_promoted = Some(email.clone());
                    }
                }
            }
            None => {
                let preferred = email.split('@').next().unwrap_or_default();
                let name = unique_name(pool, preferred).await?;
                let password_hash = hash_password_async(&config.bootstrap_admin_password).await?;
                queries::users::insert(
                    pool,
                    &NewUser {
                        email: &email,
                        name: &name,
                        password_hash: Some(&password_hash),
                        role: ROLE_SUPER_ADMIN,
                        status: STATUS_ACTIVE,
                        created_at: Utc::now().naive_utc(),
                    },
                )
                .await?;
                tracing::info!(email = %email, "已创建初始超级管理员账号");
                summary.admin_created = Some(email.clone());
            }
        }
    } else {
        tracing::warn!("未配置 BOOTSTRAP_ADMIN_EMAIL/PASSWORD，系统可能没有超级管理员");
    }

    Ok(summary)
}
