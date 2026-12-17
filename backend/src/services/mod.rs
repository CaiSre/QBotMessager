//! 业务服务层。
//!
//! - `runtime_settings`：`system_settings` 的内存缓存与一次性环境变量导入；
//! - `throttle`：进程内 QPS/QPM 与登录失败限速；
//! - `qq` / `mail` / `email_codes` / `users` / `audit` / `push` / `queue`：
//!   QQ 推送、邮件、账号、审计、任务执行与持久化队列。
//! - `wechat`：微信 iLink 协议、登录、绑定码、poller 与 context token 生命周期。
//! - `retention`：按保留策略清理历史数据；
//! - `timezone`：业务时区解析与本地日期/午夜换算。

pub mod alerts;
pub mod audit;
pub mod delivery;
pub mod email_codes;
pub mod http;
pub mod mail;
pub mod push;
pub mod qq;
pub mod qq_bind;
pub mod queue;
pub mod retention;
pub mod runtime_settings;
pub mod throttle;
pub mod timezone;
pub mod users;
pub mod wechat;

pub use qq::{QqClient, QqError, QqTarget};
pub use queue::{PushQueue, QueueError, SentGuard};
pub use runtime_settings::{
    RuntimeSettings, SettingGroup, SettingItem, SettingKind, SettingSource, SettingSpec,
    SettingValue,
};
pub use throttle::{AttemptLimiter, LimiterRegistry, RateLimiter};
