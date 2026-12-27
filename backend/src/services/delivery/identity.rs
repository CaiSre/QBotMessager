//! 投递身份深模块：投递账号、逻辑接收人、绑定与 provider 身份生命周期。
//!
//! 所有写操作在这里统一完成 owner 校验、事务边界、QQ/微信凭据加密、引用检查
//! 与令牌缓存失效；HTTP 与 QQ 回调只做协议映射。凭据与平台身份明文不进入
//! 日志或响应。

use chrono::{Duration as ChronoDuration, NaiveDateTime, Utc};
use serde_json::json;
use sqlx::MySqlPool;

use crate::crypto::{decrypt_secret, encrypt_secret, hash_token, mask_secret, mask_stored_secret};
use crate::db::models::{
    ACCOUNT_PROVIDER_QQ, ACCOUNT_PROVIDER_WECHAT_ILINK, DeliveryAccount, QqAccount, Recipient,
    RecipientBindSession, RecipientBinding, User, WechatIlinkAccount, WechatLoginSession,
};
use crate::db::queries;
use crate::error::AppError;
use crate::services::audit::{self, AuditEntry};
use crate::services::users;
use crate::services::wechat::binding::{BIND_CODE_TTL_SECONDS, BindCode, MAX_UNUSED_BIND_CODES};
use crate::services::wechat::client::{
    ApiBase, BotToken, ClientSettings, DEFAULT_API_BASE, LoginQrStatus, UserId, WechatClient,
    WechatErrorKind,
};
use crate::services::wechat::login::LOGIN_SESSION_TTL_SECONDS;
use crate::services::wechat::{LoginCredentials, WechatAccountError, WechatAccountService};
use crate::state::AppState;

const ACCOUNT_NAME_MAX: usize = 128;
const APPID_MAX: usize = 128;
const SECRET_MAX: usize = 512;
const RECIPIENT_NAME_MAX: usize = 128;

/// 调用者及其审计上下文。
#[derive(Debug, Clone, Copy)]
pub struct IdentityActor<'a> {
    /// 当前登录用户。
    pub user: &'a User,
    /// 客户端 IP。
    pub ip: Option<&'a str>,
}

/// 创建投递账号的输入。
#[derive(Debug, Clone)]
pub struct NewAccount<'a> {
    /// 账号名称。
    pub name: &'a str,
    /// `qq` / `wechat_ilink`；缺省为 `qq`。
    pub provider: Option<&'a str>,
    /// 是否启用。
    pub enabled: bool,
    /// QQ AppID。
    pub qq_appid: Option<&'a str>,
    /// QQ AppSecret 明文。
    pub qq_app_secret: Option<&'a str>,
    /// QQ 接口主机。
    pub qq_host: Option<&'a str>,
}

/// 修改投递账号的输入；`None` 表示保持原值。
#[derive(Debug, Clone, Default)]
pub struct AccountPatch<'a> {
    /// 账号名称。
    pub name: Option<&'a str>,
    /// 是否启用。
    pub enabled: Option<bool>,
    /// QQ AppID。
    pub qq_appid: Option<&'a str>,
    /// QQ AppSecret 明文。
    pub qq_app_secret: Option<&'a str>,
    /// QQ 接口主机。
    pub qq_host: Option<&'a str>,
}

/// 投递账号及其 provider 详情；敏感字段只包含掩码。
#[derive(Debug, Clone)]
pub struct AccountDetails {
    /// 通用账号。
    pub account: DeliveryAccount,
    /// 所有者邮箱。
    pub owner_email: String,
    /// 所有者名称。
    pub owner_name: String,
    /// 派生状态：`active` / `disabled` / `pending_login` / `login_expired`。
    pub status: String,
    /// 微信登录状态。
    pub login_status: Option<String>,
    /// QQ AppID。
    pub qq_appid: Option<String>,
    /// QQ AppSecret 掩码。
    pub qq_app_secret_masked: Option<String>,
    /// QQ 接口主机。
    pub qq_host: Option<String>,
    /// 是否存在凭据。
    pub has_secret: bool,
    /// 微信机器人标识。
    pub ilink_bot_id: Option<String>,
    /// 微信扫码者 ID 掩码。
    pub ilink_user_id_masked: Option<String>,
    /// 微信 API 基地址。
    pub base_url: Option<String>,
    /// 微信 poller 状态。
    pub poller_status: Option<String>,
    /// 最近轮询时间。
    pub last_poll_at: Option<NaiveDateTime>,
    /// 最近成功轮询时间。
    pub last_success_poll_at: Option<NaiveDateTime>,
    /// 登录失效时间。
    pub login_expired_at: Option<NaiveDateTime>,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 接收人绑定及其展示信息。
#[derive(Debug, Clone)]
pub struct BindingDetails {
    /// 绑定行。
    pub binding: RecipientBinding,
    /// 投递账号名称。
    pub account_name: Option<String>,
    /// 平台身份掩码。
    pub platform_user_id_masked: String,
    /// 微信上下文 token 状态。
    pub token_state: Option<&'static str>,
    /// 微信上下文预计失效时间。
    pub context_expires_at: Option<NaiveDateTime>,
}

/// 逻辑接收人及其绑定。
#[derive(Debug, Clone)]
pub struct RecipientDetails {
    /// 接收人行。
    pub recipient: Recipient,
    /// 所有者邮箱。
    pub owner_email: String,
    /// 所有者名称。
    pub owner_name: String,
    /// 绑定明细。
    pub bindings: Vec<BindingDetails>,
}

/// 新签发的一次性绑定会话。
#[derive(Debug, Clone)]
pub struct IssuedBindingSession {
    /// 会话主键。
    pub session_id: i64,
    /// 接收人。
    pub recipient_id: i64,
    /// 规范化 provider。
    pub provider: &'static str,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
    /// 只展示一次的绑定码明文。
    pub code: String,
    /// QQ 扫码链接。
    pub url: Option<String>,
}

/// 绑定会话查询结果。
#[derive(Debug, Clone)]
pub struct BindingSessionDetails {
    /// 会话行。
    pub session: RecipientBindSession,
    /// 已完成的绑定。
    pub binding: Option<BindingDetails>,
    /// 已绑定平台身份的掩码。
    pub platform_user_id_masked: Option<String>,
}

/// 微信扫码登录会话及关联账号。
#[derive(Debug, Clone)]
pub struct WechatLoginDetails {
    /// 登录会话。
    pub session: WechatLoginSession,
    /// 关联投递账号。
    pub account: Option<AccountDetails>,
}

/// 绑定码消费结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientBindOutcome {
    /// 首次绑定成功。
    Bound {
        /// 新绑定主键。
        binding_id: i64,
    },
    /// 同一绑定码重试，返回已有绑定。
    AlreadyBound {
        /// 已有绑定主键。
        binding_id: i64,
    },
    /// 绑定码不存在、跨账号或已过期。
    Unavailable,
    /// 平台身份已绑定其他接收人。
    Conflict,
}

/// 按 AppID 查询启用的 QQ 投递账号，供 QQ 回调验签与路由。
pub async fn enabled_qq_accounts_by_app_id(
    pool: &MySqlPool,
    app_id: &str,
) -> Result<Vec<(QqAccount, DeliveryAccount)>, sqlx::Error> {
    queries::qq_accounts::find_enabled_by_appid_with_owner(pool, app_id).await
}

/// 按机器人标识查询微信投递账号配置。
pub async fn wechat_account_by_bot_id(
    pool: &MySqlPool,
    ilink_bot_id: &str,
) -> Result<Option<WechatIlinkAccount>, sqlx::Error> {
    queries::wechat_ilink_accounts::find_by_bot_id(pool, ilink_bot_id).await
}

// --------------------------------------------------------------------- 账号

/// 列出当前用户可访问的投递账号。
pub async fn list_accounts(
    state: &AppState,
    actor: &User,
) -> Result<Vec<AccountDetails>, AppError> {
    let owner = if users::is_admin_or_owner(actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::delivery_accounts::list_with_owner(&state.pool, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for (account, email, name) in rows {
        items.push(load_account_details(state, account, email, name).await?);
    }
    Ok(items)
}

/// 创建投递账号，原子写入 provider 凭据与审计。
pub async fn create_account(
    state: &AppState,
    ctx: IdentityActor<'_>,
    input: NewAccount<'_>,
) -> Result<AccountDetails, AppError> {
    let name = normalize_name("账号名称", input.name, ACCOUNT_NAME_MAX)?;
    let provider = input
        .provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(ACCOUNT_PROVIDER_QQ);
    if !matches!(
        provider,
        ACCOUNT_PROVIDER_QQ | ACCOUNT_PROVIDER_WECHAT_ILINK
    ) {
        return Err(AppError::validation(
            "投递账号类型仅支持 qq 或 wechat_ilink",
        ));
    }

    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, ctx.user.id).await?;
    if queries::delivery_accounts::name_taken(&mut *tx, ctx.user.id, name, None).await? {
        return Err(AppError::conflict("账号名称已存在"));
    }

    let (qq_appid, qq_secret, qq_host) = if provider == ACCOUNT_PROVIDER_QQ {
        let appid =
            non_empty(input.qq_appid).ok_or_else(|| AppError::validation("QQ AppID 不能为空"))?;
        ensure_max("QQ AppID", appid, APPID_MAX)?;
        let secret = non_empty(input.qq_app_secret)
            .ok_or_else(|| AppError::validation("QQ AppSecret 不能为空"))?;
        ensure_max("QQ AppSecret", secret, SECRET_MAX)?;
        if queries::qq_accounts::app_id_taken(&mut *tx, ctx.user.id, appid, None).await? {
            return Err(AppError::conflict("该 AppID 已绑定到您的其他投递账号"));
        }
        let host = validate_qq_host(
            input.qq_host.unwrap_or_default(),
            &state.config.qq_allowed_hosts,
        )?;
        (
            Some(appid.to_string()),
            Some(encrypt_secret(
                secret,
                state.config.app_secret_key.as_deref(),
            )),
            Some(host),
        )
    } else {
        if non_empty(input.qq_appid).is_some() {
            return Err(AppError::validation("微信账号不能设置 QQ AppID"));
        }
        (None, None, None)
    };

    let account_id = queries::delivery_accounts::insert(
        &mut *tx,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id: ctx.user.id,
            name,
            provider,
            enabled: input.enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
    if let (Some(appid), Some(secret), Some(host)) = (
        qq_appid.as_deref(),
        qq_secret.as_deref(),
        qq_host.as_deref(),
    ) {
        queries::qq_accounts::insert(
            &mut *tx,
            &queries::qq_accounts::NewQqAccount {
                delivery_account_id: account_id,
                qq_appid: appid,
                qq_app_secret: secret,
                qq_host: host,
                created_at: now,
                updated_at: now,
            },
        )
        .await?;
    }
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "delivery_account.create",
        "delivery_account",
        Some(account_id.to_string()),
        Some(json!({"provider": provider})),
    )
    .await;

    let account = require_account(state, account_id).await?;
    let (email, owner_name) = owner_labels(state, account.owner_user_id).await?;
    load_account_details(state, account, email, owner_name).await
}

/// 修改投递账号；凭据变化后失效 QQ token 缓存。
pub async fn update_account(
    state: &AppState,
    ctx: IdentityActor<'_>,
    account_id: i64,
    input: AccountPatch<'_>,
) -> Result<AccountDetails, AppError> {
    let account = owned_account(state, ctx.user, account_id).await?;
    let name = match input.name {
        Some(value) => normalize_name("账号名称", value, ACCOUNT_NAME_MAX)?.to_string(),
        None => account.name.clone(),
    };
    let enabled = input.enabled.unwrap_or(account.enabled);
    let now = Utc::now().naive_utc();
    let mut credential_changed = false;
    let mut old_key = None;

    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, account.owner_user_id).await?;
    if name != account.name
        && queries::delivery_accounts::name_taken(
            &mut *tx,
            account.owner_user_id,
            &name,
            Some(account.id),
        )
        .await?
    {
        return Err(AppError::conflict("账号名称已存在"));
    }
    queries::delivery_accounts::update_name_enabled(&mut *tx, account.id, &name, enabled, now)
        .await?;

    if account.provider == ACCOUNT_PROVIDER_QQ {
        let existing = queries::qq_accounts::find_by_delivery_account_id(&mut *tx, account.id)
            .await?
            .ok_or_else(|| AppError::not_found("QQ 账号配置不存在"))?;
        let appid = non_empty(input.qq_appid).unwrap_or(&existing.qq_appid);
        ensure_max("QQ AppID", appid, APPID_MAX)?;
        let host = match input.qq_host {
            Some(value) => validate_qq_host(value, &state.config.qq_allowed_hosts)?,
            None => existing.qq_host.clone(),
        };
        let secret = match non_empty(input.qq_app_secret) {
            Some(value) => {
                ensure_max("QQ AppSecret", value, SECRET_MAX)?;
                encrypt_secret(value, state.config.app_secret_key.as_deref())
            }
            None => existing.qq_app_secret.clone(),
        };
        if queries::qq_accounts::app_id_taken(
            &mut *tx,
            account.owner_user_id,
            appid,
            Some(account.id),
        )
        .await?
        {
            return Err(AppError::conflict("该 AppID 已绑定到您的其他投递账号"));
        }
        credential_changed = appid != existing.qq_appid
            || host != existing.qq_host
            || secret != existing.qq_app_secret;
        old_key = Some(crate::services::qq::account_key(
            &existing.qq_host,
            &existing.qq_appid,
        ));
        queries::qq_accounts::update(&mut *tx, account.id, appid, &secret, &host, now).await?;
    }
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "delivery_account.update",
        "delivery_account",
        Some(account.id.to_string()),
        Some(json!({"fields": ["name", "enabled"]})),
    )
    .await;

    if credential_changed && let Some(key) = old_key {
        state.qq.invalidate(&key);
    }
    let account = require_account(state, account.id).await?;
    let (email, owner_name) = owner_labels(state, account.owner_user_id).await?;
    load_account_details(state, account, email, owner_name).await
}

/// 删除未被通道引用的投递账号，并清理历史平台标识与凭据缓存。
pub async fn delete_account(
    state: &AppState,
    ctx: IdentityActor<'_>,
    account_id: i64,
) -> Result<(), AppError> {
    let account = owned_account(state, ctx.user, account_id).await?;
    let channels =
        queries::channel_destinations::channel_refs_for_account(&state.pool, account.id).await?;
    if !channels.is_empty() {
        let references = channels
            .iter()
            .map(|(id, hook_type, push_source)| {
                if push_source.is_empty() {
                    format!("#{id} {hook_type}")
                } else {
                    format!("#{id} {hook_type}（{push_source}）")
                }
            })
            .collect::<Vec<_>>()
            .join("、");
        return Err(AppError::conflict(format!(
            "账号仍被通道引用：{references}。请先调整通道配置"
        )));
    }

    let qq_key = if account.provider == ACCOUNT_PROVIDER_QQ {
        queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await?
            .map(|qq| crate::services::qq::account_key(&qq.qq_host, &qq.qq_appid))
    } else {
        None
    };

    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE wechat_pending_outbox p \
         JOIN recipient_bindings b ON b.id = p.recipient_binding_id \
         SET p.status = 'cancelled', p.cancel_reason = 'account_deleted', \
             p.completed_at = ?, p.updated_at = ? \
         WHERE b.delivery_account_id = ? AND p.status = 'pending'",
    )
    .bind(now)
    .bind(now)
    .bind(account.id)
    .execute(&mut *tx)
    .await?;
    super::deidentify::deidentify_account_history(&mut tx, account.id, now).await?;
    queries::delivery_accounts::delete(&mut *tx, account.id).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "delivery_account.delete",
        "delivery_account",
        Some(account.id.to_string()),
        Some(json!({"provider": account.provider})),
    )
    .await;

    state.wechat.stop_account(account.id).await;
    if let Some(key) = qq_key {
        state.qq.invalidate(&key);
    }
    Ok(())
}

/// 按主键加载账号及 provider 详情，不做 owner 校验。
pub async fn account_details(
    state: &AppState,
    account_id: i64,
) -> Result<Option<AccountDetails>, AppError> {
    let Some(account) = queries::delivery_accounts::find_by_id(&state.pool, account_id).await?
    else {
        return Ok(None);
    };
    let (email, owner_name) = owner_labels(state, account.owner_user_id).await?;
    Ok(Some(
        load_account_details(state, account, email, owner_name).await?,
    ))
}

/// 读取当前用户可访问的投递账号。
pub async fn owned_account(
    state: &AppState,
    actor: &User,
    account_id: i64,
) -> Result<DeliveryAccount, AppError> {
    let Some(account) = queries::delivery_accounts::find_by_id(&state.pool, account_id).await?
    else {
        return Err(AppError::not_found("投递账号不存在"));
    };
    if account.owner_user_id != actor.id && !users::is_admin_or_owner(actor) {
        return Err(AppError::not_found("投递账号不存在"));
    }
    Ok(account)
}

async fn require_account(state: &AppState, id: i64) -> Result<DeliveryAccount, AppError> {
    queries::delivery_accounts::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("投递账号不存在"))
}

async fn load_account_details(
    state: &AppState,
    account: DeliveryAccount,
    owner_email: String,
    owner_name: String,
) -> Result<AccountDetails, AppError> {
    let mut details = AccountDetails {
        account: account.clone(),
        owner_email,
        owner_name,
        status: if account.enabled {
            "active"
        } else {
            "disabled"
        }
        .to_string(),
        login_status: None,
        qq_appid: None,
        qq_app_secret_masked: None,
        qq_host: None,
        has_secret: false,
        ilink_bot_id: None,
        ilink_user_id_masked: None,
        base_url: None,
        poller_status: None,
        last_poll_at: None,
        last_success_poll_at: None,
        login_expired_at: None,
        updated_at: account.updated_at,
    };
    if account.provider == ACCOUNT_PROVIDER_QQ {
        if let Some(qq) =
            queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id).await?
        {
            details.has_secret = !qq.qq_app_secret.is_empty();
            details.qq_app_secret_masked = Some(mask_stored_secret(&qq.qq_app_secret));
            details.qq_appid = Some(qq.qq_appid);
            details.qq_host = Some(qq.qq_host);
        }
        return Ok(details);
    }

    if let Some(wechat) =
        queries::wechat_ilink_accounts::find_by_delivery_account_id(&state.pool, account.id).await?
    {
        let login_state = wechat.login_state.clone();
        details.has_secret = !wechat.bot_token.is_empty();
        details.status = if !account.enabled {
            "disabled".to_string()
        } else if login_state == "login_expired" {
            "login_expired".to_string()
        } else if login_state == "active" {
            "active".to_string()
        } else {
            "pending_login".to_string()
        };
        details.login_status = Some(login_state.clone());
        details.ilink_bot_id = Some(wechat.ilink_bot_id);
        details.ilink_user_id_masked = wechat.ilink_user_id.as_deref().map(|value| {
            decrypt_secret(value, state.config.app_secret_key.as_deref())
                .map(|plain| mask_secret(&plain))
                .unwrap_or_else(|_| "********".to_string())
        });
        details.base_url = Some(wechat.base_url);
        details.poller_status = Some(wechat.poller_state);
        details.last_poll_at = Some(wechat.updated_at);
        details.last_success_poll_at = wechat.last_success_poll_at;
        if login_state == "login_expired" {
            details.login_expired_at = Some(wechat.updated_at);
        }
        details.updated_at = wechat.updated_at;
    } else {
        details.status = if account.enabled {
            "pending_login".to_string()
        } else {
            "disabled".to_string()
        };
        details.login_status = Some("inactive".to_string());
    }
    Ok(details)
}

// ------------------------------------------------------------------ 微信登录

/// 为微信投递账号发起扫码登录。
pub async fn start_wechat_login(
    state: &AppState,
    ctx: IdentityActor<'_>,
    account_id: i64,
) -> Result<WechatLoginDetails, AppError> {
    let account = owned_account(state, ctx.user, account_id).await?;
    if account.provider != ACCOUNT_PROVIDER_WECHAT_ILINK {
        return Err(AppError::bad_request("只有微信 iLink 账号支持扫码登录"));
    }
    if !account.enabled {
        return Err(AppError::conflict("请先启用该投递账号"));
    }
    let client = wechat_client(state);
    let api = ApiBase::parse(DEFAULT_API_BASE)
        .map_err(|err| AppError::configuration(format!("微信 API 地址不可用：{err}")))?;
    let now = Utc::now();
    let qr = client
        .fetch_login_qrcode(&api)
        .await
        .map_err(|_| AppError::ExternalService("获取微信登录二维码失败".to_string()))?;
    let session_id = queries::wechat_login_sessions::insert(
        &state.pool,
        &queries::wechat_login_sessions::NewWechatLoginSession {
            owner_user_id: account.owner_user_id,
            delivery_account_id: account.id,
            qrcode: &qr.qrcode,
            qrcode_url: Some(&qr.image_content),
            status: "wait",
            base_url: api.as_str(),
            created_at: now.naive_utc(),
            updated_at: now.naive_utc(),
            expires_at: (now + ChronoDuration::seconds(LOGIN_SESSION_TTL_SECONDS)).naive_utc(),
        },
    )
    .await?;
    audit::record_audit_best_effort(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(ctx.user.id),
            action: "delivery_account.wechat_login",
            target_type: Some("delivery_account"),
            target_id: Some(account.id.to_string()),
            detail: Some(json!({"session_id": session_id})),
            ip: ctx.ip,
        },
    )
    .await;
    let session = require_login_session(state, session_id).await?;
    wechat_login_details(state, session).await
}

/// 读取并推进一个微信登录会话。
pub async fn get_wechat_login(
    state: &AppState,
    actor: &User,
    session_id: i64,
) -> Result<WechatLoginDetails, AppError> {
    let session = owned_login_session(state, actor, session_id).await?;
    let session = poll_login_session(state, session, None).await?;
    wechat_login_details(state, session).await
}

/// 提交微信登录验证码并继续轮询。
pub async fn submit_wechat_verify_code(
    state: &AppState,
    actor: &User,
    session_id: i64,
    verify_code: &str,
) -> Result<WechatLoginDetails, AppError> {
    let session = owned_login_session(state, actor, session_id).await?;
    if session.status != "need_verifycode" {
        return Err(AppError::conflict("当前登录会话不接受验证码"));
    }
    let code = verify_code.trim();
    if !(4..=12).contains(&code.len()) || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AppError::validation("验证码必须是 4 到 12 位数字"));
    }
    let session = poll_login_session(state, session, Some(code)).await?;
    wechat_login_details(state, session).await
}

fn wechat_client(state: &AppState) -> WechatClient {
    let settings = ClientSettings::from_setting(state.settings().wechat_ilink_channel_version());
    WechatClient::new(state.http.clone(), state.wechat_http.clone(), settings)
}

async fn wechat_login_details(
    state: &AppState,
    session: WechatLoginSession,
) -> Result<WechatLoginDetails, AppError> {
    let account = match session.delivery_account_id {
        Some(id) => account_details(state, id).await?,
        None => None,
    };
    Ok(WechatLoginDetails { session, account })
}

async fn poll_login_session(
    state: &AppState,
    session: WechatLoginSession,
    verify_code: Option<&str>,
) -> Result<WechatLoginSession, AppError> {
    let now = Utc::now();
    if terminal_login_status(&session.status) {
        return Ok(session);
    }
    if now.naive_utc() >= session.expires_at {
        queries::wechat_login_sessions::update_poll_state(
            &state.pool,
            session.id,
            "expired",
            &session.qrcode,
            session.qrcode_url.as_deref(),
            session.base_url.as_deref(),
            None,
            session.refresh_count,
            None,
            None,
            now.naive_utc(),
        )
        .await?;
        return require_login_session(state, session.id).await;
    }

    let api_raw = session.base_url.as_deref().unwrap_or(DEFAULT_API_BASE);
    let api = match ApiBase::parse(api_raw) {
        Ok(api) => api,
        Err(_) => {
            return finish_login_error(
                state,
                session,
                "error",
                "login_endpoint_invalid",
                "微信登录地址不在允许的主机列表中",
                now.naive_utc(),
            )
            .await;
        }
    };
    let client = wechat_client(state);
    let poll = match client
        .poll_login_status(&api, &session.qrcode, verify_code)
        .await
    {
        Ok(poll) => poll,
        Err(error) => {
            let message = if error.message.trim().is_empty() {
                "微信登录状态查询失败，请稍后继续轮询"
            } else {
                error.message.as_str()
            };
            let code = error
                .code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "wechat_login_error".to_string());
            if matches!(
                error.kind,
                WechatErrorKind::Network
                    | WechatErrorKind::Server
                    | WechatErrorKind::Http
                    | WechatErrorKind::InvalidResponse
            ) {
                update_login_status(
                    state,
                    &session,
                    "wait",
                    None,
                    Some((&code, message)),
                    now.naive_utc(),
                )
                .await?;
                return require_login_session(state, session.id).await;
            }
            return finish_login_error(state, session, "error", &code, message, now.naive_utc())
                .await;
        }
    };

    match poll.status {
        LoginQrStatus::Wait => {
            update_login_status(state, &session, "wait", None, None, now.naive_utc()).await?;
        }
        LoginQrStatus::Scanned => {
            update_login_status(state, &session, "scaned", None, None, now.naive_utc()).await?;
        }
        LoginQrStatus::NeedVerifyCode => {
            update_login_status(
                state,
                &session,
                "need_verifycode",
                None,
                None,
                now.naive_utc(),
            )
            .await?;
        }
        LoginQrStatus::ScannedButRedirect => {
            if let Some(redirect) = poll.redirect_base {
                queries::wechat_login_sessions::update_poll_state(
                    &state.pool,
                    session.id,
                    "scaned_but_redirect",
                    &session.qrcode,
                    session.qrcode_url.as_deref(),
                    Some(redirect.as_str()),
                    Some(redirect.as_str()),
                    session.refresh_count,
                    None,
                    None,
                    now.naive_utc(),
                )
                .await?;
            } else {
                return finish_login_error(
                    state,
                    session,
                    "error",
                    "invalid_redirect",
                    "微信登录重定向地址不合法",
                    now.naive_utc(),
                )
                .await;
            }
        }
        LoginQrStatus::Confirmed => {
            return finish_wechat_login(state, session, poll).await;
        }
        LoginQrStatus::BindedRedirect => {
            if poll.ilink_bot_id.is_some()
                && poll.api_base.is_some()
                && poll.ilink_user_id.is_some()
                && poll.bot_token.is_some()
            {
                return finish_wechat_login(state, session, poll).await;
            }
            return finish_login_error(
                state,
                session,
                "binded_redirect",
                "missing_token",
                "该微信已绑定过机器人，但本次扫码没有返回新的可用 token；账号不会标记为正常",
                now.naive_utc(),
            )
            .await;
        }
        LoginQrStatus::Expired | LoginQrStatus::VerifyCodeBlocked => {
            let terminal = if matches!(poll.status, LoginQrStatus::Expired) {
                "expired"
            } else {
                "verify_code_blocked"
            };
            if session.refresh_count >= 3 {
                update_login_status(state, &session, terminal, None, None, now.naive_utc()).await?;
            } else {
                refresh_wechat_qrcode(state, &session, now.naive_utc()).await?;
            }
        }
        LoginQrStatus::Unknown => {
            update_login_status(state, &session, "wait", None, None, now.naive_utc()).await?;
        }
    }
    require_login_session(state, session.id).await
}

async fn refresh_wechat_qrcode(
    state: &AppState,
    session: &WechatLoginSession,
    now: NaiveDateTime,
) -> Result<(), AppError> {
    let client = wechat_client(state);
    let api = ApiBase::parse(DEFAULT_API_BASE)
        .map_err(|err| AppError::configuration(format!("微信 API 地址不可用：{err}")))?;
    let qr = client
        .fetch_login_qrcode(&api)
        .await
        .map_err(|_| AppError::ExternalService("刷新微信登录二维码失败".to_string()))?;
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        "wait",
        &qr.qrcode,
        Some(&qr.image_content),
        Some(api.as_str()),
        None,
        session.refresh_count + 1,
        None,
        None,
        now,
    )
    .await?;
    Ok(())
}

async fn finish_wechat_login(
    state: &AppState,
    session: WechatLoginSession,
    poll: crate::services::wechat::LoginQrPoll,
) -> Result<WechatLoginSession, AppError> {
    let now = Utc::now();
    let (Some(bot_id), Some(api_base), Some(user_id), Some(token)) = (
        poll.ilink_bot_id.as_deref(),
        poll.api_base.as_ref(),
        poll.ilink_user_id.as_ref(),
        poll.bot_token.as_ref(),
    ) else {
        let status = if matches!(poll.status, LoginQrStatus::BindedRedirect) {
            "binded_redirect"
        } else {
            "error"
        };
        return finish_login_error(
            state,
            session,
            status,
            "missing_credentials",
            "扫码结果缺少可用 token，账号不会标记为正常",
            now.naive_utc(),
        )
        .await;
    };
    let Some(account_id) = session.delivery_account_id else {
        return finish_login_error(
            state,
            session,
            "error",
            "account_missing",
            "登录会话对应的投递账号已被删除",
            now.naive_utc(),
        )
        .await;
    };
    let credentials = LoginCredentials {
        ilink_bot_id: bot_id.to_string(),
        api_base: api_base.clone(),
        ilink_user_id: user_id.clone(),
        bot_token: token.clone(),
    };
    let service =
        WechatAccountService::new(state.pool.clone(), state.config.app_secret_key.clone());
    match service
        .apply_confirmed_login(
            session.owner_user_id,
            Some(account_id),
            &credentials,
            false,
            now,
        )
        .await
    {
        Ok(_) => {}
        Err(WechatAccountError::Database(error)) => return Err(error.into()),
        Err(WechatAccountError::Crypto) => {
            return finish_login_error(
                state,
                session,
                "error",
                "credentials_invalid",
                "微信账号凭据加密失败",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::AccountUnavailable) => {
            return finish_login_error(
                state,
                session,
                "error",
                "account_missing",
                "登录会话对应的投递账号不可用",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::DifferentBot) => {
            return finish_login_error(
                state,
                session,
                "error",
                "bot_already_linked",
                "该微信机器人已绑定其他投递账号，未覆盖原账号",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::OwnerChangeRequiresConfirmation) => {
            let secret_key = state.config.app_secret_key.as_deref();
            let encrypted_user = encrypt_secret(user_id.expose(), secret_key);
            let encrypted_token = encrypt_secret(token.expose(), secret_key);
            queries::wechat_login_sessions::mark_owner_confirmation_pending(
                &state.pool,
                session.id,
                bot_id,
                &encrypted_user,
                &encrypted_token,
                api_base.as_str(),
                "owner_change_requires_confirmation",
                "微信机器人所有者已变化，需要二次确认",
                now.naive_utc(),
            )
            .await?;
            return require_login_session(state, session.id).await;
        }
    }
    finalize_confirmed_login(state, session.id, account_id, &credentials, now.naive_utc()).await
}

/// 确认微信机器人所有者发生变化并完成登录。
///
/// 待确认凭据在扫码成功时已加密保存在登录会话中；只有显式确认后才把账号
/// 所有者更新为登录会话所有者并完成凭据落库。
pub async fn confirm_wechat_owner_change(
    state: &AppState,
    actor: &User,
    session_id: i64,
) -> Result<WechatLoginDetails, AppError> {
    let session = owned_login_session(state, actor, session_id).await?;
    if session.status == "confirmed" {
        return wechat_login_details(state, session).await;
    }
    if session.status != "need_owner_confirm" {
        return Err(AppError::conflict("当前登录会话不需要确认所有者变化"));
    }
    let now = Utc::now();
    if now.naive_utc() >= session.expires_at {
        queries::wechat_login_sessions::update_poll_state(
            &state.pool,
            session.id,
            "expired",
            &session.qrcode,
            session.qrcode_url.as_deref(),
            session.base_url.as_deref(),
            None,
            session.refresh_count,
            Some("expired"),
            Some("登录会话已过期"),
            now.naive_utc(),
        )
        .await?;
        return Err(AppError::conflict("登录会话已过期，请重新获取二维码"));
    }
    let Some(account_id) = session.delivery_account_id else {
        return finish_login_error_details(
            state,
            session,
            "error",
            "account_missing",
            "登录会话对应的投递账号已被删除",
            now.naive_utc(),
        )
        .await;
    };
    let (Some(bot_id), Some(encrypted_user), Some(encrypted_token), Some(base_url)) = (
        session.ilink_bot_id.clone(),
        session.ilink_user_id.clone(),
        session.bot_token.clone(),
        session.base_url.clone(),
    ) else {
        return finish_login_error_details(
            state,
            session,
            "error",
            "credentials_invalid",
            "登录会话缺少待确认凭据",
            now.naive_utc(),
        )
        .await;
    };
    let secret_key = state.config.app_secret_key.as_deref();
    let user_id = decrypt_secret(&encrypted_user, secret_key)
        .ok()
        .and_then(|value| UserId::new(value).ok());
    let token = decrypt_secret(&encrypted_token, secret_key)
        .ok()
        .and_then(|value| BotToken::new(value).ok());
    let (Some(user_id), Some(token)) = (user_id, token) else {
        return finish_login_error_details(
            state,
            session,
            "error",
            "credentials_invalid",
            "微信账号凭据解密失败",
            now.naive_utc(),
        )
        .await;
    };
    let Ok(api_base) = ApiBase::parse(&base_url) else {
        return finish_login_error_details(
            state,
            session,
            "error",
            "login_endpoint_invalid",
            "微信登录地址不在允许的主机列表中",
            now.naive_utc(),
        )
        .await;
    };
    let credentials = LoginCredentials {
        ilink_bot_id: bot_id,
        api_base,
        ilink_user_id: user_id,
        bot_token: token,
    };
    let service =
        WechatAccountService::new(state.pool.clone(), state.config.app_secret_key.clone());
    match service
        .apply_confirmed_login(
            session.owner_user_id,
            Some(account_id),
            &credentials,
            true,
            now,
        )
        .await
    {
        Ok(_) => {}
        Err(WechatAccountError::Database(error)) => return Err(error.into()),
        Err(WechatAccountError::Crypto) => {
            return finish_login_error_details(
                state,
                session,
                "error",
                "credentials_invalid",
                "微信账号凭据加密失败",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::AccountUnavailable) => {
            return finish_login_error_details(
                state,
                session,
                "error",
                "account_missing",
                "登录会话对应的投递账号不可用",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::DifferentBot) => {
            return finish_login_error_details(
                state,
                session,
                "error",
                "bot_already_linked",
                "该微信机器人已绑定其他投递账号，未覆盖原账号",
                now.naive_utc(),
            )
            .await;
        }
        Err(WechatAccountError::OwnerChangeRequiresConfirmation) => {
            return finish_login_error_details(
                state,
                session,
                "error",
                "owner_change_requires_confirmation",
                "微信机器人所有者已变化，需要二次确认",
                now.naive_utc(),
            )
            .await;
        }
    }
    let session =
        finalize_confirmed_login(state, session.id, account_id, &credentials, now.naive_utc())
            .await?;
    wechat_login_details(state, session).await
}

async fn finalize_confirmed_login(
    state: &AppState,
    session_id: i64,
    account_id: i64,
    credentials: &LoginCredentials,
    now: NaiveDateTime,
) -> Result<WechatLoginSession, AppError> {
    // 账号凭据更新后旧 poller 必须立即停止，并由下一次 supervisor 同步按新
    // 凭据 revision 重新启动，避免旧游标/旧 token 的任务继续运行。
    state.wechat.stop_account(account_id).await;
    let secret_key = state.config.app_secret_key.as_deref();
    let encrypted_user = encrypt_secret(credentials.ilink_user_id.expose(), secret_key);
    let encrypted_token = encrypt_secret(credentials.bot_token.expose(), secret_key);
    queries::wechat_login_sessions::mark_confirmed(
        &state.pool,
        session_id,
        account_id,
        "confirmed",
        &credentials.ilink_bot_id,
        Some(&encrypted_user),
        &encrypted_token,
        credentials.api_base.as_str(),
        now,
    )
    .await?;
    require_login_session(state, session_id).await
}

async fn finish_login_error_details(
    state: &AppState,
    session: WechatLoginSession,
    status: &str,
    code: &str,
    message: &str,
    now: NaiveDateTime,
) -> Result<WechatLoginDetails, AppError> {
    let session = finish_login_error(state, session, status, code, message, now).await?;
    wechat_login_details(state, session).await
}

async fn finish_login_error(
    state: &AppState,
    session: WechatLoginSession,
    status: &str,
    code: &str,
    message: &str,
    now: NaiveDateTime,
) -> Result<WechatLoginSession, AppError> {
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        status,
        &session.qrcode,
        session.qrcode_url.as_deref(),
        session.base_url.as_deref(),
        session.pending_base_url.as_deref(),
        session.refresh_count,
        Some(code),
        Some(message),
        now,
    )
    .await?;
    require_login_session(state, session.id).await
}

async fn update_login_status(
    state: &AppState,
    session: &WechatLoginSession,
    status: &str,
    pending_base_url: Option<&str>,
    error: Option<(&str, &str)>,
    now: NaiveDateTime,
) -> Result<(), AppError> {
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        status,
        &session.qrcode,
        session.qrcode_url.as_deref(),
        session.base_url.as_deref(),
        pending_base_url,
        session.refresh_count,
        error.map(|(code, _)| code),
        error.map(|(_, message)| message),
        now,
    )
    .await?;
    Ok(())
}

fn terminal_login_status(status: &str) -> bool {
    matches!(
        status,
        "confirmed"
            | "expired"
            | "verify_code_blocked"
            | "binded_redirect"
            | "login_expired"
            | "need_owner_confirm"
            | "error"
    )
}

async fn owned_login_session(
    state: &AppState,
    actor: &User,
    session_id: i64,
) -> Result<WechatLoginSession, AppError> {
    let Some(session) = queries::wechat_login_sessions::find_by_id(&state.pool, session_id).await?
    else {
        return Err(AppError::not_found("微信登录会话不存在"));
    };
    if session.owner_user_id != actor.id && !users::is_admin_or_owner(actor) {
        return Err(AppError::not_found("微信登录会话不存在"));
    }
    Ok(session)
}

async fn require_login_session(state: &AppState, id: i64) -> Result<WechatLoginSession, AppError> {
    queries::wechat_login_sessions::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("微信登录会话不存在"))
}

// ------------------------------------------------------------------ 接收人

/// 列出当前用户可访问的逻辑接收人。
pub async fn list_recipients(
    state: &AppState,
    actor: &User,
) -> Result<Vec<RecipientDetails>, AppError> {
    let owner = if users::is_admin_or_owner(actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::recipients::list_with_owner(&state.pool, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for (recipient, email, name) in rows {
        items.push(load_recipient_details(state, recipient, email, name).await?);
    }
    Ok(items)
}

/// 创建逻辑接收人。
pub async fn create_recipient(
    state: &AppState,
    ctx: IdentityActor<'_>,
    name: &str,
    enabled: bool,
) -> Result<RecipientDetails, AppError> {
    let name = normalize_name("接收人名称", name, RECIPIENT_NAME_MAX)?;
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, ctx.user.id).await?;
    if queries::recipients::name_taken(&mut *tx, ctx.user.id, name, None).await? {
        return Err(AppError::conflict("接收人名称已存在"));
    }
    let id = queries::recipients::insert(
        &mut *tx,
        &queries::recipients::NewRecipient {
            owner_user_id: ctx.user.id,
            name,
            enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "recipient.create",
        "recipient",
        Some(id.to_string()),
        None,
    )
    .await;
    let recipient = require_recipient(state, id).await?;
    let (email, owner_name) = owner_labels(state, recipient.owner_user_id).await?;
    load_recipient_details(state, recipient, email, owner_name).await
}

/// 修改逻辑接收人。
pub async fn update_recipient(
    state: &AppState,
    ctx: IdentityActor<'_>,
    recipient_id: i64,
    name: Option<&str>,
    enabled: Option<bool>,
) -> Result<RecipientDetails, AppError> {
    let recipient = owned_recipient(state, ctx.user, recipient_id).await?;
    let name = match name {
        Some(value) => normalize_name("接收人名称", value, RECIPIENT_NAME_MAX)?.to_string(),
        None => recipient.name.clone(),
    };
    let enabled = enabled.unwrap_or(recipient.enabled);
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, recipient.owner_user_id).await?;
    if name != recipient.name
        && queries::recipients::name_taken(
            &mut *tx,
            recipient.owner_user_id,
            &name,
            Some(recipient.id),
        )
        .await?
    {
        return Err(AppError::conflict("接收人名称已存在"));
    }
    queries::recipients::update_name_enabled(&mut *tx, recipient.id, &name, enabled, now).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "recipient.update",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({"fields": ["name", "enabled"]})),
    )
    .await;
    let updated = require_recipient(state, recipient.id).await?;
    let (email, owner_name) = owner_labels(state, updated.owner_user_id).await?;
    load_recipient_details(state, updated, email, owner_name).await
}

/// 删除未被通道目标引用的逻辑接收人，并去标识化历史。
pub async fn delete_recipient(
    state: &AppState,
    ctx: IdentityActor<'_>,
    recipient_id: i64,
) -> Result<(), AppError> {
    let recipient = owned_recipient(state, ctx.user, recipient_id).await?;
    let channels =
        queries::channel_targets::channel_refs_for_recipient(&state.pool, recipient.id).await?;
    if !channels.is_empty() {
        let references = channels
            .iter()
            .map(|(id, hook_type, push_source)| {
                if push_source.is_empty() {
                    format!("#{id} {hook_type}")
                } else {
                    format!("#{id} {hook_type}（{push_source}）")
                }
            })
            .collect::<Vec<_>>()
            .join("、");
        return Err(AppError::conflict(format!(
            "接收人仍被通道引用：{references}。请先调整通道配置"
        )));
    }
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    super::deidentify::deidentify_recipient_history(&mut tx, recipient.id, now).await?;
    queries::recipients::delete(&mut *tx, recipient.id).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "recipient.delete",
        "recipient",
        Some(recipient.id.to_string()),
        None,
    )
    .await;
    Ok(())
}

/// 读取当前用户可访问的逻辑接收人。
pub async fn owned_recipient(
    state: &AppState,
    actor: &User,
    recipient_id: i64,
) -> Result<Recipient, AppError> {
    let Some(recipient) = queries::recipients::find_by_id(&state.pool, recipient_id).await? else {
        return Err(AppError::not_found("接收人不存在"));
    };
    if recipient.owner_user_id != actor.id && !users::is_admin_or_owner(actor) {
        return Err(AppError::not_found("接收人不存在"));
    }
    Ok(recipient)
}

async fn require_recipient(state: &AppState, id: i64) -> Result<Recipient, AppError> {
    queries::recipients::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("接收人不存在"))
}

async fn load_recipient_details(
    state: &AppState,
    recipient: Recipient,
    owner_email: String,
    owner_name: String,
) -> Result<RecipientDetails, AppError> {
    let bindings =
        queries::recipient_bindings::list_for_recipient(&state.pool, recipient.id).await?;
    let mut views = Vec::with_capacity(bindings.len());
    for binding in bindings {
        views.push(load_binding_details(state, binding).await?);
    }
    Ok(RecipientDetails {
        recipient,
        owner_email,
        owner_name,
        bindings: views,
    })
}

async fn load_binding_details(
    state: &AppState,
    binding: RecipientBinding,
) -> Result<BindingDetails, AppError> {
    let account =
        queries::delivery_accounts::find_by_id(&state.pool, binding.delivery_account_id).await?;
    let account_name = account.as_ref().map(|account| account.name.clone());
    let masked = decrypt_secret(
        &binding.platform_user_id,
        state.config.app_secret_key.as_deref(),
    )
    .map(|value| mask_secret(&value))
    .unwrap_or_else(|_| "********".to_string());
    let mut token_state = None;
    let mut context_expires_at = None;
    if binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
        let ttl = match queries::wechat_ilink_accounts::find_by_delivery_account_id(
            &state.pool,
            binding.delivery_account_id,
        )
        .await?
        {
            Some(account) => account.context_token_ttl_seconds,
            None => 86_400,
        };
        context_expires_at = binding
            .context_token_captured_at
            .map(|captured| captured + ChronoDuration::seconds(i64::from(ttl)));
        // 平台拒发后要等恢复确认。TTL 只是估算，不能据此停轮询或阻断投递。
        token_state = Some(
            if binding.context_token.is_none() || binding.context_token_hash.is_none() {
                "missing"
            } else if binding.context_token_stale_at.is_some() {
                "stale"
            } else if binding.context_recovery_pending {
                "recovery_pending"
            } else if context_expires_at.is_some_and(|expires| expires <= Utc::now().naive_utc()) {
                "estimated_expired"
            } else {
                "active"
            },
        );
    }
    Ok(BindingDetails {
        binding,
        account_name,
        platform_user_id_masked: masked,
        token_state,
        context_expires_at,
    })
}

// -------------------------------------------------------------------- 绑定

/// 创建一次性接收人绑定会话；QQ 同时生成扫码链接。
pub async fn create_binding_session(
    state: &AppState,
    ctx: IdentityActor<'_>,
    recipient_id: i64,
    provider: &str,
    delivery_account_id: i64,
) -> Result<IssuedBindingSession, AppError> {
    let recipient = owned_recipient(state, ctx.user, recipient_id).await?;
    let provider = binding_provider(provider)?;
    let account = owned_account(state, ctx.user, delivery_account_id).await?;
    ensure_same_owner(&recipient, &account)?;
    if account.provider != provider {
        return Err(AppError::validation("投递账号类型与绑定平台不一致"));
    }
    if !account.enabled {
        return Err(AppError::conflict("投递账号已停用"));
    }
    if provider == ACCOUNT_PROVIDER_WECHAT_ILINK
        && queries::wechat_ilink_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await?
            .is_none_or(|wechat| wechat.login_state != "active")
    {
        return Err(AppError::conflict("微信投递账号尚未完成扫码登录"));
    }

    let qq_link_material = if provider == ACCOUNT_PROVIDER_QQ {
        let qq = queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await?
            .ok_or_else(|| AppError::not_found("QQ 账号配置不存在"))?;
        let secret = decrypt_secret(&qq.qq_app_secret, state.config.app_secret_key.as_deref())
            .map_err(|_| AppError::Internal("QQ AppSecret 解密失败".to_string()))?;
        Some((qq.qq_host, qq.qq_appid, secret))
    } else {
        None
    };

    let now = Utc::now();
    let expires_at = (now + ChronoDuration::seconds(BIND_CODE_TTL_SECONDS)).naive_utc();
    // QQ 回调按 qq_bind 的字符集解析绑定码，生成端必须与解析端一致；
    // 微信仍使用 8 位数字码。
    let (code, code_hash) = if provider == ACCOUNT_PROVIDER_QQ {
        let code = crate::services::qq_bind::generate_code();
        let hash = hash_token(&code);
        (code, hash)
    } else {
        let code = BindCode::generate();
        let hash = code.hash();
        (code.expose().to_string(), hash)
    };
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, recipient.owner_user_id).await?;
    if queries::recipient_bindings::find_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?
    .is_some()
    {
        return Err(AppError::conflict("该接收人在此投递账号下已有绑定"));
    }
    if queries::recipient_bind_sessions::unused_count(
        &mut *tx,
        account.id,
        provider,
        now.naive_utc(),
    )
    .await?
        >= MAX_UNUSED_BIND_CODES as i64
    {
        return Err(AppError::conflict(format!(
            "未使用的绑定码已达到 {MAX_UNUSED_BIND_CODES} 个上限"
        )));
    }
    let session_id = queries::recipient_bind_sessions::insert(
        &mut *tx,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &code_hash,
            created_by: ctx.user.id,
            recipient_id: recipient.id,
            delivery_account_id: account.id,
            provider,
            created_at: now.naive_utc(),
            updated_at: now.naive_utc(),
            expires_at,
        },
    )
    .await?;
    tx.commit().await?;

    let mut url = None;
    if let Some((host, appid, secret)) = qq_link_material {
        let key = crate::services::qq::account_key(&host, &appid);
        let limiter = state.limiters.get(&key);
        match state
            .qq
            .generate_url_link(&key, &host, &appid, &secret, &code, &limiter)
            .await
        {
            Ok(link) => url = Some(link),
            Err(err) => {
                // 绑定码尚未返回给调用方，链接生成失败时回收刚创建的会话，
                // 避免留下用户不可见的 pending 占用配额。
                if let Err(cleanup) =
                    queries::recipient_bind_sessions::delete_pending_by_id(&state.pool, session_id)
                        .await
                {
                    tracing::warn!(
                        error = %cleanup,
                        session_id,
                        "QQ 分享链接生成失败后清理绑定会话失败"
                    );
                }
                return Err(AppError::ExternalService(err.message));
            }
        }
    }
    audit::record_audit_best_effort(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(ctx.user.id),
            action: "recipient.binding_session",
            target_type: Some("recipient"),
            target_id: Some(recipient.id.to_string()),
            detail: Some(json!({
                "provider": provider,
                "delivery_account_id": account.id,
                "session_id": session_id,
            })),
            ip: ctx.ip,
        },
    )
    .await;

    Ok(IssuedBindingSession {
        session_id,
        recipient_id: recipient.id,
        provider,
        delivery_account_id: account.id,
        expires_at,
        code,
        url,
    })
}

/// 读取绑定会话；待处理会话过期时原地标记过期。
pub async fn get_binding_session(
    state: &AppState,
    actor: &User,
    recipient_id: i64,
    session_id: i64,
) -> Result<BindingSessionDetails, AppError> {
    let recipient = owned_recipient(state, actor, recipient_id).await?;
    let Some(mut session) =
        queries::recipient_bind_sessions::find_by_id(&state.pool, session_id).await?
    else {
        return Err(AppError::not_found("绑定会话不存在"));
    };
    if session.recipient_id != recipient.id {
        return Err(AppError::not_found("绑定会话不存在"));
    }
    let now = Utc::now().naive_utc();
    if session.status == "pending" && session.expires_at <= now {
        queries::recipient_bind_sessions::set_status(&state.pool, session.id, "expired", None, now)
            .await?;
        session = queries::recipient_bind_sessions::find_by_id(&state.pool, session.id)
            .await?
            .ok_or_else(|| AppError::not_found("绑定会话不存在"))?;
    }
    let binding = match session.binding_id {
        Some(id) => match queries::recipient_bindings::find_by_id(&state.pool, id).await? {
            Some(binding) => Some(load_binding_details(state, binding).await?),
            None => None,
        },
        None => None,
    };
    let platform_user_id_masked = binding
        .as_ref()
        .map(|binding| binding.platform_user_id_masked.clone());
    Ok(BindingSessionDetails {
        session,
        binding,
        platform_user_id_masked,
    })
}

/// 解绑接收人在指定账号与 provider 下的绑定，并取消相关待处理会话。
pub async fn delete_binding(
    state: &AppState,
    ctx: IdentityActor<'_>,
    recipient_id: i64,
    provider: &str,
    account_id: i64,
) -> Result<(), AppError> {
    let recipient = owned_recipient(state, ctx.user, recipient_id).await?;
    let provider = binding_provider(provider)?;
    let account = owned_account(state, ctx.user, account_id).await?;
    ensure_same_owner(&recipient, &account)?;
    if account.provider != provider {
        return Err(AppError::bad_request("账号与绑定平台不一致"));
    }
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let Some(binding) = queries::recipient_bindings::find_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?
    else {
        return Err(AppError::not_found("绑定不存在"));
    };
    super::deidentify::deidentify_binding_history(
        &mut tx,
        binding.id,
        recipient.id,
        account.id,
        provider,
        now,
    )
    .await?;
    let deleted = queries::recipient_bindings::delete_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?;
    if deleted == 0 {
        return Err(AppError::not_found("绑定不存在"));
    }
    queries::recipient_bind_sessions::cancel_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE wechat_pending_outbox SET content = '', status = 'cancelled', \
         cancel_reason = 'binding_removed', completed_at = ?, updated_at = ? \
         WHERE recipient_binding_id IS NULL AND recipient_id = ? \
         AND status IN ('pending', 'replaying')",
    )
    .bind(now)
    .bind(now)
    .bind(recipient.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "recipient.binding_delete",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({"provider": provider, "delivery_account_id": account.id})),
    )
    .await;
    Ok(())
}

/// 更新微信绑定的保活提醒开关。
pub async fn update_binding_keepalive(
    state: &AppState,
    ctx: IdentityActor<'_>,
    recipient_id: i64,
    provider: &str,
    account_id: i64,
    keepalive_enabled: bool,
) -> Result<BindingDetails, AppError> {
    let recipient = owned_recipient(state, ctx.user, recipient_id).await?;
    let provider = binding_provider(provider)?;
    if provider != ACCOUNT_PROVIDER_WECHAT_ILINK {
        return Err(AppError::bad_request("只有微信绑定支持保活提醒设置"));
    }
    let account = owned_account(state, ctx.user, account_id).await?;
    ensure_same_owner(&recipient, &account)?;
    if account.provider != provider {
        return Err(AppError::bad_request("账号与绑定平台不一致"));
    }
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let updated = queries::recipient_bindings::set_keepalive_enabled(
        &mut *tx,
        recipient.id,
        account.id,
        keepalive_enabled,
        now,
    )
    .await?;
    if updated == 0 {
        return Err(AppError::not_found("绑定不存在"));
    }
    let binding = queries::recipient_bindings::find_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?
    .ok_or_else(|| AppError::not_found("绑定不存在"))?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        ctx,
        "recipient.binding_keepalive",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({
            "provider": provider,
            "delivery_account_id": account.id,
            "keepalive_enabled": keepalive_enabled,
        })),
    )
    .await;
    load_binding_details(state, binding).await
}

/// 消费一次性绑定码并写入平台身份绑定。
pub async fn consume_recipient_bind_code(
    pool: &MySqlPool,
    delivery_account_id: i64,
    provider: &str,
    code: &str,
    platform_identity: &str,
    secret_key: Option<&str>,
    now: NaiveDateTime,
) -> Result<RecipientBindOutcome, sqlx::Error> {
    // 平台身份在落库前按 provider 校验，避免非法 ID 到发送阶段才被拒绝。
    let platform_identity = platform_identity.trim();
    let valid_identity = match provider {
        ACCOUNT_PROVIDER_QQ => crate::services::qq::is_valid_target(platform_identity),
        ACCOUNT_PROVIDER_WECHAT_ILINK => UserId::new(platform_identity).is_ok(),
        _ => false,
    };
    if !valid_identity {
        return Ok(RecipientBindOutcome::Unavailable);
    }
    let code_hash = if provider == ACCOUNT_PROVIDER_QQ {
        let Some(parsed) = crate::services::qq_bind::parse_bind_code(code) else {
            return Ok(RecipientBindOutcome::Unavailable);
        };
        hash_token(&parsed)
    } else {
        hash_token(code)
    };
    let platform_hash = hash_token(platform_identity);
    let mut tx = pool.begin().await?;
    let Some(session) =
        queries::recipient_bind_sessions::find_by_code_hash_for_update(&mut *tx, &code_hash)
            .await?
    else {
        return Ok(RecipientBindOutcome::Unavailable);
    };
    if session.delivery_account_id != delivery_account_id || session.provider != provider {
        return Ok(RecipientBindOutcome::Unavailable);
    }
    if session.status == "bound" {
        return Ok(match session.binding_id {
            Some(binding_id) => RecipientBindOutcome::AlreadyBound { binding_id },
            None => RecipientBindOutcome::Unavailable,
        });
    }
    if session.status != "pending" || session.expires_at <= now {
        if session.status == "pending" {
            queries::recipient_bind_sessions::set_status(
                &mut *tx, session.id, "expired", None, now,
            )
            .await?;
            tx.commit().await?;
        }
        return Ok(RecipientBindOutcome::Unavailable);
    }

    let Some(account) =
        queries::delivery_accounts::find_by_id(&mut *tx, delivery_account_id).await?
    else {
        return Ok(RecipientBindOutcome::Unavailable);
    };
    if !account.enabled || account.provider != provider {
        return Ok(RecipientBindOutcome::Unavailable);
    }
    let Some(recipient) = queries::recipients::find_by_id(&mut *tx, session.recipient_id).await?
    else {
        return Ok(RecipientBindOutcome::Unavailable);
    };
    if !recipient.enabled || recipient.owner_user_id != account.owner_user_id {
        return Ok(RecipientBindOutcome::Unavailable);
    }

    let existing = queries::recipient_bindings::find_for_account_identity(
        &mut *tx,
        delivery_account_id,
        provider,
        &platform_hash,
    )
    .await?;
    if let Some(binding) = existing {
        let outcome = if binding.recipient_id == session.recipient_id {
            queries::recipient_bind_sessions::mark_bound(&mut *tx, session.id, binding.id, now)
                .await?;
            RecipientBindOutcome::AlreadyBound {
                binding_id: binding.id,
            }
        } else {
            queries::recipient_bind_sessions::set_status(
                &mut *tx, session.id, "conflict", None, now,
            )
            .await?;
            RecipientBindOutcome::Conflict
        };
        tx.commit().await?;
        return Ok(outcome);
    }

    if queries::recipient_bindings::find_for_recipient_account_provider(
        &mut *tx,
        session.recipient_id,
        delivery_account_id,
        provider,
    )
    .await?
    .is_some()
    {
        queries::recipient_bind_sessions::set_status(&mut *tx, session.id, "conflict", None, now)
            .await?;
        tx.commit().await?;
        return Ok(RecipientBindOutcome::Conflict);
    }

    let encrypted = encrypt_secret(platform_identity, secret_key);
    let binding_id = match queries::recipient_bindings::insert(
        &mut *tx,
        &queries::recipient_bindings::NewRecipientBinding {
            recipient_id: session.recipient_id,
            delivery_account_id,
            provider,
            platform_user_id: &encrypted,
            platform_user_hash: &platform_hash,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(err)
            if err
                .as_database_error()
                .is_some_and(|error| error.is_unique_violation()) =>
        {
            queries::recipient_bind_sessions::set_status(
                &mut *tx, session.id, "conflict", None, now,
            )
            .await?;
            tx.commit().await?;
            return Ok(RecipientBindOutcome::Conflict);
        }
        Err(err) => return Err(err),
    };
    let marked =
        queries::recipient_bind_sessions::mark_bound(&mut *tx, session.id, binding_id, now).await?;
    if marked == 0 {
        tx.rollback().await?;
        return Ok(RecipientBindOutcome::Unavailable);
    }
    tx.commit().await?;
    Ok(RecipientBindOutcome::Bound { binding_id })
}

// ------------------------------------------------------------------ 辅助

fn binding_provider(value: &str) -> Result<&'static str, AppError> {
    match value.trim() {
        "qq" => Ok(ACCOUNT_PROVIDER_QQ),
        "wechat" | "wechat_ilink" => Ok(ACCOUNT_PROVIDER_WECHAT_ILINK),
        _ => Err(AppError::validation("绑定平台仅支持 qq 或 wechat")),
    }
}

fn ensure_same_owner(recipient: &Recipient, account: &DeliveryAccount) -> Result<(), AppError> {
    if recipient.owner_user_id != account.owner_user_id {
        return Err(AppError::validation("投递账号与接收人不属于同一所有者"));
    }
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn normalize_name<'a>(label: &str, value: &'a str, max: usize) -> Result<&'a str, AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AppError::validation(format!("{label}不能为空")));
    }
    ensure_max(label, value, max)?;
    Ok(value)
}

fn ensure_max(label: &str, value: &str, max: usize) -> Result<(), AppError> {
    if value.chars().count() > max {
        return Err(AppError::validation(format!("{label}最长为 {max} 个字符")));
    }
    Ok(())
}

fn validate_qq_host(value: &str, allowed_hosts: &[String]) -> Result<String, AppError> {
    let canonical = crate::services::qq::canonical_host(value).map_err(AppError::validation)?;
    if !crate::services::qq::host_allowed(&canonical, allowed_hosts) {
        return Err(AppError::validation("QQ 接口地址不在允许的主机列表中"));
    }
    Ok(canonical)
}

async fn owner_labels(state: &AppState, user_id: i64) -> Result<(String, String), AppError> {
    Ok(queries::users::find_by_id(&state.pool, user_id)
        .await?
        .map(|user| (user.email, user.name))
        .unwrap_or_default())
}

async fn audit_best_effort(
    pool: &sqlx::MySqlPool,
    ctx: IdentityActor<'_>,
    action: &str,
    target_type: &str,
    target_id: Option<String>,
    detail: Option<serde_json::Value>,
) {
    audit::record_audit_best_effort(
        pool,
        AuditEntry {
            actor_user_id: Some(ctx.user.id),
            action,
            target_type: Some(target_type),
            target_id,
            detail,
            ip: ctx.ip,
        },
    )
    .await
}
