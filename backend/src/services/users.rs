//! 账号、登录与个人资料业务逻辑。
//!
//! 用户注册 / 资料修改 / 密码与凭据校验：
//! 校验顺序、中文错误信息、HTTP 状态码、唯一性判定（`LOWER(name)`）与事务边界
//! 都不改变。密码哈希统一走 [`crate::auth::passwords`]（PBKDF2 600000 轮，
//! 异步变体内部使用 `spawn_blocking`）。

use std::sync::OnceLock;

use chrono::Utc;
use regex::Regex;
use serde_json::json;
use sqlx::{MySql, MySqlPool, Transaction};

use crate::auth::passwords::{burn_password_async, hash_password_async, verify_password_async};
use crate::auth::sessions::{create_session, revoke_other_sessions, revoke_user_sessions};
use crate::db::models::{
    InviteCode, ROLE_ADMIN, ROLE_OWNER, ROLE_USER, STATUS_ACTIVE, STATUS_DISABLED, User,
};
use crate::db::queries;
use crate::error::AppError;
use crate::services::email_codes;
use crate::services::mail;
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::throttle::AttemptLimiter;

/// 用户名最大长度。
pub const NAME_MAX: usize = 128;
/// 邮箱最大长度。
pub const EMAIL_MAX: usize = 255;
/// 密码最短长度。
pub const PASSWORD_MIN: usize = 8;
/// 密码最大长度。
pub const PASSWORD_MAX: usize = 256;
/// 登录标识最大长度。
pub const ACCOUNT_MAX: usize = 255;
/// 邀请码最大长度。
pub const INVITE_CODE_MAX: usize = 64;
/// 自动生成用户名时的最大尝试次数，避免异常数据导致死循环。
const MAX_NAME_ATTEMPTS: u32 = 1_000;

/// 注册入参（API 层完成字段提取后传入）。
#[derive(Debug, Clone)]
pub struct RegisterInput<'a> {
    /// 邮箱。
    pub email: &'a str,
    /// 密码（至少 8 位）。
    pub password: &'a str,
    /// 用户名；空串表示按邮箱前缀自动生成。
    pub name: &'a str,
    /// 邀请码。
    pub invite_code: &'a str,
    /// 邮箱验证码；邮件服务配置后必填。
    pub email_code: Option<&'a str>,
}

/// 管理端修改账号的可选字段；`None` 表示保持不变。
#[derive(Debug, Clone, Default)]
pub struct AdminUserPatch<'a> {
    /// 角色。
    pub role: Option<&'a str>,
    /// 状态。
    pub status: Option<&'a str>,
    /// 用户名（会做 `strip`，允许置空）。
    pub name: Option<&'a str>,
}

/// 登录或注册成功后的结果：账号与明文会话 token。
///
/// Cookie 的组装由 API 层用 [`crate::auth::sessions::session_cookie`] 完成。
#[derive(Debug, Clone)]
pub struct AuthSession {
    /// 账号。
    pub user: User,
    /// 明文会话 token（不入库，库内只有 SHA-256）。
    pub token: String,
}

/// 邮箱规范化：去首尾空白并转小写。
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// 邮箱格式校验：本地部分、域名与 TLD 均不含空白与 `@`。
pub fn is_valid_email(email: &str) -> bool {
    let mut parts = email.split('@');
    let Some(local) = parts.next() else {
        return false;
    };
    let Some(domain) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    if local.is_empty() || local.chars().any(char::is_whitespace) {
        return false;
    }
    if domain.is_empty() || domain.chars().any(char::is_whitespace) {
        return false;
    }
    // 域内必须有点号，且点号前后都至少有一个字符。
    domain
        .char_indices()
        .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
}

/// 校验邮箱格式与长度。
pub fn validate_email(email: &str) -> Result<(), AppError> {
    if email.chars().count() > EMAIL_MAX {
        return Err(AppError::validation(format!("邮箱最长 {EMAIL_MAX} 个字符")));
    }
    if !is_valid_email(email) {
        return Err(AppError::validation("邮箱格式非法"));
    }
    Ok(())
}

/// 校验新密码长度（注册、改密、重置共用）。
pub fn validate_password(password: &str) -> Result<(), AppError> {
    let length = password.chars().count();
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&length) {
        return Err(AppError::validation(format!(
            "密码长度需在 {PASSWORD_MIN} 到 {PASSWORD_MAX} 位之间"
        )));
    }
    Ok(())
}

/// 校验个人资料里的用户名：先按原始长度校验上限，再做 `strip` 并要求非空。
pub fn validate_name(raw: &str) -> Result<String, AppError> {
    if raw.chars().count() > NAME_MAX {
        return Err(AppError::validation(format!(
            "用户名最长 {NAME_MAX} 个字符"
        )));
    }
    let name = raw.trim();
    if name.is_empty() {
        return Err(AppError::validation("用户名不能为空"));
    }
    validate_display_name(name)?;
    Ok(name.to_string())
}

/// 拒绝用户名里的不可见格式字符（Unicode `Cf`）。
///
/// 零宽空格与 RTL 覆盖符在界面上不占位置，`admin\u{200B}` 与 `admin` 肉眼无法区分，
/// 这类字符只服务于仿冒他人显示名；其余字符（含各语种文字与 emoji）放行。
fn validate_display_name(name: &str) -> Result<(), AppError> {
    if format_char_regex().is_match(name) {
        return Err(AppError::validation("用户名不能包含不可见格式字符"));
    }
    Ok(())
}

/// 匹配 Unicode 格式字符（`Cf`）的正则。
fn format_char_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\p{Cf}").expect("格式字符正则恒定合法"))
}

/// 是否所有者（只看角色）。
pub fn is_owner(user: &User) -> bool {
    user.role == ROLE_OWNER
}

/// 是否管理员或所有者（只看角色），用于全站数据范围判断。
pub fn is_admin_or_owner(user: &User) -> bool {
    is_owner(user) || user.role == ROLE_ADMIN
}

/// 管理端共享权限校验：先要求账号启用，再要求管理员或所有者。
pub fn require_admin(actor: &User) -> Result<(), AppError> {
    if actor.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("账号已停用"));
    }
    if !is_admin_or_owner(actor) {
        return Err(AppError::forbidden("仅管理员可操作"));
    }
    Ok(())
}

/// 所有者专属权限校验：先要求账号启用，再要求所有者。
pub fn require_owner(actor: &User) -> Result<(), AppError> {
    if actor.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("账号已停用"));
    }
    if !is_owner(actor) {
        return Err(AppError::forbidden("仅所有者可操作"));
    }
    Ok(())
}

/// 用户名是否已被占用（忽略大小写）。
pub async fn name_taken(
    pool: &MySqlPool,
    name: &str,
    exclude_user_id: Option<i64>,
) -> Result<bool, AppError> {
    Ok(queries::users::name_taken(pool, name, exclude_user_id).await?)
}

/// 注册时未填用户名：以邮箱前缀为基准，冲突时追加 `-2`、`-3`…
pub async fn unique_name(pool: &MySqlPool, preferred: &str) -> Result<String, AppError> {
    let base: String = preferred.trim().chars().take(NAME_MAX).collect();
    let base = if base.is_empty() {
        "user".to_string()
    } else {
        base
    };
    let mut candidate = base.clone();
    let mut index: u32 = 1;
    while queries::users::name_taken(pool, &candidate, None).await? {
        index = index.saturating_add(1);
        if index > MAX_NAME_ATTEMPTS {
            return Err(AppError::internal("无法生成唯一用户名"));
        }
        candidate = suffixed_name(&base, index);
    }
    Ok(candidate)
}

/// 在长度上限内追加 `-<index>` 后缀。
fn suffixed_name(base: &str, index: u32) -> String {
    let suffix = format!("-{index}");
    let keep = NAME_MAX.saturating_sub(suffix.chars().count());
    let mut name: String = base.chars().take(keep).collect();
    name.push_str(&suffix);
    name
}

/// 校验邀请码是否可用于指定邮箱（不占用名额）。
///
/// 密码注册与 OAuth 首次建号共用，避免两条注册路径对邀请码的校验出现分歧。
pub async fn validate_invite(
    pool: &MySqlPool,
    code: &str,
    email: &str,
) -> Result<InviteCode, AppError> {
    if code.is_empty() || code.chars().count() > INVITE_CODE_MAX {
        return Err(AppError::validation(format!(
            "邀请码长度需在 1 到 {INVITE_CODE_MAX} 个字符之间"
        )));
    }
    let now = Utc::now().naive_utc();
    let Some(invite) = queries::invites::find_by_code(pool, code).await? else {
        return Err(AppError::bad_request("邀请码无效"));
    };
    if invite.revoked_at.is_some() {
        return Err(AppError::bad_request("邀请码已作废"));
    }
    if invite
        .expires_at
        .is_some_and(|expires_at| expires_at <= now)
    {
        return Err(AppError::bad_request("邀请码已过期"));
    }
    if invite.used_count >= invite.max_uses {
        return Err(AppError::bad_request("邀请码已用尽"));
    }
    if let Some(limited_email) = invite.email.as_deref()
        && limited_email.to_lowercase() != email
    {
        return Err(AppError::bad_request("邀请码不适用于该邮箱"));
    }
    Ok(invite)
}

/// 在事务内原子占用一次邀请名额。
pub async fn consume_invite(
    tx: &mut sqlx::Transaction<'_, sqlx::MySql>,
    invite_id: i64,
    now: chrono::NaiveDateTime,
) -> Result<(), AppError> {
    let consumed = queries::invites::consume_slot(&mut **tx, invite_id, now).await?;
    if consumed != 1 {
        return Err(AppError::bad_request("邀请码已用尽"));
    }
    Ok(())
}

/// 注册（含邀请码名额占用、唯一性校验与邮箱验证码校验）。
///
/// 事务边界：邀请码名额占用与账号插入同一事务提交；用户名/邮箱唯一索引兜底
/// 并发注册，冲突分别映射为 409。
pub async fn register(
    pool: &MySqlPool,
    settings: &RuntimeSettings,
    input: RegisterInput<'_>,
    ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<AuthSession, AppError> {
    // 字段校验先于业务开关检查。
    let email = normalize_email(input.email);
    validate_email(&email)?;
    validate_password(input.password)?;
    if input.name.chars().count() > NAME_MAX {
        return Err(AppError::validation(format!(
            "用户名最长 {NAME_MAX} 个字符"
        )));
    }
    validate_display_name(input.name)?;
    if input.invite_code.is_empty() || input.invite_code.chars().count() > INVITE_CODE_MAX {
        return Err(AppError::validation(format!(
            "邀请码长度需在 1 到 {INVITE_CODE_MAX} 个字符之间"
        )));
    }

    if !settings.register_enabled() {
        return Err(AppError::forbidden("注册入口已关闭"));
    }

    let now = Utc::now().naive_utc();
    let invite = validate_invite(pool, input.invite_code, &email).await?;

    // 邮箱验证码先于唯一性检查：持有邀请码但未通过验证码时，不能借注册接口
    // 判断某邮箱/用户名是否已注册。
    if mail::is_configured(settings) {
        let code = input.email_code.unwrap_or("");
        if code.is_empty() {
            return Err(AppError::bad_request("请填写邮箱验证码"));
        }
        if !email_codes::verify_code(pool, &email, email_codes::PURPOSE_REGISTER, code).await? {
            return Err(AppError::bad_request("邮箱验证码错误或已过期"));
        }
    }

    if queries::users::email_taken(pool, &email, None).await? {
        return Err(AppError::conflict("该邮箱已注册"));
    }

    let explicit_name = input.name.trim();
    if !explicit_name.is_empty() && name_taken(pool, explicit_name, None).await? {
        return Err(AppError::conflict("该用户名已被使用"));
    }

    let final_name = if explicit_name.is_empty() {
        let prefix = email.split('@').next().unwrap_or("");
        unique_name(pool, prefix).await?
    } else {
        explicit_name.to_string()
    };

    // PBKDF2 计算不放在事务里，避免长时间占用连接与行锁。
    let password_hash = hash_password_async(input.password).await?;

    let mut tx = pool.begin().await?;
    // 原子占用名额：条件 UPDATE 保证并发注册也不会突破 max_uses。
    consume_invite(&mut tx, invite.id, now).await?;

    let new_user = queries::users::NewUser {
        email: &email,
        name: &final_name,
        password_hash: Some(&password_hash),
        role: ROLE_USER,
        status: STATUS_ACTIVE,
        created_at: now,
    };
    let user_id = match queries::users::insert(&mut *tx, &new_user).await {
        Ok(user_id) => user_id,
        Err(err) => {
            // 回滚失败不能覆盖原始冲突错误；记录 warn 以便排查连接/事务状态。
            if let Err(rollback_err) = tx.rollback().await {
                tracing::warn!(error = %rollback_err, "注册失败后回滚事务失败");
            }
            return Err(map_register_duplicate(err));
        }
    };
    tx.commit().await?;

    let user = User {
        id: user_id,
        email,
        name: final_name,
        password_hash: Some(password_hash),
        role: ROLE_USER.to_string(),
        status: STATUS_ACTIVE.to_string(),
        last_login_at: None,
        created_at: now,
    };
    let token = create_session(pool, &user, settings.session_ttl_hours(), ip, user_agent).await?;
    Ok(AuthSession { user, token })
}

/// 校验登录凭据；成功时重置该 (IP, 账号) 的失败计数。
///
/// 顺序：限速检查 → 查账号 → 校验密码 → 检查状态。
pub async fn authenticate(
    pool: &MySqlPool,
    limiter: &AttemptLimiter,
    account: &str,
    password: &str,
    ip: Option<&str>,
) -> Result<User, AppError> {
    let account = account.trim().to_lowercase();
    if account.is_empty() {
        return Err(AppError::validation("请填写用户名或邮箱"));
    }
    if account.chars().count() > ACCOUNT_MAX {
        return Err(AppError::validation(format!(
            "用户名或邮箱最长 {ACCOUNT_MAX} 个字符"
        )));
    }
    if password.is_empty() {
        return Err(AppError::validation("请填写密码"));
    }
    if password.chars().count() > PASSWORD_MAX {
        return Err(AppError::validation(format!(
            "密码最长 {PASSWORD_MAX} 个字符"
        )));
    }

    let wait = limiter.remaining_wait(ip, &account);
    if wait > 0 {
        return Err(AppError::rate_limited(
            format!("尝试过于频繁，请 {wait} 秒后再试"),
            wait,
        ));
    }

    let user = if account.contains('@') {
        queries::users::find_by_email(pool, &account).await?
    } else {
        queries::users::find_by_name_ci(pool, &account).await?
    };
    let Some(user) = user else {
        // 账号不存在时也消耗一次等价 PBKDF2，避免用响应时间枚举已注册账号。
        burn_password_async(password).await;
        limiter.record_failure(ip, &account);
        return Err(AppError::unauthorized("用户名或密码错误"));
    };

    let Some(stored) = user.password_hash.as_deref() else {
        // 仅 OAuth 创建的账号没有密码：同样消耗一次 PBKDF2 计算，避免用
        // 「无密码账号更快返回」的时序差异枚举账号。
        burn_password_async(password).await;
        limiter.record_failure(ip, &account);
        return Err(AppError::unauthorized("用户名或密码错误"));
    };
    if !verify_password_async(password, stored).await {
        limiter.record_failure(ip, &account);
        return Err(AppError::unauthorized("用户名或密码错误"));
    }
    // 密码正确后才暴露停用状态，避免账号枚举。
    if user.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("账号已停用"));
    }

    limiter.reset(ip, &account);
    Ok(user)
}

/// 登录：校验凭据并创建会话。
pub async fn login(
    pool: &MySqlPool,
    limiter: &AttemptLimiter,
    settings: &RuntimeSettings,
    account: &str,
    password: &str,
    ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<AuthSession, AppError> {
    let user = authenticate(pool, limiter, account, password, ip).await?;
    let token = create_session(pool, &user, settings.session_ttl_hours(), ip, user_agent).await?;
    Ok(AuthSession { user, token })
}

/// 一页管理端账号列表。
#[derive(Debug, Clone)]
pub struct UserPage {
    /// 当前页记录。
    pub items: Vec<User>,
    /// 账号总数。
    pub total: i64,
    /// 实际生效的页码。
    pub page: i64,
    /// 实际生效的每页条数。
    pub page_size: i64,
}

/// 管理端账号列表（按 id 升序）；供无分页参数的旧调用方兼容。
pub async fn list_users(pool: &MySqlPool, actor: &User) -> Result<Vec<User>, AppError> {
    require_admin(actor)?;
    Ok(queries::users::list_all(pool).await?)
}

/// 分页查询管理端账号（按 id 升序）。
pub async fn list_users_page(
    pool: &MySqlPool,
    actor: &User,
    page: i64,
    page_size: i64,
) -> Result<UserPage, AppError> {
    require_admin(actor)?;
    let page = page.clamp(1, queries::MAX_PAGE);
    let (page_size, offset) = queries::normalize_pagination(page, page_size);
    let total = queries::users::count(pool).await?;
    let items = if total == 0 {
        Vec::new()
    } else {
        queries::users::list_page(pool, page_size, offset).await?
    };
    Ok(UserPage {
        items,
        total,
        page,
        page_size,
    })
}

/// 管理端修改账号：角色、状态、用户名；返回更新后的账号。
///
/// 权限与保护规则：任何账号不能修改自己的角色/状态；管理员只能修改普通
/// 用户的名称与状态，不能提交 `role`；所有者可修改管理员与普通用户，但
/// 所有者只能通过专用转让接口产生，且不能在本接口修改自己的角色/状态。
pub async fn admin_update_user(
    pool: &MySqlPool,
    actor: &User,
    target_id: i64,
    patch: AdminUserPatch<'_>,
    ip: Option<&str>,
) -> Result<User, AppError> {
    require_admin(actor)?;

    let mut tx = pool.begin().await?;
    let Some(mut target) = queries::users::find_by_id_for_update(&mut *tx, target_id).await? else {
        return Err(AppError::not_found("用户不存在"));
    };
    let actor_is_owner = is_owner(actor);

    if let Some(role) = patch.role {
        // 提交与自身相同的角色同样拒绝：请求包含角色字段即视为尝试修改。
        if target.id == actor.id {
            return Err(AppError::bad_request("不能修改自己的角色"));
        }
        if role == ROLE_OWNER {
            return Err(AppError::bad_request("所有者只能通过转让产生"));
        }
        if role != ROLE_ADMIN && role != ROLE_USER {
            return Err(AppError::bad_request("角色非法"));
        }
        // 管理员提交任何合法角色字段（即使值相同）都需所有者任免。
        if !actor_is_owner {
            return Err(AppError::forbidden("仅所有者可任免管理员"));
        }
    }
    if let Some(status) = patch.status {
        if target.id == actor.id {
            return Err(AppError::bad_request("不能修改自己的账号状态"));
        }
        if status != STATUS_ACTIVE && status != STATUS_DISABLED {
            return Err(AppError::bad_request("状态非法"));
        }
        if !actor_is_owner && target.role != ROLE_USER {
            return Err(AppError::forbidden("仅所有者可修改管理员账号"));
        }
    }
    if !actor_is_owner && target.id != actor.id && target.role != ROLE_USER && patch.name.is_some()
    {
        return Err(AppError::forbidden("仅所有者可修改管理员账号"));
    }

    // 空串视为不修改：与 `COALESCE(?, name)` 语义一致，传 None 时保留原用户名。
    let new_name = patch
        .name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(name) = new_name.as_deref() {
        validate_display_name(name)?;
    }
    if let Some(name) = new_name.as_deref()
        && queries::users::name_taken(&mut *tx, name, Some(target.id)).await?
    {
        return Err(AppError::conflict("该用户名已被使用"));
    }
    queries::users::update_admin_fields(
        &mut *tx,
        target.id,
        patch.role,
        patch.status,
        new_name.as_deref(),
    )
    .await
    .map_err(map_name_duplicate)?;

    let previous_name = new_name.as_ref().map(|_| target.name.clone());
    let detail = json!({
        "role": patch.role,
        "status": patch.status,
        "previous_name": previous_name,
        "name": new_name.as_deref(),
    });
    tx.commit().await.map_err(map_name_duplicate)?;
    crate::services::audit::record_audit_best_effort(
        pool,
        crate::services::audit::AuditEntry {
            actor_user_id: Some(actor.id),
            action: "user.update",
            target_type: Some("user"),
            target_id: Some(target.id.to_string()),
            detail: Some(detail),
            ip,
        },
    )
    .await;

    if let Some(role) = patch.role {
        target.role = role.to_string();
    }
    if let Some(status) = patch.status {
        target.status = status.to_string();
    }
    if let Some(name) = new_name {
        target.name = name;
    }
    Ok(target)
}

/// 所有权转让：目标必须是启用中的管理员，事务内先降级旧所有者再提升目标。
///
/// 系统至多一位所有者由数据库唯一约束兜底；两行更新顺序保证交换过程中
/// 不会瞬时出现第二个所有者。角色从数据库实时读取，下一请求即按新角色鉴权。
pub async fn transfer_ownership(
    pool: &MySqlPool,
    actor: &User,
    target_id: i64,
    ip: Option<&str>,
) -> Result<User, AppError> {
    require_owner(actor)?;

    let mut tx = pool.begin().await?;
    // 所有转让事务都先锁当前所有者行，天然串行化；随后锁定目标行。
    let Some(current_owner) = queries::users::find_owner_for_update(&mut *tx).await? else {
        return Err(AppError::forbidden("仅所有者可操作"));
    };
    if current_owner.id != actor.id || current_owner.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("仅所有者可操作"));
    }
    if target_id == current_owner.id {
        return Err(AppError::bad_request("所有权只能转让给启用的管理员"));
    }
    let Some(mut target) = queries::users::find_by_id_for_update(&mut *tx, target_id).await? else {
        return Err(AppError::not_found("用户不存在"));
    };
    if target.role != ROLE_ADMIN || target.status != STATUS_ACTIVE {
        return Err(AppError::bad_request("所有权只能转让给启用的管理员"));
    }

    queries::users::update_admin_fields(&mut *tx, current_owner.id, Some(ROLE_ADMIN), None, None)
        .await?;
    queries::users::update_admin_fields(&mut *tx, target.id, Some(ROLE_OWNER), None, None).await?;
    tx.commit().await?;

    crate::services::audit::record_audit_best_effort(
        pool,
        crate::services::audit::AuditEntry {
            actor_user_id: Some(actor.id),
            action: "owner.transfer",
            target_type: Some("user"),
            target_id: Some(target.id.to_string()),
            detail: Some(json!({
                "from_user_id": current_owner.id,
                "to_user_id": target.id,
            })),
            ip,
        },
    )
    .await;

    target.role = ROLE_OWNER.to_string();
    Ok(target)
}

/// 管理端删除账号（硬删除）。
///
/// 权限矩阵与 [`admin_update_user`] 一致：管理员只能删除普通用户，所有者可删除
/// 管理员与普通用户；任何人不能删除自己，`owner` 不可直接删除（需先转让所有权）。
/// 目标仍拥有通道、投递账号或接收人时返回 409；其余引用在同一事务内清理。
pub async fn admin_delete_user(
    pool: &MySqlPool,
    actor: &User,
    target_id: i64,
    ip: Option<&str>,
) -> Result<(), AppError> {
    require_admin(actor)?;

    let mut tx = pool.begin().await?;
    let Some(target) = queries::users::find_by_id_for_update(&mut *tx, target_id).await? else {
        return Err(AppError::not_found("用户不存在"));
    };
    if target.id == actor.id {
        return Err(AppError::bad_request("不能删除自己的账号"));
    }
    if target.role == ROLE_OWNER {
        // 唯一 owner 下仅所有者本人可能命中，已在自删分支拦截；防御性拒绝其余情况。
        return Err(AppError::forbidden("仅所有者可删除管理员账号"));
    }
    if !is_owner(actor) && target.role != ROLE_USER {
        return Err(AppError::forbidden("仅所有者可删除管理员账号"));
    }

    ensure_no_owned_resources(&mut tx, target.id).await?;
    purge_user_related_rows(&mut tx, &target, actor.id).await?;
    let deleted = sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(target.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if deleted != 1 {
        return Err(AppError::not_found("用户不存在"));
    }
    tx.commit().await?;

    crate::services::audit::record_audit_best_effort(
        pool,
        crate::services::audit::AuditEntry {
            actor_user_id: Some(actor.id),
            action: "user.delete",
            target_type: Some("user"),
            target_id: Some(target.id.to_string()),
            detail: Some(json!({
                "email": target.email,
                "name": target.name,
                "role": target.role,
                "status": target.status,
            })),
            ip,
        },
    )
    .await;
    Ok(())
}

/// 目标名下仍有活跃业务资源时拒绝删除，返回 409 并列出非零项与数量。
async fn ensure_no_owned_resources(
    tx: &mut Transaction<'_, MySql>,
    owner_user_id: i64,
) -> Result<(), AppError> {
    let channels: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM channels WHERE owner_user_id = ?")
            .bind(owner_user_id)
            .fetch_one(&mut **tx)
            .await?;
    let accounts: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts WHERE owner_user_id = ?",
    )
    .bind(owner_user_id)
    .fetch_one(&mut **tx)
    .await?;
    let recipients: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients WHERE owner_user_id = ?",
    )
    .bind(owner_user_id)
    .fetch_one(&mut **tx)
    .await?;

    let mut blockers = Vec::new();
    if channels > 0 {
        blockers.push(format!("{channels} 个通道"));
    }
    if accounts > 0 {
        blockers.push(format!("{accounts} 个投递账号"));
    }
    if recipients > 0 {
        blockers.push(format!("{recipients} 个接收人"));
    }
    if blockers.is_empty() {
        Ok(())
    } else {
        Err(AppError::conflict(format!(
            "该用户名下仍有资源：{}。请先清理或改用停用",
            blockers.join("、")
        )))
    }
}

/// 在删除用户行的事务内清理全部非阻塞引用与历史记录。
///
/// 指向 `users` 且无级联的外键中，`channels`、`delivery_accounts`、`recipients`
/// 已由调用方以 409 拦截；这里覆盖其余外键与逻辑引用——`deliveries`（外键级联
/// legs/targets/notices/outbox 与任务行）、`delivery_legs`、`delivery_notices`、
/// `sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions`、
/// `recipient_bind_sessions`、`admin_audit_logs.actor_user_id`、
/// `invite_codes.created_by` 与无外键的 `custom_plugins.created_by`。新增指向
/// `users` 的表时必须同步更新此处。
async fn purge_user_related_rows(
    tx: &mut Transaction<'_, MySql>,
    target: &User,
    actor_id: i64,
) -> Result<(), AppError> {
    // 先清理队列任务：负载里的 delivery_id 需要在 deliveries 删除前仍可查询。
    crate::services::queue::delete_jobs_for_user_deliveries(tx, target.id).await?;
    sqlx::query("DELETE FROM deliveries WHERE owner_user_id = ?")
        .bind(target.id)
        .execute(&mut **tx)
        .await?;
    // 兜底清理纯提醒（delivery_id 为 NULL）与归属不一致的残留 leg。
    sqlx::query("DELETE FROM delivery_legs WHERE owner_user_id = ?")
        .bind(target.id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM delivery_notices WHERE owner_user_id = ?")
        .bind(target.id)
        .execute(&mut **tx)
        .await?;
    for sql in [
        "DELETE FROM sessions WHERE user_id = ?",
        "DELETE FROM auth_identities WHERE user_id = ?",
        "DELETE FROM webauthn_credentials WHERE user_id = ?",
        "DELETE FROM wechat_login_sessions WHERE owner_user_id = ?",
        "DELETE FROM recipient_bind_sessions WHERE created_by = ?",
        "DELETE FROM admin_audit_logs WHERE actor_user_id = ?",
    ] {
        sqlx::query(sql).bind(target.id).execute(&mut **tx).await?;
    }
    sqlx::query("UPDATE invite_codes SET created_by = NULL WHERE created_by = ?")
        .bind(target.id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE custom_plugins SET created_by = ? WHERE created_by = ?")
        .bind(actor_id)
        .bind(target.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 个人资料：修改用户名。
pub async fn update_profile_name(
    pool: &MySqlPool,
    user: &User,
    name: &str,
) -> Result<User, AppError> {
    let name = validate_name(name)?;
    if name_taken(pool, &name, Some(user.id)).await? {
        return Err(AppError::conflict("该用户名已被使用"));
    }
    queries::users::update_name(pool, user.id, &name)
        .await
        .map_err(map_name_duplicate)?;

    let mut updated = user.clone();
    updated.name = name;
    Ok(updated)
}

/// 敏感操作当前密码校验的限速键；与登录失败计数分开，避免互相锁死。
fn step_up_key(user: &User) -> String {
    format!("stepup:{}", user.email)
}

/// 校验当前密码，并按 (来源地址, 账号) 限速。
///
/// 用于修改邮箱、修改密码与 step-up 验证；无密码账号返回引导信息，
/// 同时消耗一次等价 PBKDF2，避免按响应时间判断账号是否设置过密码。
pub async fn verify_current_password(
    limiter: &AttemptLimiter,
    ip: Option<&str>,
    user: &User,
    password: &str,
) -> Result<(), AppError> {
    let key = step_up_key(user);
    let wait = limiter.remaining_wait(ip, &key);
    if wait > 0 {
        return Err(AppError::rate_limited(
            format!("验证过于频繁，请 {wait} 秒后再试"),
            wait,
        ));
    }

    let Some(stored) = user.password_hash.as_deref() else {
        burn_password_async(password).await;
        return Err(AppError::bad_request(
            "该账号未设置密码，请先设置密码或重新登录验证身份",
        ));
    };
    if !verify_password_async(password, stored).await {
        limiter.record_failure(ip, &key);
        return Err(AppError::bad_request("当前密码错误"));
    }
    limiter.reset(ip, &key);
    Ok(())
}

/// 个人资料：修改邮箱。
///
/// 账号已有密码时必须校验当前密码与新地址验证码；无密码账号（仅 OAuth 创建）
/// 没有可验凭据，不允许直接改邮箱，须先通过「设置密码」流程补齐密码。
/// 成功后吊销其他会话，避免凭据泄露时旧设备仍以新邮箱维持登录。
#[allow(clippy::too_many_arguments)]
pub async fn update_profile_email(
    pool: &MySqlPool,
    limiter: &AttemptLimiter,
    user: &User,
    email: &str,
    current_password: &str,
    email_code: &str,
    keep_token: &str,
    ip: Option<&str>,
) -> Result<User, AppError> {
    let email = normalize_email(email);
    validate_email(&email)?;
    if email == user.email {
        return Err(AppError::validation("新邮箱不能与当前邮箱相同"));
    }

    verify_current_password(limiter, ip, user, current_password).await?;
    if queries::users::email_taken(pool, &email, Some(user.id)).await? {
        return Err(AppError::conflict("该邮箱已被使用"));
    }
    if email_code.is_empty() {
        return Err(AppError::bad_request("请填写邮箱验证码"));
    }
    if !email_codes::verify_code(pool, &email, email_codes::PURPOSE_CHANGE_EMAIL, email_code)
        .await?
    {
        return Err(AppError::bad_request("邮箱验证码错误或已过期"));
    }

    queries::users::update_email(pool, user.id, &email)
        .await
        .map_err(map_email_duplicate)?;
    revoke_other_sessions(pool, user.id, keep_token).await?;

    let mut updated = user.clone();
    updated.email = email;
    Ok(updated)
}

/// 无密码账号设置首个密码依赖邮箱验证码；邮件服务未配置时拒绝。
///
/// 无密码账号（仅 OAuth 创建）没有可校验的旧密码，设置密码等同新增登录凭据；
/// 若邮件服务未配置就无法完成验证码验证，必须明确拒绝而不能直接写入密码。
fn ensure_mail_configured_for_password(settings: &RuntimeSettings) -> Result<(), AppError> {
    if mail::is_configured(settings) {
        Ok(())
    } else {
        Err(AppError::configuration(
            "邮件服务未配置，无法通过邮箱验证码设置密码；请先在系统设置中配置 SMTP",
        ))
    }
}

/// 修改密码（个人中心）。
///
/// - 已有密码：必须验证当前密码，且新密码不能与当前密码相同；
/// - 无密码且邮件已配置：必须提供 `set_password` 邮箱验证码；
/// - 无密码且邮件未配置：拒绝设置密码并提示先配置邮件服务；
/// - 成功后撤销除当前会话外的其他会话。
#[allow(clippy::too_many_arguments)]
pub async fn change_password(
    pool: &MySqlPool,
    limiter: &AttemptLimiter,
    settings: &RuntimeSettings,
    user: &User,
    current_password: &str,
    new_password: &str,
    email_code: &str,
    keep_token: &str,
    ip: Option<&str>,
) -> Result<(), AppError> {
    validate_password(new_password)?;

    if let Some(stored) = user.password_hash.as_deref() {
        verify_current_password(limiter, ip, user, current_password).await?;
        if verify_password_async(new_password, stored).await {
            return Err(AppError::bad_request("新密码不能与当前密码相同"));
        }
    } else {
        ensure_mail_configured_for_password(settings)?;
        if email_code.is_empty() {
            return Err(AppError::bad_request("请填写邮箱验证码"));
        }
        if !email_codes::verify_code(
            pool,
            &user.email,
            email_codes::PURPOSE_SET_PASSWORD,
            email_code,
        )
        .await?
        {
            return Err(AppError::bad_request("邮箱验证码错误或已过期"));
        }
    }

    let password_hash = hash_password_async(new_password).await?;
    queries::users::update_password_hash(pool, user.id, &password_hash).await?;
    revoke_other_sessions(pool, user.id, keep_token).await?;
    Ok(())
}

/// 通过邮箱验证码重置密码；成功后撤销该用户的全部会话。
pub async fn reset_password(
    pool: &MySqlPool,
    settings: &RuntimeSettings,
    email: &str,
    code: &str,
    new_password: &str,
) -> Result<(), AppError> {
    let email = normalize_email(email);
    validate_email(&email)?;
    validate_password(new_password)?;

    if !mail::is_configured(settings) {
        // 配置缺失而非数据库繁忙：用 Configuration 变体表达，同样返回 503。
        return Err(AppError::configuration(
            "邮件服务未配置，无法发送密码重置验证码；请先在系统设置中配置 SMTP",
        ));
    }

    let Some(user) = queries::users::find_by_email(pool, &email).await? else {
        return Err(AppError::bad_request("验证码错误或已过期"));
    };
    if user.status != STATUS_ACTIVE {
        return Err(AppError::bad_request("验证码错误或已过期"));
    }
    if !email_codes::verify_code(pool, &email, email_codes::PURPOSE_RESET_PASSWORD, code).await? {
        return Err(AppError::bad_request("验证码错误或已过期"));
    }

    let password_hash = hash_password_async(new_password).await?;
    queries::users::update_password_hash(pool, user.id, &password_hash).await?;
    revoke_user_sessions(pool, user.id).await?;
    Ok(())
}

/// 唯一索引冲突的分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuplicateKey {
    /// 用户名唯一索引。
    Name,
    /// 其他（邮箱唯一索引兜底）。
    Email,
}

/// 识别唯一索引冲突（SQLSTATE 23000）。
///
/// MySQL 8 的错误信息形如
/// `Duplicate entry 'x' for key 'users.uq_users_name_lower'`；
/// 按索引名判定，不匹配时按邮箱兜底。
fn duplicate_key(err: &sqlx::Error) -> Option<DuplicateKey> {
    let sqlx::Error::Database(db_err) = err else {
        return None;
    };
    if !db_err.is_unique_violation() {
        return None;
    }
    let message = db_err.message().to_ascii_lowercase();
    // 未匹配到已知索引名时按邮箱兜底，与下方注册映射的判定顺序一致。
    if message.contains("uq_users_name_lower") {
        Some(DuplicateKey::Name)
    } else {
        Some(DuplicateKey::Email)
    }
}

/// 注册时的冲突映射：用户名优先判断，其余按邮箱已注册。
fn map_register_duplicate(err: sqlx::Error) -> AppError {
    match duplicate_key(&err) {
        Some(DuplicateKey::Name) => AppError::conflict("该用户名已被使用"),
        Some(DuplicateKey::Email) => AppError::conflict("该邮箱已注册"),
        None => AppError::from(err),
    }
}

/// 用户名更新的冲突映射。
fn map_name_duplicate(err: sqlx::Error) -> AppError {
    if duplicate_key(&err).is_some() {
        AppError::conflict("该用户名已被使用")
    } else {
        AppError::from(err)
    }
}

/// 邮箱更新的冲突映射。
fn map_email_duplicate(err: sqlx::Error) -> AppError {
    if duplicate_key(&err).is_some() {
        AppError::conflict("该邮箱已被使用")
    } else {
        AppError::from(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError;

    fn settings(values: serde_json::Value) -> RuntimeSettings {
        let mut settings = RuntimeSettings::new(None);
        let object = values.as_object().unwrap();
        let values = settings.validate(object).unwrap();
        settings.apply(&values);
        settings
    }

    #[test]
    fn initial_password_requires_mail_configuration() {
        let unconfigured = settings(serde_json::json!({}));
        let err = ensure_mail_configured_for_password(&unconfigured).unwrap_err();
        assert_eq!(
            err.status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(err.detail().contains("邮件服务未配置"), "{}", err.detail());

        let configured = settings(serde_json::json!({
            "smtp_host": "smtp.example.com",
            "smtp_from": "noreply@example.com",
        }));
        assert!(ensure_mail_configured_for_password(&configured).is_ok());
    }

    fn sample_user(role: &str, status: &str) -> User {
        User {
            id: 1,
            email: "alice@example.com".to_string(),
            name: "alice".to_string(),
            password_hash: None,
            role: role.to_string(),
            status: status.to_string(),
            last_login_at: None,
            created_at: Utc::now().naive_utc(),
        }
    }

    #[test]
    fn normalize_email_trims_and_lowercases() {
        assert_eq!(normalize_email("  Alice@Example.COM "), "alice@example.com");
        assert_eq!(normalize_email(""), "");
    }

    #[test]
    fn email_format_rejects_bad_addresses() {
        for valid in [
            "bob@example.com",
            "a.b+c@sub.example.com",
            "user.name@example.org",
            "a@.b.c",
        ] {
            assert!(is_valid_email(valid), "{valid} 应被接受");
        }
        for invalid in [
            "",
            "a",
            "a@b",
            "a@b.",
            "a@.b",
            "@b.co",
            "a b@example.com",
            "a@b co",
            "a@@b.co",
            "bob@example.com\nx",
        ] {
            assert!(!is_valid_email(invalid), "{invalid} 应被拒绝");
        }
    }

    #[test]
    fn validate_email_reports_chinese_message() {
        assert_eq!(
            validate_email("not-an-email").unwrap_err().detail(),
            "邮箱格式非法"
        );
        let too_long = format!("{}@example.com", "a".repeat(EMAIL_MAX));
        assert_eq!(
            validate_email(&too_long).unwrap_err().detail(),
            "邮箱最长 255 个字符"
        );
        assert!(validate_email("alice@example.com").is_ok());
    }

    #[test]
    fn password_length_boundaries() {
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password(&"x".repeat(PASSWORD_MAX)).is_ok());
        assert!(validate_password("1234567").is_err());
        assert!(validate_password(&"x".repeat(PASSWORD_MAX + 1)).is_err());
        // 按字符计数
        assert!(validate_password(&"密".repeat(PASSWORD_MIN)).is_ok());
    }

    #[test]
    fn name_validation_trims_and_caps() {
        assert_eq!(validate_name("  alice  ").unwrap(), "alice");
        assert_eq!(validate_name("   ").unwrap_err().detail(), "用户名不能为空");
        assert_eq!(validate_name("").unwrap_err().detail(), "用户名不能为空");
        let too_long = "a".repeat(NAME_MAX + 1);
        assert!(validate_name(&too_long).is_err());
        assert_eq!(
            validate_name(&"a".repeat(NAME_MAX)).unwrap().len(),
            NAME_MAX
        );
        // 零宽空格与 RTL 覆盖符在界面上不可见，只能用于仿冒显示名。
        assert_eq!(
            validate_name("admin\u{200B}").unwrap_err().detail(),
            "用户名不能包含不可见格式字符"
        );
        assert_eq!(
            validate_name("ali\u{202E}ce").unwrap_err().detail(),
            "用户名不能包含不可见格式字符"
        );
        assert!(validate_name("张三·李四").is_ok());
    }

    #[test]
    fn suffixed_name_keeps_total_length() {
        assert_eq!(suffixed_name("alice", 2), "alice-2");
        assert_eq!(suffixed_name("alice", 10), "alice-10");
        let base = "x".repeat(NAME_MAX);
        let candidate = suffixed_name(&base, 2);
        assert_eq!(candidate.chars().count(), NAME_MAX);
        assert!(candidate.ends_with("-2"));
        let candidate = suffixed_name(&base, 1_000);
        assert_eq!(candidate.chars().count(), NAME_MAX);
        assert!(candidate.ends_with("-1000"));
    }

    #[test]
    fn role_permissions_require_role_and_active_status() {
        let owner = sample_user(ROLE_OWNER, STATUS_ACTIVE);
        assert!(is_owner(&owner));
        assert!(is_admin_or_owner(&owner));
        assert!(require_admin(&owner).is_ok());
        assert!(require_owner(&owner).is_ok());

        let admin = sample_user(ROLE_ADMIN, STATUS_ACTIVE);
        assert!(!is_owner(&admin));
        assert!(is_admin_or_owner(&admin));
        assert!(require_admin(&admin).is_ok());
        assert_eq!(
            require_owner(&admin).unwrap_err().detail(),
            "仅所有者可操作"
        );

        let normal = sample_user(ROLE_USER, STATUS_ACTIVE);
        assert!(!is_owner(&normal));
        assert!(!is_admin_or_owner(&normal));
        assert_eq!(
            require_admin(&normal).unwrap_err().detail(),
            "仅管理员可操作"
        );
        assert_eq!(
            require_owner(&normal).unwrap_err().detail(),
            "仅所有者可操作"
        );

        for role in [ROLE_OWNER, ROLE_ADMIN] {
            let disabled = sample_user(role, STATUS_DISABLED);
            assert_eq!(require_admin(&disabled).unwrap_err().detail(), "账号已停用");
            assert_eq!(require_owner(&disabled).unwrap_err().detail(), "账号已停用");
        }
    }
}
