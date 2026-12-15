//! 出站 HTTP 客户端。
//!
//! 统一超时、连接超时与 User-Agent，并禁用自动重定向：OAuth token
//! 请求会携带 client_secret，QQ token 请求会携带 AppSecret，307/308
//! 跟随重定向会把请求体重发到未校验的目标。

use std::time::Duration;

/// 普通出站请求总超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// 微信 iLink 长轮询总超时。
pub const WECHAT_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(45);
/// 建连超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 构造共享的 reqwest 客户端。
pub fn client() -> reqwest::Result<reqwest::Client> {
    build(DEFAULT_TIMEOUT)
}

/// 构造微信 iLink 长轮询客户端。
///
/// 仅超时与普通客户端不同；仍然禁用重定向，避免携带 Bot token 的请求被转发到
/// 服务端返回的未校验地址。
pub fn wechat_long_poll_client() -> reqwest::Result<reqwest::Client> {
    build(WECHAT_LONG_POLL_TIMEOUT)
}

fn build(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent("qbotmessager")
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wechat_long_poll_has_its_own_budget() {
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(15));
        assert_eq!(WECHAT_LONG_POLL_TIMEOUT, Duration::from_secs(45));
        assert!(WECHAT_LONG_POLL_TIMEOUT > DEFAULT_TIMEOUT);
    }
}
