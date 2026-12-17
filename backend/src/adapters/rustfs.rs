//! RustFS 桶事件通知负载解析。
//!
//! RustFS 使用 S3 兼容信封：外层 `TargetLog` 是 PascalCase 的 `EventName` /
//! `Key` / `Records`，`Records[0]` 才是 camelCase 的 S3 事件。外层 `Key` 已经是
//! `bucket/对象` 的解码结果，内层 `s3.object.key` 仍是百分号编码，因此优先读外层。

use serde_json::{Map, Value};

use crate::markdown::strip_html;

use super::base::{
    Adapter, AdapterError, FMT_MARKDOWN, UnifiedMessage, first_truthy_str, object_field, stripped,
    stripped_field,
};

/// 对象键等外部文本的最大展示长度。
const INLINE_LIMIT: usize = 200;

/// 精确事件名 → 中文动作。
const EVENT_LABELS: &[(&str, &str)] = &[
    ("s3:ObjectCreated:Put", "上传"),
    ("s3:ObjectCreated:Post", "表单上传"),
    ("s3:ObjectCreated:Copy", "复制"),
    ("s3:ObjectCreated:CompleteMultipartUpload", "分片合并上传"),
    ("s3:ObjectCreated:PutRetention", "上传（设置保留）"),
    ("s3:ObjectCreated:PutLegalHold", "上传（合规锁定）"),
    ("s3:ObjectRemoved:Delete", "删除"),
    ("s3:ObjectRemoved:DeleteMarkerCreated", "创建删除标记"),
    ("s3:ObjectRemoved:DeleteAllVersions", "删除全部版本"),
    ("s3:ObjectAccessed:Get", "读取"),
    ("s3:ObjectAccessed:Head", "读取元数据"),
    ("s3:ObjectAccessed:Attributes", "读取属性"),
    ("s3:ObjectTagging:Put", "设置标签"),
    ("s3:ObjectTagging:Delete", "删除标签"),
    ("s3:ObjectAcl:Put", "设置 ACL"),
    ("s3:ObjectRestore:Post", "发起恢复"),
    ("s3:ObjectRestore:Completed", "恢复完成"),
    ("s3:ObjectTransition:Complete", "分层完成"),
    ("s3:ObjectTransition:Failed", "分层失败"),
];

/// 前缀事件名 → 中文动作；精确表未命中时按前缀归类。
const EVENT_PREFIXES: &[(&str, &str)] = &[
    ("s3:ObjectReplication", "复制"),
    ("s3:LifecycleExpiration", "生命周期过期"),
    ("s3:LifecycleTransition", "生命周期转换"),
    ("s3:IntelligentTiering", "智能分层"),
    ("s3:BucketCreated", "创建桶"),
    ("s3:BucketRemoved", "删除桶"),
    ("s3:Scanner", "扫描告警"),
];

/// RustFS 适配器。
#[derive(Debug, Default, Clone, Copy)]
pub struct RustFSAdapter;

impl RustFSAdapter {
    /// 构造适配器。
    pub fn new() -> Self {
        Self
    }
}

impl Adapter for RustFSAdapter {
    fn parse(&self, payload: &Value, _event: &str) -> Result<UnifiedMessage, AdapterError> {
        let log = payload
            .as_object()
            .ok_or_else(|| AdapterError::payload("负载必须是 JSON 对象"))?;
        let Some(records) = log
            .get("Records")
            .and_then(Value::as_array)
            .filter(|records| !records.is_empty())
        else {
            return Err(AdapterError::payload("RustFS 事件缺少 Records"));
        };
        let record = records[0]
            .as_object()
            .ok_or_else(|| AdapterError::payload("Records 项必须是 JSON 对象"))?;

        // 事件名在记录里；外层 TargetLog 的 EventName 只在记录缺失时兜底
        // （RustFS 的 Everything 会序列化成空串，first_truthy_str 会跳过）。
        let event_name = first_truthy_str(Some(record), &["eventName"])
            .or_else(|| first_truthy_str(Some(log), &["EventName"]))
            .map(str::to_string)
            .ok_or_else(|| AdapterError::payload("RustFS 事件缺少事件名"))?;

        let s3 = object_field(record, "s3");
        let bucket = stripped_field(s3.and_then(|s3| object_field(s3, "bucket")), "name");
        let object = s3.and_then(|s3| object_field(s3, "object"));
        let key = resolve_key(log, s3, &bucket);

        let size = object
            .and_then(|object| object.get("size"))
            .and_then(Value::as_u64);
        let etag = stripped_field(object, "eTag");
        let version = stripped_field(object, "versionId");
        let content_type = stripped_field(object, "contentType");
        let event_time = stripped(record, "eventTime");
        let actor = {
            let principal = stripped_field(object_field(record, "userIdentity"), "principalId");
            if principal.is_empty() {
                stripped_field(object_field(record, "source"), "userAgent")
            } else {
                principal
            }
        };

        let action = action_for(&event_name);
        let title = if bucket.is_empty() {
            format!("RustFS · {action}")
        } else {
            format!("{bucket} · {action}")
        };

        // 删除类与桶级事件本就没有 size / eTag / contentType，按字段存在性输出，
        // 不补占位符，避免把「没有」读成「为空」。
        let mut lines = vec![format!("- **事件**：`{}`", inline(&event_name))];
        if let Some(key) = key.as_deref() {
            lines.push(format!("- **对象**：`{}`", inline(key)));
        }
        if let Some(size) = size {
            lines.push(format!("- **大小**：{}", size_text(size)));
        }
        if !etag.is_empty() {
            lines.push(format!("- **ETag**：`{}`", inline(&etag)));
        }
        if !version.is_empty() {
            lines.push(format!("- **版本**：`{}`", inline(&version)));
        }
        if !content_type.is_empty() {
            lines.push(format!("- **内容类型**：`{}`", inline(&content_type)));
        }
        if !actor.is_empty() {
            lines.push(format!("- **操作方**：`{}`", inline(&actor)));
        }
        if !event_time.is_empty() {
            lines.push(format!("- **时间**：{}", inline(&event_time)));
        }
        if records.len() > 1 {
            lines.push(format!("- 另有 {} 条事件", records.len() - 1));
        }

        Ok(UnifiedMessage {
            fmt: FMT_MARKDOWN.to_string(),
            title: Some(title),
            body: lines.join("\n"),
            source_msgtype: event_name,
            ..UnifiedMessage::default()
        })
    }
}

/// 事件名 → 中文动作；未收录的事件保留原始事件名，避免升级后丢消息。
fn action_for(event: &str) -> String {
    if let Some(label) = EVENT_LABELS
        .iter()
        .copied()
        .find_map(|(name, label)| (name == event).then_some(label))
    {
        return label.to_string();
    }
    if let Some(label) = EVENT_PREFIXES
        .iter()
        .copied()
        .find_map(|(prefix, label)| event.starts_with(prefix).then_some(label))
    {
        return label.to_string();
    }
    event.to_string()
}

/// 取对象键：外层 `Key` 去掉 `bucket/` 前缀优先，否则解码 `s3.object.key`。
fn resolve_key(
    log: &Map<String, Value>,
    s3: Option<&Map<String, Value>>,
    bucket: &str,
) -> Option<String> {
    if let Some(key) = log.get("Key").and_then(Value::as_str) {
        let key = key.trim();
        // 只有确实是 bucket/对象 时才采用外层值；桶级事件这里是裸桶名或空串，
        // 不能当成对象键。
        let candidate = if bucket.is_empty() {
            Some(key)
        } else {
            key.strip_prefix(bucket)
                .and_then(|rest| rest.strip_prefix('/'))
        };
        if let Some(candidate) = candidate
            && !candidate.is_empty()
        {
            return Some(candidate.to_string());
        }
    }
    let encoded = s3
        .and_then(|s3| object_field(s3, "object"))
        .map(|object| stripped(object, "key"))?;
    let decoded = decode_object_key(&encoded);
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

/// 解码 `s3.object.key` 的百分号编码。
///
/// 只处理 `%XX`：RustFS 用 form_urlencoded 编码，字面量 + 会写成 %2B，
/// 所以裸 + 按字面量保留，不去猜它是空格。
fn decode_object_key(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            out.push(high << 4 | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 单个十六进制字符的数值；非十六进制返回 None。
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 字节数转人类可读大小。
fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 把外部字符串压成行内代码里的安全片段。
///
/// 键与操作方来自远端：先剥 HTML 标签，把控制字符与换行折成空格，再用撇号替换
/// 反引号（否则会提前闭合代码段），最后按字符截断。清洗后的结果仍会经过
/// sanitize_markdown，这里只是让展示不依赖下游兜底。
fn inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in strip_html(raw).chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(if ch == '`' { '\'' } else { ch });
    }
    if out.chars().count() <= INLINE_LIMIT {
        return out;
    }
    let mut truncated: String = out.chars().take(INLINE_LIMIT - 1).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(event: &str, bucket: &str, object: Value) -> Value {
        serde_json::json!({
            "eventName": event,
            "eventTime": "2026-12-05T09:21:33.482Z",
            "userIdentity": { "principalId": "alice" },
            "s3": {
                "bucket": { "name": bucket },
                "object": object,
            },
        })
    }

    fn target_log(event: &str, key: &str, record: Value) -> Value {
        serde_json::json!({ "EventName": event, "Key": key, "Records": [record] })
    }

    #[test]
    fn parses_object_created_as_markdown() {
        let payload = target_log(
            "s3:ObjectCreated:Put",
            "photos/a.png",
            record(
                "s3:ObjectCreated:Put",
                "photos",
                serde_json::json!({
                    "key": "a.png",
                    "size": 1536,
                    "eTag": "d41d8cd9",
                    "contentType": "image/png",
                }),
            ),
        );
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.fmt, FMT_MARKDOWN);
        assert_eq!(message.title.as_deref(), Some("photos · 上传"));
        assert_eq!(message.source_msgtype, "s3:ObjectCreated:Put");
        assert_eq!(
            message.body,
            "- **事件**：`s3:ObjectCreated:Put`\n\
             - **对象**：`a.png`\n\
             - **大小**：1.5 KiB\n\
             - **ETag**：`d41d8cd9`\n\
             - **内容类型**：`image/png`\n\
             - **操作方**：`alice`\n\
             - **时间**：2026-12-05T09:21:33.482Z"
        );
    }

    #[test]
    fn delete_event_omits_missing_object_metadata() {
        let payload = serde_json::json!({
            "Records": [record(
                "s3:ObjectRemoved:Delete",
                "logs",
                serde_json::json!({ "key": "gone.txt", "versionId": "v9" }),
            )],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("logs · 删除"));
        assert_eq!(
            message.body,
            "- **事件**：`s3:ObjectRemoved:Delete`\n\
             - **对象**：`gone.txt`\n\
             - **版本**：`v9`\n\
             - **操作方**：`alice`\n\
             - **时间**：2026-12-05T09:21:33.482Z"
        );
    }

    #[test]
    fn outer_key_wins_and_drops_bucket_prefix() {
        let payload = target_log(
            "s3:ObjectCreated:Copy",
            "photos/dir/photo.png",
            record(
                "s3:ObjectCreated:Copy",
                "photos",
                serde_json::json!({ "key": "dir%2Fother.png" }),
            ),
        );
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("photos · 复制"));
        assert!(
            message.body.contains("- **对象**：`dir/photo.png`"),
            "{}",
            message.body
        );
    }

    #[test]
    fn inner_key_is_percent_decoded() {
        let payload = serde_json::json!({
            "Records": [record(
                "s3:ObjectCreated:Put",
                "docs",
                serde_json::json!({ "key": "dir%2F报告%20100%25%2B.txt" }),
            )],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert!(
            message.body.contains("`dir/报告 100%+.txt`"),
            "{}",
            message.body
        );
    }

    #[test]
    fn multi_part_upload_uses_specific_label() {
        let payload = serde_json::json!({
            "Records": [record(
                "s3:ObjectCreated:CompleteMultipartUpload",
                "big",
                serde_json::json!({ "key": "video.mkv" }),
            )],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("big · 分片合并上传"));
    }

    #[test]
    fn accessed_event_uses_specific_label() {
        let payload = serde_json::json!({
            "Records": [record("s3:ObjectAccessed:Head", "b", serde_json::json!({ "key": "x" }))],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("b · 读取元数据"));
    }

    #[test]
    fn lifecycle_expiration_uses_prefix_label() {
        let payload = serde_json::json!({
            "Records": [record(
                "s3:LifecycleExpiration:Delete",
                "b",
                serde_json::json!({ "key": "x" }),
            )],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("b · 生命周期过期"));
    }

    #[test]
    fn unknown_event_keeps_raw_name() {
        let payload = serde_json::json!({
            "Records": [record("s3:SomethingNew", "b", serde_json::json!({ "key": "x" }))],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("b · s3:SomethingNew"));
    }

    #[test]
    fn bucket_event_without_object_omits_object_line() {
        let payload = target_log(
            "s3:BucketCreated:Put",
            "archive",
            record("s3:BucketCreated:Put", "archive", serde_json::json!({})),
        );
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("archive · 创建桶"));
        assert!(!message.body.contains("**对象**"), "{}", message.body);
    }

    #[test]
    fn object_key_markup_is_neutralized() {
        let payload = target_log(
            "s3:ObjectRemoved:Delete",
            "b/line\nbreak`tick<b>bold</b>",
            record(
                "s3:ObjectRemoved:Delete",
                "b",
                serde_json::json!({ "key": "ignored" }),
            ),
        );
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert!(
            message.body.contains("- **对象**：`line break'tickbold`"),
            "{}",
            message.body
        );
    }

    #[test]
    fn extra_records_are_summarized() {
        let payload = serde_json::json!({
            "Records": [
                record("s3:ObjectCreated:Put", "b", serde_json::json!({ "key": "a.txt" })),
                record("s3:ObjectCreated:Put", "b", serde_json::json!({ "key": "b.txt" })),
            ],
        });
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert!(
            message.body.ends_with("- 另有 1 条事件"),
            "{}",
            message.body
        );
    }

    #[test]
    fn missing_records_is_rejected() {
        let error = RustFSAdapter
            .parse(
                &serde_json::json!({ "EventName": "s3:ObjectCreated:Put" }),
                "",
            )
            .expect_err("缺少 Records 必须报错");
        assert_eq!(error.to_string(), "RustFS 事件缺少 Records");
    }

    #[test]
    fn non_object_payload_is_rejected() {
        let error = RustFSAdapter
            .parse(&serde_json::json!([]), "")
            .expect_err("非对象负载必须报错");
        assert_eq!(error.to_string(), "负载必须是 JSON 对象");
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(1023), "1023 B");
        assert_eq!(size_text(1024), "1.0 KiB");
        assert_eq!(size_text(1024 * 1024 * 3 / 2), "1.5 MiB");
    }

    #[test]
    fn outer_key_without_bucket_prefix_falls_back_to_inner_key() {
        let payload = target_log(
            "s3:ObjectCreated:Put",
            "not-the-bucket/obj.txt",
            record(
                "s3:ObjectCreated:Put",
                "photos",
                serde_json::json!({ "key": "dir%2Finner.txt" }),
            ),
        );
        let message = RustFSAdapter.parse(&payload, "").expect("解析成功");
        assert_eq!(message.title.as_deref(), Some("photos · 上传"));
        assert!(
            message.body.contains("- **对象**：`dir/inner.txt`"),
            "外层 Key 不含桶前缀时必须回退内层 key：{}",
            message.body
        );
    }
}
