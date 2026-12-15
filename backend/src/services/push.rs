//! provider 发送适配：把 QQ 与微信客户端结果统一为投递域结果。
//!
//! worker 与同步回退共用这里的发送逻辑；账号凭据由调用方从数据库加载并解密，
//! 本模块不持久化、不读取任务上下文，也不在日志中输出 token 或平台用户 ID。

use std::sync::Arc;

use crate::renderer::QqPayload;
use crate::services::delivery::job::RenderedLegContent;
use crate::services::delivery::provider::{
    ProviderSendOutcome, qq_send_outcome, wechat_send_outcome,
};
use crate::services::qq::{DEFAULT_MAX_ATTEMPTS, QqClient, QqTarget};
use crate::services::throttle::RateLimiter;
use crate::services::wechat::{
    BotCredentials, SendReceipt, UserId, WechatClient, stable_client_id,
};

/// 兼容日志使用的正文预览。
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

/// 微信发送回执映射。
pub fn wechat_receipt_outcome(receipt: SendReceipt) -> ProviderSendOutcome {
    match receipt {
        SendReceipt::Delivered { .. } => ProviderSendOutcome::Delivered,
        SendReceipt::DeliveredUnconfirmed => ProviderSendOutcome::DeliveredUnconfirmed,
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
    fn wechat_receipts_keep_unconfirmed_distinct() {
        assert_eq!(
            wechat_receipt_outcome(SendReceipt::Delivered {
                message_id: "m1".to_string()
            }),
            ProviderSendOutcome::Delivered
        );
        assert_eq!(
            wechat_receipt_outcome(SendReceipt::DeliveredUnconfirmed),
            ProviderSendOutcome::DeliveredUnconfirmed
        );
    }
}
