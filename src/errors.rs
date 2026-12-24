//! 结构化错误：保留上游业务码，分类供网关做账号切换与冷却。

use agent2api_wasm_sdk::{json, Error, Result, Value};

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

/// 宿主 `classify`：按状态码给出粗分类，具体规则由 metadata 的 error_rules 承担。
pub fn classify(status: u16, body: &Value) -> &'static str {
    match status {
        401 | 403 => "token_expired",
        429 => "rate_limited",
        400 | 413 | 422 => "bad_request",
        408 | 504 => "timeout",
        500..=599 => "upstream_error",
        _ => {
            let code = body["code"].as_str().unwrap_or("");
            if code.is_empty() { "unknown" } else { "upstream_error" }
        }
    }
}

/// 宿主自身的拒绝（权限、请求过大等）：直接交还宿主，不当作上游失败处理。
pub fn host_stop(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some("forbidden" | "host_stop" | "plugin_request_too_large" | "unsupported")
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
        let error = upstream(&format!("token eyJhbGciOiJIUzI1NiJ9.payload.sig rejected"));
        let redacted = redact(&error, &[secret, "short".to_string()]);
        assert!(!redacted.message.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(redacted.message.contains("[redacted]"));
        assert_eq!(redacted.status, Some(502));
    }

    #[test]
    fn classify_by_status() {
        assert_eq!(classify(401, &json!({})), "token_expired");
        assert_eq!(classify(429, &json!({})), "rate_limited");
        assert_eq!(classify(503, &json!({})), "upstream_error");
        assert_eq!(classify(200, &json!({"code": "LimitExceeded"})), "upstream_error");
        assert_eq!(classify(200, &json!({})), "unknown");
    }
}
