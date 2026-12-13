//! 用户 openid 扫码绑定：回调签名、一次性绑定码与默认目标合并。
//!
//! QQ 机器人回调使用 Ed25519：把 AppSecret 按字节循环填充到 32 字节作为 seed，
//! 由此生成密钥对。`op = 13` 的回调地址验证对 `event_ts + plain_token` 签名；
//! 普通事件对 `X-Signature-Timestamp + HTTP Body` 验签，结果均以十六进制传输。
//!
//! 绑定链路本身不保存 QQ 凭据：管理台向 QQ 换取带 `callback_data` 的分享链接，
//! 用户扫码添加机器人后由 `FRIEND_ADD` 的 `scene_param` 回传绑定码；已是好友的
//! 用户则在单聊中发送同一个绑定码。两种事件最终都落到 [`complete_binding`]。

use chrono::NaiveDateTime;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde_json::{Value, json};
use sqlx::MySqlPool;

use crate::db::models::{BIND_STATUS_BOUND, BIND_STATUS_PENDING};
use crate::db::queries;
use crate::error::AppError;

/// 绑定码有效期（秒）。
pub const BIND_CODE_TTL_SECONDS: i64 = 600;
/// 绑定码长度。
pub const BIND_CODE_LEN: usize = 8;
/// 默认用户 openid 上限；与后台机器人编辑校验保持一致。
pub const MAX_DEFAULT_OPENIDS: usize = 50;
/// 绑定码字符集：去掉 0/O、1/I 等易混淆字符。
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 从 AppSecret 派生 32 字节 Ed25519 seed；空密钥返回 `None`。
///
/// 与官方 Go 示例等价：`strings.Repeat(secret, 2)` 直到长度不小于 32 再截断，
/// 即按字节循环填充。
pub fn seed_from_secret(secret: &str) -> Option<[u8; 32]> {
    let bytes = secret.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut seed = [0_u8; 32];
    for (index, slot) in seed.iter_mut().enumerate() {
        *slot = bytes[index % bytes.len()];
    }
    Some(seed)
}

/// 生成 `op = 13` 回调地址验证签名（十六进制）。
pub fn validation_signature(secret: &str, event_ts: &str, plain_token: &str) -> Option<String> {
    let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed_from_secret(secret)?).ok()?;
    let mut message = Vec::with_capacity(event_ts.len() + plain_token.len());
    message.extend_from_slice(event_ts.as_bytes());
    message.extend_from_slice(plain_token.as_bytes());
    Some(hex_encode(key_pair.sign(&message).as_ref()))
}

/// 验证事件回调签名：签名体为 `timestamp + body`。
pub fn verify_event_signature(
    secret: &str,
    timestamp: &str,
    body: &[u8],
    signature_hex: &str,
) -> bool {
    let Some(seed) = seed_from_secret(secret) else {
        return false;
    };
    let Ok(key_pair) = Ed25519KeyPair::from_seed_unchecked(&seed) else {
        return false;
    };
    let Some(signature) = hex_decode(signature_hex) else {
        return false;
    };
    if signature.len() != 64 {
        return false;
    }
    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.extend_from_slice(body);
    UnparsedPublicKey::new(&ED25519, key_pair.public_key().as_ref())
        .verify(&message, &signature)
        .is_ok()
}

/// 生成一次性绑定码。
///
/// 使用 UUID v4 的随机字节映射到不含易混淆字符的字母表，8 位约 40 bit 熵。
pub fn generate_code() -> String {
    let bytes = uuid::Uuid::new_v4();
    bytes
        .as_bytes()
        .iter()
        .take(BIND_CODE_LEN)
        .map(|byte| CODE_ALPHABET[*byte as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

/// 从单聊消息内容中提取绑定码。
///
/// 兼容 `绑定 ABCDEFGH`、`绑定码：ABCDEFGH` 与裸码 `ABCDEFGH`；只接受
/// 长度为 [`BIND_CODE_LEN`] 且全部落在 [`CODE_ALPHABET`] 的 ASCII 片段。
pub fn parse_bind_code(content: &str) -> Option<String> {
    content
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| token.len() == BIND_CODE_LEN)
        .find_map(|token| {
            let code: String = token.chars().map(|ch| ch.to_ascii_uppercase()).collect();
            code.bytes()
                .all(|byte| CODE_ALPHABET.contains(&byte))
                .then_some(code)
        })
}

/// 合并默认 openid 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// 合并后的 JSON 数组。
    pub value: Value,
    /// 是否新增了 openid。
    pub added: bool,
    /// 是否因达到上限而未能新增。
    pub full: bool,
}

/// 把 openid 追加到默认目标 JSON 数组，保持原有顺序并去重。
pub fn merge_default_openid(existing: &Value, openid: &str, max: usize) -> MergeResult {
    let mut items: Vec<String> = existing
        .as_array()
        .map(|array| {
            array
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    if items.iter().any(|item| item == openid) {
        return MergeResult {
            value: Value::Array(items.into_iter().map(Value::String).collect()),
            added: false,
            full: false,
        };
    }
    if items.len() >= max {
        return MergeResult {
            value: existing.clone(),
            added: false,
            full: true,
        };
    }
    items.push(openid.to_string());
    MergeResult {
        value: Value::Array(items.into_iter().map(Value::String).collect()),
        added: true,
        full: false,
    }
}

/// 一次性绑定码是否已过期。
pub fn is_expired(expires_at: NaiveDateTime, now: NaiveDateTime) -> bool {
    expires_at <= now
}

/// 绑定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindOutcome {
    /// 已写入默认目标。
    Bound {
        /// 绑定的用户 openid。
        openid: String,
    },
    /// 该绑定码此前已经完成绑定。
    AlreadyBound {
        /// 已绑定的用户 openid。
        openid: String,
    },
    /// 绑定码不存在、不属于该机器人或已过期。
    Unavailable,
    /// 默认目标已达到上限，未写入。
    Full,
}

/// 用回调事件中的绑定码完成一次绑定。
///
/// `app_id` 取自回调请求头，用于确认绑定会话确实属于该机器人；`openid` 由
/// 平台事件给出，不接受任何客户端输入。写入与状态更新在同一事务内完成，
/// 并通过 `status = pending AND expires_at > now` 保证幂等。
///
/// 机器人行以 `FOR UPDATE` 读取：默认目标是整列写回，不加锁时不同绑定码的
/// 并发回调会各自基于旧快照合并，后提交者覆盖先提交者。
pub async fn complete_binding(
    pool: &MySqlPool,
    app_id: &str,
    code: &str,
    openid: &str,
    now: NaiveDateTime,
) -> Result<BindOutcome, AppError> {
    let mut tx = pool.begin().await?;
    let Some(session) = queries::qq_bind::find_by_code(&mut *tx, code).await? else {
        return Ok(BindOutcome::Unavailable);
    };
    let Some(bot) = queries::bots::find_by_id_for_update(&mut *tx, session.bot_profile_id).await?
    else {
        return Ok(BindOutcome::Unavailable);
    };
    // 绑定码只对生成它的机器人有效：回调头里的 AppID 必须与机器人一致。
    if bot.qq_appid != app_id {
        return Ok(BindOutcome::Unavailable);
    }
    if session.status == BIND_STATUS_BOUND {
        return Ok(BindOutcome::AlreadyBound {
            openid: session.bound_openid.unwrap_or_else(|| openid.to_string()),
        });
    }
    if is_expired(session.expires_at, now) {
        return Ok(BindOutcome::Unavailable);
    }

    let merged = merge_default_openid(&bot.default_openids, openid, MAX_DEFAULT_OPENIDS);
    if merged.full {
        return Ok(BindOutcome::Full);
    }
    if merged.added {
        queries::bots::update_default_openids(&mut *tx, bot.id, &merged.value).await?;
    }
    // 并发回调（平台重试）可能已先把会话标记为 bound：此时必须回滚，避免用
    // 基于旧快照算出的 openid 列表覆盖对方的写入。
    if queries::qq_bind::mark_bound(&mut *tx, session.id, openid, now).await? == 0 {
        tx.rollback().await?;
        return Ok(BindOutcome::Unavailable);
    }
    tx.commit().await?;

    if merged.added {
        tracing::info!(bot_id = bot.id, app_id, "扫码绑定已写入默认用户 openid");
    } else {
        tracing::info!(bot_id = bot.id, app_id, "扫码绑定的 openid 已存在");
    }
    Ok(BindOutcome::Bound {
        openid: openid.to_string(),
    })
}

/// 查询绑定码当前状态，供管理台轮询。
pub async fn binding_status(
    pool: &MySqlPool,
    bot_profile_id: i64,
    code: &str,
    now: NaiveDateTime,
) -> Result<Option<Value>, AppError> {
    let Some(session) = queries::qq_bind::find_for_bot(pool, bot_profile_id, code).await? else {
        return Ok(None);
    };
    let status = if session.status == BIND_STATUS_PENDING && is_expired(session.expires_at, now) {
        "expired"
    } else {
        session.status.as_str()
    };
    Ok(Some(json!({
        "status": status,
        "openid": session.bound_openid,
        "expires_at": session.expires_at,
    })))
}

/// 十六进制编码。
fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(nibble_to_hex(byte >> 4));
        output.push(nibble_to_hex(byte & 0x0f));
    }
    output
}

/// 十六进制解码；奇数长度或非法字符返回 `None`。
fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some((hex_to_nibble(pair[0])? << 4) | hex_to_nibble(pair[1])?))
        .collect()
}

fn nibble_to_hex(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        _ => (b'a' + value - 10) as char,
    }
}

fn hex_to_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seed_repeats_secret_bytes_to_32() {
        assert_eq!(seed_from_secret(""), None);
        let seed = seed_from_secret("abc").unwrap();
        assert_eq!(&seed[..6], b"abcabc");
        assert_eq!(seed.len(), 32);
    }

    #[test]
    fn official_validation_signature_matches() {
        // 官方文档 op=13 示例。
        let signature =
            validation_signature("DG5g3B4j9X2KOErG", "1725442341", "Arq0D5A61EgUu4OxUvOp")
                .expect("必须能生成签名");
        assert_eq!(
            signature,
            "87befc99c42c651b3aac0278e71ada338433ae26fcb24307bdc5ad38c1adc2d01bcfcadc0842edac85e85205028a1132afe09280305f13aa6909ffc2d652c706"
        );
    }

    #[test]
    fn event_signature_round_trips_and_rejects_tampering() {
        let body = br#"{ "op": 0, "d": {}, "t": "FRIEND_ADD" }"#;
        let timestamp = "1725442341";
        let secret = "naOC0ocQE3shWLAfffVLB1rhYPG7";
        let signature = validation_signature(
            secret,
            timestamp,
            std::str::from_utf8(body).expect("测试体必须是 UTF-8"),
        )
        .expect("必须能生成签名");
        assert!(verify_event_signature(secret, timestamp, body, &signature));

        // 任意一字节变化都必须验签失败。
        let mut tampered = body.to_vec();
        tampered[0] = b'[';
        assert!(!verify_event_signature(
            secret, timestamp, &tampered, &signature
        ));
    }

    #[test]
    fn generated_codes_are_safe_and_fixed_length() {
        for _ in 0..32 {
            let code = generate_code();
            assert_eq!(code.len(), BIND_CODE_LEN);
            assert!(code.bytes().all(|byte| CODE_ALPHABET.contains(&byte)));
        }
    }

    #[test]
    fn bind_code_parsing_accepts_prefixed_and_bare_forms() {
        assert_eq!(parse_bind_code("绑定 ABCD2345"), Some("ABCD2345".into()));
        assert_eq!(parse_bind_code("绑定码：abcd2345"), Some("ABCD2345".into()));
        assert_eq!(parse_bind_code("ABCD2345"), Some("ABCD2345".into()));
        assert_eq!(
            parse_bind_code("你好 ABCD2345 谢谢"),
            Some("ABCD2345".into())
        );
        assert_eq!(parse_bind_code("绑定 ABC01234"), None);
        assert_eq!(parse_bind_code("hello"), None);
        assert_eq!(parse_bind_code("ABCD234"), None);
    }

    #[test]
    fn merge_default_openids_deduplicates_and_caps() {
        let existing = json!(["u1", "u2"]);
        let merged = merge_default_openid(&existing, "u2", 50);
        assert!(!merged.added);
        assert!(!merged.full);
        assert_eq!(merged.value, existing);

        let merged = merge_default_openid(&existing, "u3", 50);
        assert!(merged.added);
        assert_eq!(merged.value, json!(["u1", "u2", "u3"]));

        let merged = merge_default_openid(&json!(["u1", "u2"]), "u3", 2);
        assert!(merged.full);
        assert!(!merged.added);
        assert_eq!(merged.value, json!(["u1", "u2"]));
    }
}
