//! provider 发送结果分类。

use crate::services::qq::{QqError, QqTarget};
use crate::services::wechat::{WechatError, WechatErrorKind};

/// 执行前发现目标缺少 provider 账号绑定。
pub const BINDING_MISSING_ERROR_CODE: &str = "binding_missing";
/// 执行前发现绑定已删除、停用或平台身份变化。
pub const BINDING_CHANGED_ERROR_CODE: &str = "binding_changed";

/// provider 失败的处置类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailureKind {
    /// 网络错误或 5xx，可重试。
    Retryable,
    /// 不可重试的平台错误。
    Terminal,
    /// 微信上下文失效，应进入待补发。
    ContextExpired,
    /// 微信登录失效，应停止账号 poller 并阻止后续发送。
    LoginExpired,
    /// 绑定没有可用上下文，不发起请求并等待用户恢复。
    ContextMissing,
}

/// provider 失败明细；错误信息可展示，不包含凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailure {
    /// 平台错误码或内部错误码。
    pub code: String,
    /// 平台错误信息。
    pub message: String,
    /// 处置类别。
    pub kind: ProviderFailureKind,
}

impl ProviderFailure {
    /// 是否按 leg 重试处理。
    pub const fn retryable(&self) -> bool {
        matches!(self.kind, ProviderFailureKind::Retryable)
    }

    /// 是否应停止当前账号后续发送。
    pub const fn stops_account(&self) -> bool {
        matches!(self.kind, ProviderFailureKind::LoginExpired)
    }
}

/// 单个 target 的 provider 发送结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSendOutcome {
    /// provider 已确认送达，并携带平台请求标识（可能缺失）。
    Delivered {
        /// QQ 响应 `id` 或微信 `message_id`。
        provider_request_id: Option<String>,
    },
    /// provider 返回成功但没有消息 ID。
    DeliveredUnconfirmed,
    /// 发送失败。
    Failed(ProviderFailure),
}

impl ProviderSendOutcome {
    /// 是否计入送达。
    pub const fn is_delivered(&self) -> bool {
        matches!(self, Self::Delivered { .. } | Self::DeliveredUnconfirmed)
    }

    /// provider 请求标识；仅确认送达且平台返回标识时存在。
    pub fn provider_request_id(&self) -> Option<&str> {
        match self {
            Self::Delivered {
                provider_request_id,
            } => provider_request_id.as_deref(),
            _ => None,
        }
    }

    /// 是否允许重试。
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Failed(failure) if failure.retryable())
    }

    /// 是否应停止当前账号后续发送。
    pub fn stops_account(&self) -> bool {
        matches!(self, Self::Failed(failure) if failure.stops_account())
    }

    /// 不可重试失败。
    pub fn terminal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(ProviderFailure {
            code: code.into(),
            message: message.into(),
            kind: ProviderFailureKind::Terminal,
        })
    }

    /// 可重试失败。
    pub fn retryable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(ProviderFailure {
            code: code.into(),
            message: message.into(),
            kind: ProviderFailureKind::Retryable,
        })
    }

    /// 微信上下文失效。
    pub fn context_expired(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(ProviderFailure {
            code: code.into(),
            message: message.into(),
            kind: ProviderFailureKind::ContextExpired,
        })
    }

    /// 微信登录失效。
    pub fn login_expired(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(ProviderFailure {
            code: code.into(),
            message: message.into(),
            kind: ProviderFailureKind::LoginExpired,
        })
    }

    /// 绑定没有上下文。
    pub fn context_missing(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed(ProviderFailure {
            code: code.into(),
            message: message.into(),
            kind: ProviderFailureKind::ContextMissing,
        })
    }

    /// 目标创建时没有匹配到 provider 账号绑定。
    pub fn binding_missing(message: impl Into<String>) -> Self {
        Self::terminal(BINDING_MISSING_ERROR_CODE, message)
    }

    /// 目标绑定的平台身份已变化或绑定已失效。
    pub fn binding_changed(message: impl Into<String>) -> Self {
        Self::terminal(BINDING_CHANGED_ERROR_CODE, message)
    }
}

/// 把 QQ 客户端结果映射为 provider 结果。
///
/// `QqClient` 已把 `40054005` 去重码转换为成功，因此这里不重复解释该码。
pub fn qq_send_outcome(
    result: Result<serde_json::Value, QqError>,
    _target: &QqTarget,
) -> ProviderSendOutcome {
    match result {
        Ok(value) => ProviderSendOutcome::Delivered {
            provider_request_id: qq_response_request_id(&value),
        },
        Err(err) if err.retryable => ProviderSendOutcome::retryable(err.code, err.message),
        Err(err) => ProviderSendOutcome::terminal(err.code, err.message),
    }
}

/// 从 QQ 发送响应提取请求标识；兼容数字与字符串形式。
fn qq_response_request_id(value: &serde_json::Value) -> Option<String> {
    ["id", "message_id", "msg_id"]
        .iter()
        .find_map(|key| value.get(*key))
        .and_then(|raw| match raw {
            serde_json::Value::String(text) => Some(text.trim().to_string()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
}

/// 把微信客户端结果映射为 provider 结果。
pub fn wechat_send_outcome(
    result: Result<crate::services::wechat::SendReceipt, WechatError>,
) -> ProviderSendOutcome {
    match result {
        Ok(crate::services::wechat::SendReceipt::Delivered { message_id }) => {
            let provider_request_id =
                Some(message_id.trim().to_string()).filter(|value| !value.is_empty());
            ProviderSendOutcome::Delivered {
                provider_request_id,
            }
        }
        Ok(crate::services::wechat::SendReceipt::DeliveredUnconfirmed) => {
            ProviderSendOutcome::DeliveredUnconfirmed
        }
        Err(error) => {
            let code = error
                .code
                .map(|code| code.to_string())
                .unwrap_or_else(|| format!("{:?}", error.kind));
            match error.kind {
                WechatErrorKind::ContextExpired => {
                    ProviderSendOutcome::context_expired(code, error.message)
                }
                WechatErrorKind::ContextMissing => {
                    ProviderSendOutcome::context_missing(code, error.message)
                }
                WechatErrorKind::LoginExpired => {
                    ProviderSendOutcome::login_expired(code, error.message)
                }
                WechatErrorKind::Network | WechatErrorKind::Server => {
                    ProviderSendOutcome::retryable(code, error.message)
                }
                WechatErrorKind::Http
                | WechatErrorKind::InvalidResponse
                | WechatErrorKind::Business
                | WechatErrorKind::Endpoint => ProviderSendOutcome::terminal(code, error.message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_qq_response_is_delivered() {
        let outcome = qq_send_outcome(
            Ok(serde_json::json!({ "id": "message-1" })),
            &QqTarget::user("user-1"),
        );
        assert_eq!(
            outcome,
            ProviderSendOutcome::Delivered {
                provider_request_id: Some("message-1".to_string())
            }
        );
        assert!(outcome.is_delivered());
        assert_eq!(outcome.provider_request_id(), Some("message-1"));
    }

    #[test]
    fn retryable_and_terminal_qq_errors_keep_classification() {
        let retryable = qq_send_outcome(
            Err(QqError::new("40034100", "请求频率受限", true)),
            &QqTarget::user("user-1"),
        );
        assert!(retryable.is_retryable());
        assert_eq!(
            retryable,
            ProviderSendOutcome::retryable("40034100", "请求频率受限")
        );

        let terminal = qq_send_outcome(
            Err(QqError::new("invalid_target", "目标非法", false)),
            &QqTarget::user("user-1"),
        );
        assert!(!terminal.is_retryable());
        assert_eq!(
            terminal,
            ProviderSendOutcome::terminal("invalid_target", "目标非法")
        );
    }

    #[test]
    fn wechat_special_failures_are_not_leg_retryable() {
        assert!(!ProviderSendOutcome::context_expired("-2", "context 已过期").is_retryable());
        assert!(
            !ProviderSendOutcome::context_missing("context_missing", "缺少上下文").is_retryable()
        );
        let login = ProviderSendOutcome::login_expired("-14", "登录已失效");
        assert!(login.stops_account());
        assert!(!login.is_retryable());
    }

    #[test]
    fn binding_blocks_use_terminal_error_codes() {
        for (outcome, code) in [
            (
                ProviderSendOutcome::binding_missing("接收人缺少账号绑定"),
                BINDING_MISSING_ERROR_CODE,
            ),
            (
                ProviderSendOutcome::binding_changed("接收人绑定已失效"),
                BINDING_CHANGED_ERROR_CODE,
            ),
        ] {
            assert!(!outcome.is_retryable());
            let ProviderSendOutcome::Failed(failure) = outcome else {
                panic!("绑定阻断必须是失败结果");
            };
            assert_eq!(failure.code, code);
            assert_eq!(failure.kind, ProviderFailureKind::Terminal);
        }
    }

    #[test]
    fn wechat_error_kinds_map_to_retry_and_terminal_outcomes() {
        use crate::services::wechat::{WechatError, WechatErrorKind};

        let error = |kind, code, retryable| WechatError {
            kind,
            code,
            retryable,
            http_status: None,
            message: "微信发送失败".to_string(),
        };
        assert_eq!(
            wechat_send_outcome(Ok(crate::services::wechat::SendReceipt::Delivered {
                message_id: "m1".to_string(),
            })),
            ProviderSendOutcome::Delivered {
                provider_request_id: Some("m1".to_string())
            }
        );
        assert!(
            wechat_send_outcome(Err(error(WechatErrorKind::Network, None, true))).is_retryable()
        );
        assert!(
            wechat_send_outcome(Err(error(WechatErrorKind::Server, None, true))).is_retryable()
        );
        assert!(
            !wechat_send_outcome(Err(error(WechatErrorKind::Business, Some(123), false)))
                .is_retryable()
        );
        assert!(
            wechat_send_outcome(Err(error(WechatErrorKind::LoginExpired, Some(-14), false)))
                .stops_account()
        );
        assert!(matches!(
            wechat_send_outcome(Err(error(WechatErrorKind::ContextExpired, Some(-2), false))),
            ProviderSendOutcome::Failed(ProviderFailure {
                kind: ProviderFailureKind::ContextExpired,
                ..
            })
        ));
    }
}
