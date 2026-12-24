//! 结构化错误：保留上游业务码，分类供网关做账号切换与冷却。

use agent2api_wasm_sdk::{json, Error, Value};

pub const LOGIN_EXPIRED: &str = "aws_quick_login_expired";
pub const QUOTA_EXHAUSTED: &str = "aws_quick_quota_exhausted";
pub const UPSTREAM_STREAM: &str = "upstream_stream_error";
pub const UNSUPPORTED: &str = "unsupported_parameter";

pub fn invalid(message: &str) -> Error {
    Error::http(400, message).with_code("invalid_request")
}

pub fn unsupported(message: &str) -> Error {
    Error::http(400, message).with_code(UNSUPPORTED)
}

pub fn login_expired(message: &str) -> Error {
    Error::http(401, message).with_code(LOGIN_EXPIRED)
}

pub fn quota(message: &str, reset_at: Option<i64>) -> Error {
    Error::http(429, message)
        .with_code(QUOTA_EXHAUSTED)
        .with_reset(reset_at)
}

pub fn upstream(message: &str) -> Error {
    Error::http(502, message).with_code("upstream_error")
}

pub fn stream_error(message: &str) -> Error {
    Error::http(502, message).with_code(UPSTREAM_STREAM)
}

/// 对外错误中不得出现令牌；按凭据中的秘密值做替换。
pub fn redact(error: &Error, secrets: &[String]) -> Error {
    let mut error = Error {
        message: error.message.clone(),
        code: error.code.clone(),
        status: error.status,
        upstream_code: error.upstream_code,
        reset_at: error.reset_at,
        credential_scope: error.credential_scope.clone(),
    };
    for secret in secrets.iter().filter(|secret| secret.len() >= 12) {
        if error.message.contains(secret) {
            error.message = error.message.replace(secret, "[redacted]");
        }
    }
    error
}

fn body_text(body: &Value, status: u16) -> String {
    let raw = body["message"]
        .as_str()
        .or_else(|| body["error"]["message"].as_str())
        .or_else(|| body["errorMessage"].as_str())
        .or_else(|| body.as_str())
        .unwrap_or("");
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .take(300)
        .collect();
    if cleaned.trim().is_empty() {
        format!("Amazon Quick 上游请求失败（HTTP {status}）")
    } else {
        cleaned
    }
}

/// 宿主 `classify`：返回 `proto::ErrorClass` 对应的 JSON（quota_limited / token_expired / fatal）。
pub fn classify(status: u16, body: &Value) -> Value {
    let message = body_text(body, status);
    let code = body["code"]
        .as_str()
        .or_else(|| body["error"]["code"].as_str())
        .or_else(|| body["error"]["type"].as_str())
        .unwrap_or("");
    let upstream_code = body["upstream_code"]
        .as_i64()
        .or_else(|| body["error"]["upstream_code"].as_i64())
        .or_else(|| body["code"].as_i64());
    let reset_at = body["reset_at"]
        .as_i64()
        .or_else(|| body["resetAt"].as_i64())
        .or_else(|| body["error"]["reset_at"].as_i64())
        .or_else(|| body["error"]["resetAt"].as_i64());
    let lower = format!("{code} {message}").to_ascii_lowercase();
    let effective_status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    if status == 429
        || lower.contains("limitexceeded")
        || lower.contains("toomanyrequests")
        || lower.contains("throttling")
        || lower.contains("usage limit")
        || lower.contains("quota")
    {
        return json!({
            "kind": "quota_limited",
            "status": 429,
            "message": message,
            "reset_at": reset_at,
            "upstream_code": upstream_code
        });
    }
    if status == 401
        || status == 403
        || code == LOGIN_EXPIRED
        || lower.contains("tokenexpired")
        || lower.contains("invalidtoken")
        || lower.contains("unauthorizedexception")
    {
        return json!({ "kind": "token_expired", "message": message });
    }
    json!({
        "kind": "fatal",
        "status": effective_status,
        "message": message,
        "upstream_code": upstream_code
    })
}

/// 宿主自身的拒绝（权限、请求过大、取消等）：直接交还宿主，不当作上游失败处理。
pub fn host_stop(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "aborted"
                | "cancelled"
                | "runtime_stream_interrupted"
                | "plugin_unavailable"
                | "forbidden"
                | "plugin_resource_limit"
                | "plugin_request_too_large"
                | "plugin_protocol_error"
                | "native_helper_not_authorized"
                | "host_stop"
                | "unsupported"
        )
    )
}

/// 流式过程中已经发出 200 响应头后，错误只能作为 SSE 事件下发。
pub fn event(error: &Error) -> Value {
    json!({
        "error": {
            "message": error.message,
            "type": error.code.as_deref().unwrap_or("upstream_error"),
            "code": error.code
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_removes_secrets_but_keeps_short_words() {
        let secret = "eyJhbGciOiJIUzI1NiJ9.payload.sig".to_string();
        let error = upstream(&format!("token {secret} rejected"));
        let redacted = redact(&error, &[secret, "short".to_string()]);
        assert!(!redacted.message.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(redacted.message.contains("[redacted]"));
        assert_eq!(redacted.status, Some(502));
    }

    #[test]
    fn classify_by_status() {
        assert_eq!(classify(401, &json!({}))["kind"], "token_expired");
        assert_eq!(classify(429, &json!({}))["kind"], "quota_limited");
        assert_eq!(classify(503, &json!({}))["kind"], "fatal");
        assert_eq!(
            classify(200, &json!({"code": "LimitExceeded"}))["kind"],
            "quota_limited"
        );
        assert_eq!(
            classify(200, &json!({"message": "You've reached your usage limit."}))["kind"],
            "quota_limited"
        );
        assert_eq!(classify(200, &json!({}))["kind"], "fatal");
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn classify_matches_gateway_error_class() {
        for value in [
            classify(401, &json!({})),
            classify(429, &json!({"resetAt": 1_900_000_000_000_i64})),
            classify(400, &json!({"code": "BadRequest"})),
            classify(503, &json!({})),
        ] {
            let parsed: Result<agent2api_provider_protocol::ErrorClass, _> =
                serde_json::from_value(value);
            assert!(parsed.is_ok(), "ErrorClass deserialize failed: {parsed:?}");
        }
    }
}
