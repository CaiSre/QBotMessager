//! 微信 `context_token` 出站额度策略。
//!
//! 额度只参与统一 `pre_expiry` 判定和成功出站计数，不再拥有独立提醒类型。

/// 一次微信出站额度策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WechatQuotaPolicy {
    /// 单个 context_token 的估算出站额度。
    pub send_limit: i32,
    /// 应在第几条成功出站时触发提前提醒。
    pub reminder_at: i32,
}

impl Default for WechatQuotaPolicy {
    fn default() -> Self {
        Self {
            send_limit: 10,
            reminder_at: 9,
        }
    }
}

impl WechatQuotaPolicy {
    /// 下一次成功出站是否达到额度提醒阈值。
    pub fn quota_due(self, send_count: i32) -> bool {
        self.send_limit > 1
            && self.reminder_at > 0
            && send_count < self.send_limit
            && send_count.saturating_add(1) >= self.reminder_at
    }
}
