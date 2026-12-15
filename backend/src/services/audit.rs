//! 后台写操作审计。
//!
//! 写入语义：
//! `actor` 为空表示系统操作，`target_id` 统一转成字符串，`detail` 存 JSON。
//!
//! 查询按 `id` 倒序分页，支持动作、操作者、目标、关键词与时间区间过滤；
//! 所有条件都通过绑定参数传入（见 [`crate::db::queries::audit`]）。
//! 列表同时给出操作者用户名与目标的可读描述，供界面直接展示。

use std::collections::HashMap;

use chrono::{NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::MySqlPool;

use crate::db::models::AdminAuditLog;
use crate::db::queries::{self, DEFAULT_PAGE_SIZE, normalize_pagination};
use crate::error::AppError;
use crate::plugins;

/// 一条审计记录的入参。
#[derive(Debug, Clone, Default)]
pub struct AuditEntry<'a> {
    /// 操作者用户 ID；系统操作为 `None`。
    pub actor_user_id: Option<i64>,
    /// 动作，例如 `settings.update`。
    pub action: &'a str,
    /// 目标类型，例如 `system_setting`。
    pub target_type: Option<&'a str>,
    /// 目标 ID。
    pub target_id: Option<String>,
    /// 详情（JSON）。
    pub detail: Option<Value>,
    /// 客户端 IP。
    pub ip: Option<&'a str>,
}

/// 审计日志查询条件。
#[derive(Debug, Clone)]
pub struct AuditQuery {
    /// 页码，从 1 开始。
    pub page: i64,
    /// 每页条数。
    pub page_size: i64,
    /// 动作精确匹配。
    pub action: Option<String>,
    /// 操作者。
    pub actor_user_id: Option<i64>,
    /// 目标类型精确匹配。
    pub target_type: Option<String>,
    /// 目标 ID 精确匹配。
    pub target_id: Option<String>,
    /// 关键词（动作 / 目标 / IP 的模糊匹配）。
    pub keyword: Option<String>,
    /// 起始时间（含）。
    pub since: Option<NaiveDateTime>,
    /// 结束时间（不含）。
    pub until: Option<NaiveDateTime>,
}

impl Default for AuditQuery {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: DEFAULT_PAGE_SIZE,
            action: None,
            actor_user_id: None,
            target_type: None,
            target_id: None,
            keyword: None,
            since: None,
            until: None,
        }
    }
}

/// 一条审计记录的展示信息。
#[derive(Debug, Clone)]
pub struct AuditLogView {
    /// 原始行。
    pub row: AdminAuditLog,
    /// 操作者用户名；系统操作为 `None`。
    pub actor_name: Option<String>,
    /// 目标的可读描述，例如 `机器人 MyBot（#3）`。
    pub target_label: String,
}

/// 一页审计日志。
#[derive(Debug, Clone)]
pub struct AuditPage {
    /// 当前页记录。
    pub items: Vec<AuditLogView>,
    /// 满足条件的总记录数。
    pub total: i64,
    /// 实际生效的页码（至少 1）。
    pub page: i64,
    /// 实际生效的每页条数（已按上限截断）。
    pub page_size: i64,
}

/// 写入一条审计记录（独立连接）。
pub async fn record_audit(pool: &MySqlPool, entry: AuditEntry<'_>) -> Result<(), AppError> {
    record_audit_on(pool, entry).await
}

/// 在指定执行器（连接池或事务）上写入审计记录。
///
/// 管理端修改账号时需要与业务更新同一事务提交，因此单独暴露该变体。
pub async fn record_audit_on<'e, E>(executor: E, entry: AuditEntry<'_>) -> Result<(), AppError>
where
    E: sqlx::Executor<'e, Database = sqlx::MySql>,
{
    let new_entry = queries::audit::NewAuditLog {
        actor_user_id: entry.actor_user_id,
        action: entry.action,
        target_type: entry.target_type,
        target_id: entry.target_id.as_deref(),
        detail: entry.detail.as_ref(),
        ip: entry.ip,
        created_at: Utc::now().naive_utc(),
    };
    queries::audit::insert(executor, &new_entry).await?;
    Ok(())
}

/// 分页查询审计日志。
pub async fn list_audits(pool: &MySqlPool, query: &AuditQuery) -> Result<AuditPage, AppError> {
    let (page_size, offset) = normalize_pagination(query.page, query.page_size);
    let page = query.page.max(1);

    let filter = queries::audit::AuditFilter {
        action: optional_text(query.action.as_deref()),
        actor_user_id: query.actor_user_id,
        target_type: optional_text(query.target_type.as_deref()),
        target_id: optional_text(query.target_id.as_deref()),
        keyword: optional_text(query.keyword.as_deref()),
        since: query.since,
        until: query.until,
    };

    let total = queries::audit::count(pool, &filter).await?;
    let items = if total == 0 {
        Vec::new()
    } else {
        let rows = queries::audit::list(pool, &filter, page_size, offset).await?;
        let names = TargetNames::load(pool, rows.iter().map(|(row, _)| row)).await?;
        rows.into_iter()
            .map(|(row, actor_name)| AuditLogView {
                target_label: names.label(&row),
                actor_name,
                row,
            })
            .collect()
    };
    Ok(AuditPage {
        items,
        total,
        page,
        page_size,
    })
}

/// 过滤条件里的空字符串按「不过滤」处理，并去掉首尾空白。
fn optional_text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 一页记录涉及的各目标类型的名称缓存，用于生成目标描述。
#[derive(Default)]
struct TargetNames {
    users: HashMap<i64, String>,
    bots: HashMap<i64, String>,
    /// 通道 ID →（接入平台, legacy 机器人 ID）。
    channels: HashMap<i64, (String, Option<i64>)>,
    custom_plugins: HashMap<String, String>,
    oauth_providers: HashMap<String, String>,
}

impl TargetNames {
    /// 批量解析一页记录涉及的目标名称；每种类型至多查询一次。
    async fn load<'a>(
        pool: &MySqlPool,
        rows: impl Iterator<Item = &'a AdminAuditLog>,
    ) -> Result<Self, AppError> {
        let mut user_ids = Vec::new();
        let mut bot_ids = Vec::new();
        let mut channel_ids = Vec::new();
        let mut slugs = Vec::new();
        let mut provider_keys = Vec::new();
        for row in rows {
            let Some(target_id) = row.target_id.as_deref() else {
                continue;
            };
            match row.target_type.as_deref() {
                Some("user") => user_ids.extend(parse_id(target_id)),
                Some("bot_profile") => bot_ids.extend(parse_id(target_id)),
                Some("channel") => channel_ids.extend(parse_id(target_id)),
                Some("custom_plugin") => slugs.push(target_id),
                Some("oauth_provider") => provider_keys.push(target_id),
                _ => {}
            }
        }
        sorted_unique(&mut user_ids);
        sorted_unique(&mut bot_ids);
        sorted_unique(&mut channel_ids);
        sorted_unique(&mut slugs);
        sorted_unique(&mut provider_keys);

        let channels = queries::audit::channel_refs(pool, &channel_ids).await?;
        bot_ids.extend(channels.values().filter_map(|(_, bot_id)| *bot_id));
        sorted_unique(&mut bot_ids);

        Ok(Self {
            users: queries::audit::user_names(pool, &user_ids).await?,
            bots: queries::audit::bot_names(pool, &bot_ids).await?,
            channels,
            custom_plugins: queries::audit::custom_plugin_names(pool, &slugs).await?,
            oauth_providers: queries::audit::oauth_provider_names(pool, &provider_keys).await?,
        })
    }

    /// 目标的可读描述；目标已不存在时在描述里注明。
    fn label(&self, row: &AdminAuditLog) -> String {
        let Some(target_type) = row.target_type.as_deref() else {
            return "—".to_string();
        };
        let target_id = row.target_id.as_deref();
        match target_type {
            "bot_profile" => match target_id.and_then(parse_id) {
                Some(id) => named("机器人", id, self.bots.get(&id)),
                None => "机器人".to_string(),
            },
            "channel" => match target_id.and_then(parse_id) {
                Some(id) => match self.channels.get(&id) {
                    Some((hook_type, bot_id)) => {
                        let platform = plugin_name(hook_type).unwrap_or_else(|| hook_type.clone());
                        match *bot_id {
                            Some(bot_id) => {
                                let bot = self
                                    .bots
                                    .get(&bot_id)
                                    .map_or_else(|| format!("#{bot_id}"), Clone::clone);
                                format!("通道 #{id}（{platform} · 机器人 {bot}）")
                            }
                            None => format!("通道 #{id}（{platform}）"),
                        }
                    }
                    None => format!("通道 #{id}（已删除）"),
                },
                None => "通道".to_string(),
            },
            "user" => match target_id.and_then(parse_id) {
                Some(id) => named("用户", id, self.users.get(&id)),
                None => match detail_text(row, "account") {
                    Some(account) => format!("用户 {account}"),
                    None => "用户".to_string(),
                },
            },
            "plugin" => match target_id {
                Some(id) => match plugin_name(id) {
                    Some(name) => format!("插件 {name}（{id}）"),
                    None => format!("插件 {id}"),
                },
                None => "插件".to_string(),
            },
            "custom_plugin" => match target_id {
                Some(slug) => match self.custom_plugins.get(slug) {
                    Some(name) => format!("自定义插件 {name}（{slug}）"),
                    None => format!("自定义插件 {slug}（已删除）"),
                },
                None => "自定义插件".to_string(),
            },
            "invite" => match target_id.and_then(parse_id) {
                Some(id) => match detail_text(row, "email") {
                    Some(email) => format!("邀请码 #{id}（{email}）"),
                    None => format!("邀请码 #{id}"),
                },
                None => "邀请码".to_string(),
            },
            "oauth_provider" => match target_id {
                Some(key) => match self.oauth_providers.get(key) {
                    Some(name) => format!("OAuth 提供方 {name}（{key}）"),
                    None => format!("OAuth 提供方 {key}（已删除）"),
                },
                None => "OAuth 提供方".to_string(),
            },
            "oauth_identity" => match target_id {
                Some(id) => match detail_text(row, "provider") {
                    Some(provider) => format!("OAuth 身份 {provider} / {id}"),
                    None => format!("OAuth 身份 {id}"),
                },
                None => "OAuth 身份".to_string(),
            },
            "passkey" => match target_id {
                Some(id) => format!("通行密钥 {id}"),
                None => "通行密钥".to_string(),
            },
            "system_setting" => match setting_keys(row) {
                Some(keys) => format!("系统设置：{keys}"),
                None => "系统设置".to_string(),
            },
            _ => match target_id {
                Some(id) => format!("{target_type} / {id}"),
                None => target_type.to_string(),
            },
        }
    }
}

/// 目标 ID 解析为数值主键；非数值 ID 返回 `None`。
fn parse_id(target_id: &str) -> Option<i64> {
    target_id.parse().ok()
}

/// 排序去重，避免批量查询重复绑定同一参数。
fn sorted_unique<T: Ord>(items: &mut Vec<T>) {
    items.sort_unstable();
    items.dedup();
}

/// `类型 名称（#ID）`；名称查不到说明目标已不存在。
fn named(kind: &str, id: i64, name: Option<&String>) -> String {
    match name {
        Some(name) => format!("{kind} {name}（#{id}）"),
        None => format!("{kind} #{id}（已删除）"),
    }
}

/// 插件展示名；注册表里没有时返回 `None`。
fn plugin_name(id: &str) -> Option<String> {
    plugins::registry()
        .get(id)
        .map(|plugin| plugin.meta().name.to_string())
}

/// `detail` 顶层字段的字符串值。
fn detail_text<'a>(row: &'a AdminAuditLog, key: &str) -> Option<&'a str> {
    row.detail.as_ref()?.get(key)?.as_str()
}

/// `detail.values` 里的配置项名称，以「、」连接。
fn setting_keys(row: &AdminAuditLog) -> Option<String> {
    let keys = row.detail.as_ref()?.get("values")?.as_object()?;
    if keys.is_empty() {
        return None;
    }
    Some(keys.keys().cloned().collect::<Vec<_>>().join("、"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_query_is_first_page() {
        let query = AuditQuery::default();
        assert_eq!(query.page, 1);
        assert_eq!(query.page_size, DEFAULT_PAGE_SIZE);
        assert!(query.action.is_none());
        assert!(query.actor_user_id.is_none());
        assert!(query.since.is_none());
    }

    #[test]
    fn empty_filters_are_dropped() {
        assert_eq!(optional_text(None), None);
        assert_eq!(optional_text(Some("")), None);
        assert_eq!(optional_text(Some("   ")), None);
        assert_eq!(optional_text(Some("  user.update ")), Some("user.update"));
    }

    #[test]
    fn pagination_is_clamped() {
        let (page_size, offset) = normalize_pagination(0, 0);
        assert_eq!(page_size, DEFAULT_PAGE_SIZE);
        assert_eq!(offset, 0);

        let (page_size, offset) = normalize_pagination(3, 50);
        assert_eq!(page_size, 50);
        assert_eq!(offset, 100);

        let (page_size, _) = normalize_pagination(1, i64::MAX);
        assert_eq!(page_size, queries::MAX_PAGE_SIZE);
    }

    fn row(
        target_type: Option<&str>,
        target_id: Option<&str>,
        detail: Option<Value>,
    ) -> AdminAuditLog {
        AdminAuditLog {
            id: 1,
            actor_user_id: None,
            action: "test.action".to_string(),
            target_type: target_type.map(str::to_string),
            target_id: target_id.map(str::to_string),
            detail,
            ip: None,
            created_at: Utc::now().naive_utc(),
        }
    }

    #[test]
    fn target_label_names_existing_and_deleted_targets() {
        let names = TargetNames {
            users: HashMap::from([(2, "alice".to_string())]),
            bots: HashMap::from([(3, "MyBot".to_string())]),
            ..TargetNames::default()
        };
        assert_eq!(
            names.label(&row(Some("bot_profile"), Some("3"), None)),
            "机器人 MyBot（#3）"
        );
        assert_eq!(
            names.label(&row(Some("bot_profile"), Some("9"), None)),
            "机器人 #9（已删除）"
        );
        assert_eq!(
            names.label(&row(Some("user"), Some("2"), None)),
            "用户 alice（#2）"
        );
        assert_eq!(
            names.label(&row(Some("plugin"), Some("feishu"), None)),
            "插件 飞书（feishu）"
        );
        assert_eq!(names.label(&row(None, None, None)), "—");
        assert_eq!(
            names.label(&row(Some("mystery"), Some("x"), None)),
            "mystery / x"
        );
    }

    #[test]
    fn target_label_describes_channel_with_platform_and_bot() {
        let names = TargetNames {
            bots: HashMap::from([(3, "MyBot".to_string())]),
            channels: HashMap::from([(5, ("feishu".to_string(), Some(3)))]),
            ..TargetNames::default()
        };
        assert_eq!(
            names.label(&row(Some("channel"), Some("5"), None)),
            "通道 #5（飞书 · 机器人 MyBot）"
        );
        assert_eq!(
            names.label(&row(Some("channel"), Some("6"), None)),
            "通道 #6（已删除）"
        );
    }

    #[test]
    fn target_label_falls_back_to_detail() {
        let names = TargetNames::default();
        let login_failed = row(
            Some("user"),
            None,
            Some(serde_json::json!({"account": "a@example.com"})),
        );
        assert_eq!(names.label(&login_failed), "用户 a@example.com");

        let settings = row(
            Some("system_setting"),
            None,
            Some(serde_json::json!({"values": {"smtp_host": "smtp.example.com", "smtp_port": 25}})),
        );
        assert_eq!(names.label(&settings), "系统设置：smtp_host、smtp_port");
    }
}
