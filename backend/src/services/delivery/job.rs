//! 队列中的 delivery leg 任务。

use serde::{Deserialize, Serialize};

use crate::renderer::QqPayload;
use crate::services::delivery::domain::Provider;

/// 单个 leg 最多携带的目标数，与通道单次 fanout 上限一致。
pub const MAX_LEG_TARGETS: usize = 50;
/// 当前队列任务版本。
pub const JOB_VERSION: u8 = 1;

/// provider 无关的渲染结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedLegContent {
    /// QQ 消息类型：0 纯文本 / 2 Markdown；微信只使用文本正文。
    pub msg_type: i32,
    /// 纯文本内容。
    pub content: String,
    /// Markdown 内容。
    #[serde(default)]
    pub markdown: Option<String>,
}

impl RenderedLegContent {
    /// 当前消息正文。
    pub fn text(&self) -> &str {
        if self.msg_type == crate::renderer::MSG_TYPE_MARKDOWN {
            self.markdown.as_deref().unwrap_or_default()
        } else {
            &self.content
        }
    }

    /// 内容预览。
    pub fn preview(&self, max_chars: usize) -> String {
        self.text().chars().take(max_chars).collect()
    }

    /// 完整字符数。
    pub fn content_len(&self) -> usize {
        self.text().chars().count()
    }
}

impl From<QqPayload> for RenderedLegContent {
    fn from(payload: QqPayload) -> Self {
        Self {
            msg_type: payload.msg_type,
            content: payload.content,
            markdown: payload.markdown,
        }
    }
}

/// 一条 delivery leg 的队列任务。
///
/// 任务只携带业务 ID 与渲染结果，不包含任何账号凭据；worker 执行前从数据库
/// 重新加载并解密账号。`target_ids` 是目标 ID 列表而非平台身份，避免队列中
/// 出现 openid、微信 user_id 或 token。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryLegJob {
    /// 任务版本；旧 `PushJob` 缺失该字段，worker 启动校验会拒绝。
    #[serde(default)]
    pub job_version: u8,
    /// delivery 主键。
    pub delivery_id: i64,
    /// delivery leg 主键。
    pub leg_id: i64,
    /// provider。
    pub provider: Provider,
    /// 投递账号 ID。
    pub delivery_account_id: i64,
    /// 账号所有者，用于队列单用户积压计数。
    pub owner_user_id: i64,
    /// 本 leg 的 target ID。
    pub target_ids: Vec<i64>,
    /// 已渲染内容。
    pub content: RenderedLegContent,
    /// 入队时间（Unix 秒）；旧行缺失时反序列化为 0，由判龄直接丢弃。
    #[serde(default)]
    pub enqueued_at: i64,
}

/// 构造 leg 任务时的参数错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// 任务缺少 target。
    #[error("delivery leg 至少需要一个 target")]
    EmptyTargets,
    /// 目标数超过 fanout 上限。
    #[error("delivery leg 的 target 数超过 {0}")]
    TooManyTargets(usize),
    /// ID 必须为正数。
    #[error("{field} 必须为正数")]
    InvalidId { field: &'static str },
    /// provider 无法解析。
    #[error("投递 provider 非法：{0}")]
    InvalidProvider(String),
}

impl DeliveryLegJob {
    /// 构造并规范化任务。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        delivery_id: i64,
        leg_id: i64,
        provider: Provider,
        delivery_account_id: i64,
        owner_user_id: i64,
        mut target_ids: Vec<i64>,
        content: RenderedLegContent,
        enqueued_at: i64,
    ) -> Result<Self, JobError> {
        if delivery_id <= 0 {
            return Err(JobError::InvalidId {
                field: "delivery_id",
            });
        }
        if leg_id <= 0 {
            return Err(JobError::InvalidId { field: "leg_id" });
        }
        if delivery_account_id <= 0 {
            return Err(JobError::InvalidId {
                field: "delivery_account_id",
            });
        }
        if owner_user_id <= 0 {
            return Err(JobError::InvalidId {
                field: "owner_user_id",
            });
        }
        target_ids.sort_unstable();
        target_ids.dedup();
        if target_ids.is_empty() {
            return Err(JobError::EmptyTargets);
        }
        if target_ids.len() > MAX_LEG_TARGETS {
            return Err(JobError::TooManyTargets(MAX_LEG_TARGETS));
        }
        if target_ids.iter().any(|id| *id <= 0) {
            return Err(JobError::InvalidId { field: "target_id" });
        }
        Ok(Self {
            job_version: JOB_VERSION,
            delivery_id,
            leg_id,
            provider,
            delivery_account_id,
            owner_user_id,
            target_ids,
            content,
            enqueued_at,
        })
    }

    /// 判龄是否已超过队列保留窗口。
    pub fn is_expired(&self, now: i64, ttl_seconds: u64) -> bool {
        now.saturating_sub(self.enqueued_at) > ttl_seconds as i64
    }

    /// 是否为当前版本任务。
    pub fn is_current(&self) -> bool {
        self.job_version == JOB_VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content() -> RenderedLegContent {
        RenderedLegContent {
            msg_type: 0,
            content: "消息".to_string(),
            markdown: None,
        }
    }

    fn job(target_ids: Vec<i64>) -> DeliveryLegJob {
        DeliveryLegJob::new(
            1,
            2,
            Provider::Qq,
            3,
            4,
            target_ids,
            content(),
            1_700_000_000,
        )
        .expect("任务应有效")
    }

    #[test]
    fn serde_round_trip_contains_no_credentials() {
        let job = job(vec![9, 7]);
        let json = serde_json::to_value(&job).expect("序列化失败");
        assert_eq!(json["job_version"], JOB_VERSION);
        assert_eq!(json["provider"], "qq");
        assert_eq!(json["target_ids"], serde_json::json!([7, 9]));
        assert!(json.get("app_secret").is_none());
        assert!(json.get("bot_token").is_none());
        assert!(json.get("context_token").is_none());

        let decoded: DeliveryLegJob = serde_json::from_value(json).expect("反序列化失败");
        assert_eq!(decoded, job);
    }

    #[test]
    fn missing_enqueued_at_defaults_to_zero() {
        let value = serde_json::json!({
            "delivery_id": 1,
            "leg_id": 2,
            "provider": "wechat_ilink",
            "delivery_account_id": 3,
            "owner_user_id": 4,
            "target_ids": [5],
            "content": {
                "msg_type": 0,
                "content": "旧任务"
            }
        });
        let decoded: DeliveryLegJob = serde_json::from_value(value).expect("反序列化失败");
        assert_eq!(decoded.enqueued_at, 0);
        assert_eq!(decoded.job_version, 0);
        assert!(!decoded.is_current());
        assert!(decoded.is_expired(1_700_000_100, 900));
    }

    #[test]
    fn target_ids_are_sorted_deduplicated_and_limited() {
        let job = job(vec![3, 1, 3, 2]);
        assert_eq!(job.target_ids, vec![1, 2, 3]);
        assert_eq!(
            DeliveryLegJob::new(1, 2, Provider::Qq, 3, 4, Vec::new(), content(), 0),
            Err(JobError::EmptyTargets)
        );

        let too_many = (1..=MAX_LEG_TARGETS as i64 + 1).collect();
        assert_eq!(
            DeliveryLegJob::new(1, 2, Provider::Qq, 3, 4, too_many, content(), 0),
            Err(JobError::TooManyTargets(MAX_LEG_TARGETS))
        );
    }

    #[test]
    fn invalid_ids_are_rejected() {
        assert_eq!(
            DeliveryLegJob::new(0, 2, Provider::Qq, 3, 4, vec![5], content(), 0),
            Err(JobError::InvalidId {
                field: "delivery_id"
            })
        );
        assert_eq!(
            DeliveryLegJob::new(1, 2, Provider::Qq, 3, 4, vec![0], content(), 0),
            Err(JobError::InvalidId { field: "target_id" })
        );
    }

    #[test]
    fn rendered_content_uses_markdown_when_present() {
        let content = RenderedLegContent {
            msg_type: 2,
            content: String::new(),
            markdown: Some("**消息**".to_string()),
        };
        assert_eq!(content.text(), "**消息**");
        assert_eq!(content.preview(4), "**消息");
        assert_eq!(content.content_len(), 6);
    }
}
