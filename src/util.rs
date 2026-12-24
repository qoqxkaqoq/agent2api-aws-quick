//! 时钟、随机数、编码与文本小工具；全部只向宿主申请，不读取环境。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use sha2::{Digest, Sha256};

/// 宿主 `clock.now` 返回 Unix epoch 毫秒。
pub fn now() -> Result<i64> {
    sdk::host("clock.now", Value::Null)?
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| Error::new("主程序没有提供有效时间"))
}

/// Unix epoch 秒（用于 JWT `exp`、OIDC `expires_in` 等秒级时间）。
pub fn now_sec() -> Result<i64> {
    Ok(now()?.div_euclid(1000))
}

pub fn random(length: usize) -> Result<Vec<u8>> {
    let value = sdk::host("random.bytes", json!({ "length": length }))?;
    let bytes = STANDARD
        .decode(value.as_str().unwrap_or(""))
        .map_err(|_| Error::new("主程序安全随机数格式无效"))?;
    if bytes.len() != length {
        return Err(Error::new("主程序安全随机数长度无效"));
    }
    Ok(bytes)
}

/// PKCE verifier / state / nonce：43–64 字符的 base64url 随机串。
pub fn nonce(length: usize) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random(length)?))
}

pub fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn uuid() -> Result<String> {
    let mut bytes = random(16)?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let text: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &text[..8],
        &text[8..12],
        &text[12..16],
        &text[16..20],
        &text[20..]
    ))
}

pub fn is_uuid(value: &str) -> bool {
    const DASHES: [usize; 4] = [8, 13, 18, 23];
    let bytes = value.as_bytes();
    bytes.len() == 36
        && DASHES.iter().all(|index| bytes[*index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| DASHES.contains(&index) || byte.is_ascii_hexdigit())
}

pub fn hash(value: &str, bytes: usize) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .take(bytes)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn query(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// 去掉控制字符并限制长度的单行文本。
pub fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|text| !text.is_empty())
        .unwrap_or("")
        .to_string()
}

pub fn number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .filter(|value| value.is_finite())
}

/// 以 UTF-8 字节预算截断，不切断多字节字符；超出时追加标记。
pub fn cap_bytes(value: &str, max: usize, marker: &str) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let room = max.saturating_sub(marker.len());
    let mut end = room.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &value[..end], marker)
}

/// 保留头尾的截断：结尾往往才是问题所在。
pub fn cap_middle(value: &str, max: usize, marker: &str) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let room = max.saturating_sub(marker.len());
    if room < 512 {
        return cap_bytes(value, max, "\n…[truncated]");
    }
    let head_room = room * 3 / 5;
    let mut head_end = head_room.min(value.len());
    while head_end > 0 && !value.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let tail_room = room - head_end;
    let mut tail_start = value.len().saturating_sub(tail_room);
    while tail_start < value.len() && !value.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{}{}", &value[..head_end], marker, &value[tail_start..])
}

/// 解码 JWT 载荷（不校验签名，仅用于读取 exp / sub 等声明）。
pub fn jwt_claims(token: &str) -> Value {
    token
        .split('.')
        .nth(1)
        .and_then(|part| URL_SAFE_NO_PAD.decode(part).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_shape_is_v4() {
        let value = "5f2c9d36-3b3a-4d8f-9a21-8f6f4c2b1e77";
        assert!(is_uuid(value));
        assert!(!is_uuid("5f2c9d363b3a4d8f9a218f6f4c2b1e77"));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid(""));
    }

    #[test]
    fn pkce_challenge_is_s256() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn byte_caps_respect_char_boundaries() {
        let text = "汉字汉字汉字";
        let capped = cap_bytes(text, 7, "…");
        assert_eq!(capped, "汉…");
        assert!(capped.len() <= 7);
        let middle = cap_middle(&"a".repeat(3000), 1000, "[mid]");
        assert!(middle.contains("[mid]"));
        assert!(middle.len() <= 1000);
    }

    #[test]
    fn jwt_claims_decode_payload() {
        let claims = jwt_claims("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJhcm46YXdzIn0.c2ln");
        assert_eq!(claims["sub"], "arn:aws");
        assert!(jwt_claims("garbage").is_null());
    }
}
