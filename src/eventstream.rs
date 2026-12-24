//! AWS event-stream 帧解码（下行）与 Quick 上行帧封装；与 magpie 的 lib/quickws.mjs 一致：
//! 下行 12 字节前导 + 头部 + 负载 + CRC，头部 `:event-type=rawOutputEvent` 的负载是 base64 包裹的内层 JSON；
//! 上行二进制帧为 `{"eventType":"rawInputEvent","payload":{"payload":base64(inner)}}`。

use std::collections::BTreeMap;

use agent2api_wasm_sdk::{json, Error, Value};
use base64::{engine::general_purpose::STANDARD, Engine as _};

use crate::errors;

const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_BUFFER: usize = 32 * 1024 * 1024;
const PRELUDE: usize = 12;
const TRAILER: usize = 4;
const HEADER_TYPES: &[u8] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub headers: BTreeMap<String, Value>,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Frame {
    /// 内层事件 JSON（已解 base64）。
    Event(Value),
    /// `:message-type=error|exception` 帧。
    Failure(String, String),
}

fn decode_error() -> Error {
    errors::stream_error("Amazon Quick 下行帧损坏或超过大小限制。")
}

/// 增量解码器：跨 WebSocket 分片缓存未完整的帧。
#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Message>, Error> {
        if self.buffer.len() + bytes.len() > MAX_BUFFER {
            return Err(decode_error());
        }
        self.buffer.extend_from_slice(bytes);
        self.drain()
    }

    fn drain(&mut self) -> Result<Vec<Message>, Error> {
        let mut messages = Vec::new();
        let mut offset = 0;
        while self.buffer.len() - offset >= PRELUDE + TRAILER {
            let total = be_u32(&self.buffer[offset..offset + 4]) as usize;
            if !(PRELUDE + TRAILER..=MAX_FRAME).contains(&total) {
                // 与桌面端 esDrain 一致：无法识别的长度按字节滑动重同步。
                offset += 1;
                continue;
            }
            if self.buffer.len() - offset < total {
                break;
            }
            let frame = &self.buffer[offset..offset + total];
            offset += total;
            let headers_len = be_u32(&frame[4..8]) as usize;
            if PRELUDE + headers_len + TRAILER > total {
                continue;
            }
            let headers = match parse_headers(&frame[PRELUDE..PRELUDE + headers_len]) {
                Some(headers) => headers,
                None => continue,
            };
            messages.push(Message {
                headers,
                payload: frame[PRELUDE + headers_len..total - TRAILER].to_vec(),
            });
        }
        self.buffer.drain(..offset);
        Ok(messages)
    }
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn parse_headers(bytes: &[u8]) -> Option<BTreeMap<String, Value>> {
    let mut headers = BTreeMap::new();
    let mut index = 0;
    while index < bytes.len() {
        let name_len = bytes[index] as usize;
        index += 1;
        let name = bytes.get(index..index + name_len)?;
        index += name_len;
        let kind = *bytes.get(index)?;
        index += 1;
        if !HEADER_TYPES.contains(&kind) {
            return None;
        }
        let value = match kind {
            0 => Value::Bool(true),
            1 => Value::Bool(false),
            2 => json!(*bytes.get(index)?),
            3 => {
                let pair = bytes.get(index..index + 2)?;
                json!(u16::from_be_bytes([pair[0], pair[1]]))
            }
            4 => {
                let quad = bytes.get(index..index + 4)?;
                json!(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]))
            }
            5 | 8 => {
                let octet = bytes.get(index..index + 8)?;
                let mut value = 0u64;
                for byte in octet {
                    value = value.wrapping_mul(256).wrapping_add(u64::from(*byte));
                }
                json!(value)
            }
            6 | 7 => {
                let pair = bytes.get(index..index + 2)?;
                let len = u16::from_be_bytes([pair[0], pair[1]]) as usize;
                index += 2;
                let raw = bytes.get(index..index + len)?;
                index += len;
                if kind == 7 {
                    Value::String(String::from_utf8_lossy(raw).to_string())
                } else {
                    json!(STANDARD.encode(raw))
                }
            }
            _ => json!(STANDARD.encode(bytes.get(index..index + 16)?)),
        };
        match kind {
            2 => index += 1,
            3 => index += 2,
            4 => index += 4,
            5 | 8 => index += 8,
            9 => index += 16,
            _ => {}
        }
        headers.insert(String::from_utf8_lossy(name).to_string(), value);
    }
    Some(headers)
}

/// 把下行消息归类：事件 / 错误帧 / 噪声。
pub fn classify(message: &Message) -> Option<Frame> {
    let kind = message
        .headers
        .get(":message-type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "error" || kind == "exception" {
        let code = message
            .headers
            .get(":error-code")
            .or_else(|| message.headers.get(":exception-type"))
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_string();
        let text = message
            .headers
            .get(":error-message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                String::from_utf8_lossy(&message.payload)
                    .chars()
                    .take(300)
                    .collect()
            });
        return Some(Frame::Failure(code, text));
    }
    if message.headers.get(":event-type").and_then(Value::as_str) != Some("rawOutputEvent")
        || message.payload.is_empty()
    {
        return None;
    }
    let outer: Value = serde_json::from_slice(&message.payload).ok()?;
    let inner = outer["payload"].as_str()?;
    let bytes = STANDARD.decode(inner).ok()?;
    Some(Frame::Event(serde_json::from_slice(&bytes).ok()?))
}

/// 上行帧：内层 JSON → base64 → 外层 JSON → UTF-8 二进制。
pub fn wrap(inner: &Value) -> Vec<u8> {
    let payload = STANDARD.encode(inner.to_string());
    json!({ "eventType": "rawInputEvent", "payload": { "payload": payload } })
        .to_string()
        .into_bytes()
}

/// 构造一条 AWS event-stream 帧（仅测试与本地模拟使用）。
#[cfg(test)]
pub fn encode(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut head = Vec::new();
    for (name, value) in headers {
        head.push(name.len() as u8);
        head.extend_from_slice(name.as_bytes());
        head.push(7);
        head.extend_from_slice(&(value.len() as u16).to_be_bytes());
        head.extend_from_slice(value.as_bytes());
    }
    let total = PRELUDE + head.len() + payload.len() + TRAILER;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(head.len() as u32).to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes());
    frame.extend_from_slice(&head);
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&crc32(payload));
    frame
}

#[cfg(test)]
fn crc32(bytes: &[u8]) -> [u8; 4] {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    (crc ^ 0xffff_ffff).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_frame(event: &Value) -> Vec<u8> {
        let inner = STANDARD.encode(event.to_string());
        encode(
            &[
                (":message-type", "event"),
                (":event-type", "rawOutputEvent"),
                (":content-type", "application/json"),
            ],
            json!({ "payload": inner }).to_string().as_bytes(),
        )
    }

    #[test]
    fn decodes_split_and_concatenated_frames() {
        let first = event_frame(
            &json!({ "type": "text_delta", "thread_id": "t1", "payload": { "delta": "你好" } }),
        );
        let second = event_frame(
            &json!({ "type": "message_complete", "thread_id": "t1", "payload": { "text": "你好" } }),
        );
        let mut decoder = Decoder::default();
        assert!(decoder.push(&first[..7]).unwrap().is_empty());
        let mut rest = first[7..].to_vec();
        rest.extend_from_slice(&second);
        let messages = decoder.push(&rest).unwrap();
        assert_eq!(messages.len(), 2);
        match classify(&messages[0]) {
            Some(Frame::Event(value)) => {
                assert_eq!(value["type"], "text_delta");
                assert_eq!(value["payload"]["delta"], "你好");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(classify(&messages[1]), Some(Frame::Event(_))));
    }

    #[test]
    fn error_frames_and_noise_are_separated() {
        let failure = encode(
            &[
                (":message-type", "exception"),
                (":exception-type", "LimitExceededException"),
            ],
            b"too many",
        );
        let messages = Decoder::default().push(&failure).unwrap();
        match classify(&messages[0]) {
            Some(Frame::Failure(code, text)) => {
                assert_eq!(code, "LimitExceededException");
                assert_eq!(text, "too many");
            }
            other => panic!("unexpected {other:?}"),
        }
        let noise = encode(
            &[(":message-type", "event"), (":event-type", "other")],
            b"{}",
        );
        assert!(classify(&Decoder::default().push(&noise).unwrap()[0]).is_none());
        // 前面混入垃圾字节时仍能重同步
        let mut noisy = vec![0xde, 0xad, 0xbe, 0xef];
        noisy.extend_from_slice(&failure);
        assert_eq!(Decoder::default().push(&noisy).unwrap().len(), 1);
    }

    #[test]
    fn upstream_wrap_matches_desktop_shape() {
        let wrapped = wrap(&json!({ "type": "ping", "payload": { "timestamp": 1 } }));
        let outer: Value = serde_json::from_slice(&wrapped).unwrap();
        assert_eq!(outer["eventType"], "rawInputEvent");
        let inner: Value = serde_json::from_slice(
            &STANDARD
                .decode(outer["payload"]["payload"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(inner["type"], "ping");
    }
}
