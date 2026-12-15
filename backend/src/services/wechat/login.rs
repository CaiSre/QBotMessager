//! 微信 iLink 二维码登录状态机。
//!
//! 登录二维码由固定 API 地址签发；状态轮询可能要求 PIN，也可能把后续轮询重定向
//! 到白名单域名。重定向只影响本会话的轮询地址，确认成功后持久化的是扫码结果
//! 返回的 `baseurl`。总会话最长 5 分钟，二维码过期/锁定最多刷新 3 次。

use std::fmt;

use chrono::{DateTime, Duration, Utc};

use super::client::{
    ApiBase, BotCredentials, BotToken, LoginQrPoll, LoginQrStatus, UserId, WechatClient,
    WechatError, WechatErrorKind,
};

/// 二维码会话总时长。
pub const LOGIN_SESSION_TTL_SECONDS: i64 = 5 * 60;
/// 二维码过期/锁定后的最大刷新次数。
pub const MAX_QR_REFRESHES: u8 = 3;
/// PIN 最小位数。
const MIN_VERIFY_CODE_LEN: usize = 4;
/// PIN 最大位数。
const MAX_VERIFY_CODE_LEN: usize = 12;

/// 登录 PIN。`Debug` 永远不输出明文。
#[derive(Clone, PartialEq, Eq)]
pub struct VerifyCode(String);

impl VerifyCode {
    /// 校验并包装纯数字 PIN。
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        let value = value.trim();
        (MIN_VERIFY_CODE_LEN..=MAX_VERIFY_CODE_LEN)
            .contains(&value.len())
            .then_some(())
            .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
            .map(|_| Self(value.to_string()))
    }

    /// 取出明文，仅供状态轮询查询参数。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VerifyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VerifyCode([redacted])")
    }
}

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

/// 登录失败原因；只保存固定分类，不保存服务端原始字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailure {
    /// 总会话超过 5 分钟。
    SessionTimeout,
    /// 二维码刷新次数已耗尽。
    RefreshLimit,
    /// 确认响应缺少凭据。
    MissingCredentials,
    /// 重定向响应缺少合法地址。
    InvalidRedirect,
}

/// 登录阶段。
#[derive(Debug, Clone)]
pub enum LoginPhase {
    /// 等待扫码。
    Waiting,
    /// 已扫码，等待确认。
    Scanned,
    /// 需要 UI 提交手机上的数字。
    NeedVerifyCode,
    /// 登录完成。
    Confirmed(LoginCredentials),
    /// 机器已绑定但没有签发新 token，不能标记 active。
    BindedWithoutToken,
    /// 会话终止。
    Failed(LoginFailure),
}

impl LoginPhase {
    /// 是否已经终止。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Confirmed(_) | Self::BindedWithoutToken | Self::Failed(_)
        )
    }
}

/// 二维码登录状态机。
pub struct LoginMachine {
    fixed_api: ApiBase,
    poll_api: ApiBase,
    qrcode: String,
    qrcode_image_content: String,
    verify_code: Option<VerifyCode>,
    refresh_count: u8,
    started_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    phase: LoginPhase,
}

impl LoginMachine {
    /// 获取第一张二维码并创建会话。
    pub async fn start(
        client: &WechatClient,
        api: &ApiBase,
        now: DateTime<Utc>,
    ) -> Result<Self, WechatError> {
        let qr = client.fetch_login_qrcode(api).await?;
        Ok(Self {
            fixed_api: api.clone(),
            poll_api: api.clone(),
            qrcode: qr.qrcode,
            qrcode_image_content: qr.image_content,
            verify_code: None,
            refresh_count: 0,
            started_at: now,
            expires_at: now + Duration::seconds(LOGIN_SESSION_TTL_SECONDS),
            phase: LoginPhase::Waiting,
        })
    }

    /// 当前阶段。
    pub fn phase(&self) -> &LoginPhase {
        &self.phase
    }

    /// 前端展示的二维码内容。
    pub fn qrcode_image_content(&self) -> &str {
        &self.qrcode_image_content
    }

    /// 会话开始时间。
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// 会话截止时间。
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// 已成功刷新二维码的次数。
    pub fn refresh_count(&self) -> u8 {
        self.refresh_count
    }

    /// 当前轮询基地址；测试与诊断使用。
    pub fn poll_api(&self) -> &ApiBase {
        &self.poll_api
    }

    /// 提交 PIN；只有 `NeedVerifyCode` 阶段接受。
    pub fn submit_verify_code(&mut self, value: &str) -> Result<(), WechatError> {
        if !matches!(self.phase, LoginPhase::NeedVerifyCode) {
            return Err(login_error("当前登录阶段不接受验证码"));
        }
        let code =
            VerifyCode::new(value).ok_or_else(|| login_error("验证码必须是 4 到 12 位数字"))?;
        self.verify_code = Some(code);
        Ok(())
    }

    /// 执行一次状态轮询。
    ///
    /// 网络错误、5xx 与未知状态按协议继续等待，不把账号直接标记失效。
    pub async fn poll(
        &mut self,
        client: &WechatClient,
        now: DateTime<Utc>,
    ) -> Result<&LoginPhase, WechatError> {
        if self.phase.is_terminal() {
            return Ok(&self.phase);
        }
        if now >= self.expires_at {
            self.phase = LoginPhase::Failed(LoginFailure::SessionTimeout);
            return Ok(&self.phase);
        }

        let verify_code = self.verify_code.as_ref().map(VerifyCode::expose);
        let poll = match client
            .poll_login_status(&self.poll_api, &self.qrcode, verify_code)
            .await
        {
            Ok(poll) => poll,
            Err(error)
                if matches!(
                    error.kind,
                    WechatErrorKind::Network
                        | WechatErrorKind::Server
                        | WechatErrorKind::Http
                        | WechatErrorKind::InvalidResponse
                ) =>
            {
                return Ok(&self.phase);
            }
            Err(error) => return Err(error),
        };

        match poll.status {
            LoginQrStatus::Wait => {
                self.phase = LoginPhase::Waiting;
            }
            LoginQrStatus::Scanned => {
                self.verify_code = None;
                self.phase = LoginPhase::Scanned;
            }
            LoginQrStatus::NeedVerifyCode => {
                self.verify_code = None;
                self.phase = LoginPhase::NeedVerifyCode;
            }
            LoginQrStatus::Confirmed => {
                self.verify_code = None;
                self.phase = match complete_credentials(poll) {
                    Some(credentials) => LoginPhase::Confirmed(credentials),
                    None => LoginPhase::Failed(LoginFailure::MissingCredentials),
                };
            }
            LoginQrStatus::Expired | LoginQrStatus::VerifyCodeBlocked => {
                self.refresh(client).await?;
            }
            LoginQrStatus::ScannedButRedirect => {
                self.verify_code = None;
                let Some(redirect_base) = poll.redirect_base else {
                    self.phase = LoginPhase::Failed(LoginFailure::InvalidRedirect);
                    return Ok(&self.phase);
                };
                self.poll_api = redirect_base;
                self.phase = LoginPhase::Scanned;
            }
            LoginQrStatus::BindedRedirect => {
                self.verify_code = None;
                self.phase = match complete_credentials(poll) {
                    Some(credentials) => LoginPhase::Confirmed(credentials),
                    None => LoginPhase::BindedWithoutToken,
                };
            }
            LoginQrStatus::Unknown => {}
        }
        Ok(&self.phase)
    }

    async fn refresh(&mut self, client: &WechatClient) -> Result<(), WechatError> {
        self.verify_code = None;
        if self.refresh_count >= MAX_QR_REFRESHES {
            self.phase = LoginPhase::Failed(LoginFailure::RefreshLimit);
            return Ok(());
        }
        let qr = client.fetch_login_qrcode(&self.fixed_api).await?;
        self.refresh_count += 1;
        self.qrcode = qr.qrcode;
        self.qrcode_image_content = qr.image_content;
        self.poll_api = self.fixed_api.clone();
        self.phase = LoginPhase::Waiting;
        Ok(())
    }
}

fn complete_credentials(poll: LoginQrPoll) -> Option<LoginCredentials> {
    Some(LoginCredentials {
        ilink_bot_id: poll.ilink_bot_id?,
        api_base: poll.api_base?,
        ilink_user_id: poll.ilink_user_id?,
        bot_token: poll.bot_token?,
    })
}

fn login_error(message: &str) -> WechatError {
    WechatError {
        kind: WechatErrorKind::Business,
        code: None,
        retryable: false,
        http_status: None,
        message: message.to_string(),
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
    use crate::services::http;
    use crate::services::wechat::client::{ChannelVersion, ClientSettings};
    use crate::services::wechat::test_support::MockWechat;
    use chrono::TimeZone;
    use serde_json::json;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    fn client() -> WechatClient {
        WechatClient::new(
            http::client().unwrap(),
            http::wechat_long_poll_client().unwrap(),
            ClientSettings::new(ChannelVersion::default()),
        )
    }

    #[tokio::test]
    async fn login_flow_handles_wait_scan_pin_and_confirmation() {
        let mock = MockWechat::start().await;
        mock.push_qr(json!({
            "qrcode": "qr-value",
            "qrcode_img_content": "qr-image",
        }));
        mock.push_status(json!({"status": "wait"}));
        mock.push_status(json!({"status": "scaned"}));
        mock.push_status(json!({"status": "need_verifycode"}));
        mock.push_status(json!({"status": "scaned"}));
        mock.push_status(json!({
            "status": "confirmed",
            "bot_token": "secret-bot-token",
            "ilink_bot_id": "bot-1",
            "baseurl": "https://ilinkai.weixin.qq.com",
            "ilink_user_id": "user-1",
        }));
        let client = client();
        let mut login = LoginMachine::start(&client, mock.api_base(), at(1_000))
            .await
            .unwrap();
        assert!(matches!(login.phase(), LoginPhase::Waiting));

        assert!(matches!(
            login.poll(&client, at(1_001)).await.unwrap(),
            LoginPhase::Waiting
        ));
        assert!(matches!(
            login.poll(&client, at(1_002)).await.unwrap(),
            LoginPhase::Scanned
        ));
        assert!(matches!(
            login.poll(&client, at(1_003)).await.unwrap(),
            LoginPhase::NeedVerifyCode
        ));
        login.submit_verify_code("123456").unwrap();
        assert!(matches!(
            login.poll(&client, at(1_004)).await.unwrap(),
            LoginPhase::Scanned
        ));
        assert!(matches!(
            login.poll(&client, at(1_005)).await.unwrap(),
            LoginPhase::Confirmed(_)
        ));
        let requests = mock.requests();
        let last_status = requests
            .iter()
            .rev()
            .find(|request| request.path == "/ilink/bot/get_qrcode_status")
            .unwrap();
        assert!(requests.iter().any(|request| {
            request.path == "/ilink/bot/get_qrcode_status"
                && request.query.get("verify_code").map(String::as_str) == Some("123456")
        }));
        assert!(
            !last_status
                .query
                .get("verify_code")
                .is_some_and(|value| value == "123456"),
            "PIN 被接受后不应继续携带"
        );
        let LoginPhase::Confirmed(credentials) = login.phase() else {
            panic!("必须确认");
        };
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("secret-bot-token"));
        assert!(!rendered.contains("user-1"));
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn expired_qr_refreshes_at_most_three_times() {
        let mock = MockWechat::start().await;
        for index in 0..4 {
            mock.push_qr(json!({
                "qrcode": format!("qr-{index}"),
                "qrcode_img_content": format!("image-{index}"),
            }));
        }
        for _ in 0..4 {
            mock.push_status(json!({"status": "expired"}));
        }
        let client = client();
        let mut login = LoginMachine::start(&client, mock.api_base(), at(0))
            .await
            .unwrap();
        for second in 1..=3 {
            assert!(matches!(
                login.poll(&client, at(second)).await.unwrap(),
                LoginPhase::Waiting
            ));
        }
        assert!(matches!(
            login.poll(&client, at(4)).await.unwrap(),
            LoginPhase::Failed(LoginFailure::RefreshLimit)
        ));
        assert_eq!(login.refresh_count(), MAX_QR_REFRESHES);
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn binded_redirect_without_token_is_not_active() {
        let mock = MockWechat::start().await;
        mock.push_qr(json!({
            "qrcode": "qr-value",
            "qrcode_img_content": "qr-image",
        }));
        mock.push_status(json!({"status": "binded_redirect"}));
        let client = client();
        let mut login = LoginMachine::start(&client, mock.api_base(), at(0))
            .await
            .unwrap();
        assert!(matches!(
            login.poll(&client, at(1)).await.unwrap(),
            LoginPhase::BindedWithoutToken
        ));
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn scan_redirect_changes_only_polling_host() {
        let mock = MockWechat::start().await;
        mock.push_qr(json!({
            "qrcode": "qr-value",
            "qrcode_img_content": "qr-image",
        }));
        mock.push_status(json!({
            "status": "scaned_but_redirect",
            "redirect_host": "redirect.qq.com",
        }));
        let client = client();
        let mut login = LoginMachine::start(&client, mock.api_base(), at(0))
            .await
            .unwrap();
        assert!(matches!(
            login.poll(&client, at(1)).await.unwrap(),
            LoginPhase::Scanned
        ));
        assert_eq!(login.poll_api().as_str(), "https://redirect.qq.com");
        assert!(!matches!(login.phase(), LoginPhase::Confirmed(_)));
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn session_timeout_stops_without_network_request() {
        let mock = MockWechat::start().await;
        mock.push_qr(json!({
            "qrcode": "qr-value",
            "qrcode_img_content": "qr-image",
        }));
        let client = client();
        let mut login = LoginMachine::start(&client, mock.api_base(), at(0))
            .await
            .unwrap();
        assert!(matches!(
            login
                .poll(&client, at(LOGIN_SESSION_TTL_SECONDS))
                .await
                .unwrap(),
            LoginPhase::Failed(LoginFailure::SessionTimeout)
        ));
        assert_eq!(mock.requests().len(), 1);
        mock.shutdown().await;
    }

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
