//! 临时认证 Cookie 的命名与读取。
//!
//! HTTPS 下优先使用 `__Host-` 前缀：强制 Secure、Path=/、无 Domain，降低
//! 子域写入或明文覆盖的风险；读取只认规范名，旧名仅在清理时覆盖。

use actix_web::HttpRequest;

use crate::services::runtime_settings::RuntimeSettings;

/// `__Host-` Cookie 前缀。
pub const HOST_PREFIX: &str = "__Host-";

/// 拼 flow 后缀的基准名：`{base}_{flow}`；flow 为空时只返回 `base`。
pub fn plain_name(base: &str, flow: &str) -> String {
    if flow.is_empty() {
        base.to_string()
    } else {
        format!("{base}_{flow}")
    }
}

/// 当前设置下的 Cookie 名：首个是签发名，其余是升级前可能残留的旧名。
///
/// 只用于清理；读取只用 [`preferred_name`]，避免子域投毒的无前缀 Cookie
/// 被当作认证凭据。
pub fn names(base: &str, flow: &str, settings: &RuntimeSettings) -> Vec<String> {
    let plain = plain_name(base, flow);
    if settings.secure_cookies() {
        vec![format!("{HOST_PREFIX}{plain}"), plain]
    } else {
        vec![plain]
    }
}

/// 当前设置下应当签发的 Cookie 名。
pub fn preferred_name(base: &str, flow: &str, settings: &RuntimeSettings) -> String {
    names(base, flow, settings)
        .into_iter()
        .next()
        .expect("Cookie 名列表至少有一个元素")
}

/// 读取当前规范名的 Cookie；缺失时返回空串。
///
/// 不回退旧名：无前缀 Cookie 可由同站子域写入，参与认证即可被投毒。
pub fn read(req: &HttpRequest, base: &str, flow: &str, settings: &RuntimeSettings) -> String {
    req.cookie(&preferred_name(base, flow, settings))
        .map(|cookie| cookie.value().to_string())
        .unwrap_or_default()
}
