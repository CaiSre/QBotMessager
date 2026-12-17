//! provider 发送适配：把 QQ 与微信客户端结果统一为投递域结果。
//!
//! worker 与同步回退共用这里的发送逻辑；账号凭据由调用方从数据库加载并解密，
//! 本模块不持久化、不读取任务上下文，也不在日志中输出 token 或平台用户 ID。

use std::sync::Arc;

use crate::renderer::{
    DEFAULT_MARKDOWN_MAX_LEN, DEFAULT_TEXT_MAX_LEN, MSG_TYPE_MARKDOWN, MSG_TYPE_TEXT, QqPayload,
};
use crate::services::delivery::job::RenderedLegContent;
use crate::services::delivery::provider::{
    ProviderSendOutcome, qq_send_outcome, wechat_send_outcome,
};
use crate::services::qq::{DEFAULT_MAX_ATTEMPTS, QqClient, QqTarget};
use crate::services::throttle::RateLimiter;
use crate::services::wechat::{
    BotCredentials, NoticeSendOutcome, SendReceipt, UserId, WechatClient, WechatError,
    WechatErrorKind, stable_client_id,
};

/// 微信上下文过期转投 QQ 时展示给用户的提醒正文。
pub const QQ_CONTEXT_EXPIRED_REMINDER: &str =
    "微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。";

/// 渲染正文及其截断预览。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentPreview {
    /// 完整正文。
    pub text: String,
    /// 前 200 个字符。
    pub preview: String,
    /// 完整字符数。
    pub len: i32,
}

impl ContentPreview {
    /// 从渲染结果生成预览。
    pub fn new(content: &RenderedLegContent) -> Self {
        let text = content.text().to_string();
        let preview = text.chars().take(200).collect();
        let len = text.chars().count() as i32;
        Self { text, preview, len }
    }

    /// 转为 QQ payload。
    pub fn qq_payload(&self, content: &RenderedLegContent) -> QqPayload {
        QqPayload {
            msg_type: content.msg_type,
            content: content.content.clone(),
            markdown: content.markdown.clone(),
        }
    }

    /// 为命中的 QQ 转投目标构造 payload；Markdown 与纯文本分别追加提醒。
    pub fn qq_failover_payload(
        &self,
        content: &RenderedLegContent,
        append_context_expired_reminder: bool,
    ) -> QqPayload {
        if !append_context_expired_reminder {
            return self.qq_payload(content);
        }
        if content.msg_type == MSG_TYPE_MARKDOWN {
            let body = append_reminder_with_budget(
                &self.text,
                &format!("> **{QQ_CONTEXT_EXPIRED_REMINDER}**"),
                DEFAULT_MARKDOWN_MAX_LEN,
            );
            QqPayload {
                msg_type: MSG_TYPE_MARKDOWN,
                content: String::new(),
                markdown: Some(body),
            }
        } else {
            let body = append_reminder_with_budget(
                &self.text,
                &format!("*{QQ_CONTEXT_EXPIRED_REMINDER}"),
                DEFAULT_TEXT_MAX_LEN,
            );
            QqPayload {
                msg_type: MSG_TYPE_TEXT,
                content: body,
                markdown: None,
            }
        }
    }
}

fn append_reminder_with_budget(body: &str, reminder: &str, max_len: usize) -> String {
    let suffix = format!("\n\n{reminder}");
    let body_budget = max_len.saturating_sub(suffix.chars().count());
    let truncated = crate::markdown::truncate(body, Some(body_budget));
    format!("{truncated}{suffix}")
}

/// 发送单个 QQ 目标。
#[allow(clippy::too_many_arguments)]
pub async fn send_qq_target(
    client: &QqClient,
    limiter: &Arc<RateLimiter>,
    host: &str,
    app_id: &str,
    app_secret: &str,
    target: &QqTarget,
    payload: &QqPayload,
) -> ProviderSendOutcome {
    let key = crate::services::qq::account_key(host, app_id);
    qq_send_outcome(
        client
            .send(
                &key,
                host,
                app_id,
                app_secret,
                target,
                payload,
                limiter,
                DEFAULT_MAX_ATTEMPTS,
            )
            .await,
        target,
    )
}

/// 发送单个微信文本目标。
#[allow(clippy::too_many_arguments)]
pub async fn send_wechat_target(
    client: &WechatClient,
    credentials: &BotCredentials,
    to_user_id: &UserId,
    context_token: Option<&str>,
    delivery_id: i64,
    target_id: i64,
    text: &str,
) -> ProviderSendOutcome {
    let client_id = stable_client_id(&delivery_id.to_string(), &target_id.to_string());
    let result = client
        .send_text(credentials, to_user_id, context_token, &client_id, text)
        .await;
    wechat_send_outcome(result)
}

/// 微信主动发送结果映射为提醒或保活状态。
pub fn wechat_notice_outcome(result: Result<SendReceipt, WechatError>) -> NoticeSendOutcome {
    match result {
        Ok(SendReceipt::Delivered { .. }) => NoticeSendOutcome::Delivered,
        Ok(SendReceipt::DeliveredUnconfirmed) => NoticeSendOutcome::DeliveredUnconfirmed,
        Err(error) if error.kind == WechatErrorKind::LoginExpired => {
            NoticeSendOutcome::LoginExpired
        }
        Err(error) if error.kind == WechatErrorKind::ContextExpired => {
            NoticeSendOutcome::ContextExpired
        }
        Err(error) if error.retryable => NoticeSendOutcome::Retryable,
        Err(_) => NoticeSendOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(msg_type: i32, content: &str, markdown: Option<&str>) -> RenderedLegContent {
        RenderedLegContent {
            msg_type,
            content: content.to_string(),
            markdown: markdown.map(str::to_string),
        }
    }

    #[test]
    fn preview_uses_markdown_body_and_counts_chars() {
        let rendered = content(2, "", Some("**消息**"));
        let preview = ContentPreview::new(&rendered);
        assert_eq!(preview.text, "**消息**");
        assert_eq!(preview.preview, "**消息**");
        assert_eq!(preview.len, 6);
        let long = content(0, &"告".repeat(240), None);
        let preview = ContentPreview::new(&long);
        assert_eq!(preview.preview.chars().count(), 200);
        assert_eq!(preview.len, 240);
    }

    #[test]
    fn wechat_send_and_notice_outcomes_keep_unconfirmed_distinct() {
        assert_eq!(
            wechat_send_outcome(Ok(SendReceipt::Delivered {
                message_id: "m1".to_string()
            })),
            ProviderSendOutcome::Delivered {
                provider_request_id: Some("m1".to_string())
            }
        );
        assert_eq!(
            wechat_send_outcome(Ok(SendReceipt::DeliveredUnconfirmed)),
            ProviderSendOutcome::DeliveredUnconfirmed
        );
        assert_eq!(
            wechat_notice_outcome(Ok(SendReceipt::Delivered {
                message_id: "m1".to_string()
            })),
            NoticeSendOutcome::Delivered
        );
        assert_eq!(
            wechat_notice_outcome(Ok(SendReceipt::DeliveredUnconfirmed)),
            NoticeSendOutcome::DeliveredUnconfirmed
        );
        let error = |kind, retryable| WechatError {
            kind,
            code: None,
            retryable,
            http_status: None,
            message: "测试错误".to_string(),
        };
        assert_eq!(
            wechat_notice_outcome(Err(error(WechatErrorKind::LoginExpired, false))),
            NoticeSendOutcome::LoginExpired
        );
        assert_eq!(
            wechat_notice_outcome(Err(error(WechatErrorKind::ContextExpired, false))),
            NoticeSendOutcome::ContextExpired
        );
        assert_eq!(
            wechat_notice_outcome(Err(error(WechatErrorKind::Network, true))),
            NoticeSendOutcome::Retryable
        );
        assert_eq!(
            wechat_notice_outcome(Err(error(WechatErrorKind::InvalidResponse, false))),
            NoticeSendOutcome::Failed
        );
    }

    #[test]
    fn failover_reminder_uses_markdown_quote_for_markdown() {
        let rendered = content(2, "", Some("**告警**"));
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        assert_eq!(payload.msg_type, 2);
        assert_eq!(payload.content, "");
        assert_eq!(
            payload.markdown.as_deref(),
            Some(
                "**告警**\n\n> **微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。**"
            )
        );
    }

    #[test]
    fn failover_reminder_uses_asterisk_for_text() {
        let rendered = content(0, "正文", None);
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        assert_eq!(payload.msg_type, 0);
        assert!(payload.markdown.is_none());
        assert_eq!(
            payload.content,
            "正文\n\n*微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。"
        );
    }

    #[test]
    fn failover_reminder_appends_exact_suffix_for_empty_body() {
        let rendered = content(0, "", None);
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        assert_eq!(
            payload.content,
            "\n\n*微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。"
        );

        let rendered = content(2, "", Some(""));
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        assert_eq!(
            payload.markdown.as_deref(),
            Some(
                "\n\n> **微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。**"
            )
        );
    }

    #[test]
    fn failover_reminder_reserves_budget_and_is_repeatable() {
        let long_text = "告".repeat(2500);
        let rendered = content(0, &long_text, None);
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        assert!(payload.content.chars().count() <= 2000);
        assert!(payload.content.ends_with(
            "\n\n*微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。"
        ));
        assert_eq!(
            payload,
            ContentPreview::new(&rendered).qq_failover_payload(&rendered, true)
        );

        let long_markdown = "告".repeat(4500);
        let rendered = content(2, "", Some(&long_markdown));
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, true);
        let markdown = payload.markdown.as_deref().unwrap_or_default();
        assert!(markdown.chars().count() <= 4000);
        assert!(markdown.ends_with(
            "\n\n> **微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。**"
        ));
    }

    #[test]
    fn failover_reminder_is_not_added_when_unmatched() {
        let rendered = content(0, "正文", None);
        let payload = ContentPreview::new(&rendered).qq_failover_payload(&rendered, false);
        assert_eq!(payload.content, "正文");
    }
}
