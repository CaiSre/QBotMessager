//! QQ 机器人回调签名与绑定码解析辅助。
//!
//! QQ 机器人回调使用 Ed25519：把 AppSecret 按字节循环填充到 32 字节作为 seed，
//! 由此生成密钥对。`op = 13` 的回调地址验证对 `event_ts + plain_token` 签名；
//! 普通事件对 `X-Signature-Timestamp + HTTP Body` 验签，结果均以十六进制传输。
//!
//! 本模块不访问数据库，也不维护绑定状态机：回调事件只负责识别平台身份与绑定码，
//! 绑定完成统一交给 `services::delivery::binding`。

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

/// 绑定码长度。
pub const BIND_CODE_LEN: usize = 8;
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
}
