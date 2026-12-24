//! 账号凭据：只存在于账号 secret；公开视图仅显示邮箱、计划与令牌尾号。

use agent2api_wasm_sdk::{json, Error, Result, Value};
use serde::{Deserialize, Serialize};

use crate::{endpoints, errors, util};

/// 距离过期不足这个秒数就刷新（OIDC access token 通常 1 小时）。
pub const REFRESH_MARGIN_SECS: i64 = 300;
/// 登录流程允许的最长等待（与宿主托管登录期限一致）。
pub const LOGIN_TTL_MS: i64 = 10 * 60 * 1000;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Session {
    pub access_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub refresh_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id_token: String,
    /// access token 过期时间（epoch 秒）；0 表示未知。
    pub expires_at: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_secret: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub idc_region: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub issuer_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tenant_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ws_host: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub actor_arn: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub aws_account_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub region: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub email: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub device_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// OIDC 令牌端点的回应（AWS 用 camelCase，兼容 snake_case）。
#[derive(Clone, Debug, Default)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
    pub id_token: String,
    pub expires_in: i64,
}

impl Tokens {
    pub fn from_response(value: &Value, previous_refresh: &str) -> Result<Self> {
        let access = util::text(value, &["accessToken", "access_token"]);
        if access.is_empty() {
            return Err(errors::login_expired(
                "OIDC 令牌回应缺少 accessToken，请重新登录",
            ));
        }
        Ok(Self {
            access,
            refresh: {
                let rotated = util::text(value, &["refreshToken", "refresh_token"]);
                if rotated.is_empty() {
                    previous_refresh.to_string()
                } else {
                    rotated
                }
            },
            id_token: util::text(value, &["idToken", "id_token"]),
            expires_in: util::number(Some(&value["expiresIn"]))
                .or_else(|| util::number(Some(&value["expires_in"])))
                .filter(|value| *value > 0.0)
                .map(|value| value as i64)
                .unwrap_or(0),
        })
    }
}

impl Session {
    pub fn parse(secret: &Value) -> Result<Self> {
        let session: Session = serde_json::from_value(secret.clone())
            .map_err(|_| errors::login_expired("Amazon Quick 凭据格式无效，请重新登录"))?;
        if session.access_token.is_empty() && session.id_token.is_empty() {
            return Err(errors::login_expired(
                "当前账号缺少 Amazon Quick 登录凭据，请重新登录",
            ));
        }
        if !session.tenant_url.is_empty() && !endpoints::data_plane_host(&session.ws_host) {
            return Err(
                Error::http(409, "账号指向的 Amazon Quick 数据面主机不在插件声明范围内")
                    .with_code("account_changed"),
            );
        }
        Ok(session)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// 发给 WebSocket 的令牌：优先 id_token（JWT），与桌面客户端一致。
    pub fn bearer(&self) -> &str {
        if !self.id_token.is_empty() {
            &self.id_token
        } else {
            &self.access_token
        }
    }

    pub fn expiring(&self, lead_secs: i64, now: i64) -> bool {
        self.expires_at > 0 && self.expires_at - now <= lead_secs.max(0)
    }

    /// 对话与数据面请求使用的租户地址；缺失时由 ws_host 推导。
    pub fn tenant(&self) -> String {
        if !self.tenant_url.is_empty() {
            return self.tenant_url.trim_end_matches('/').to_string();
        }
        if !self.ws_host.is_empty() {
            return format!("https://{}", self.ws_host);
        }
        String::new()
    }

    pub fn secrets(&self) -> Vec<String> {
        [
            &self.access_token,
            &self.id_token,
            &self.refresh_token,
            &self.client_secret,
        ]
        .into_iter()
        .filter(|secret| !secret.is_empty())
        .cloned()
        .collect()
    }

    pub fn display(&self) -> String {
        let first = [&self.email, &self.display_name, &self.account_name]
            .iter()
            .map(|value| value.trim())
            .find(|value| !value.is_empty())
            .unwrap_or("");
        if first.is_empty() {
            "Amazon Quick 账号".to_string()
        } else {
            first.to_string()
        }
    }

    /// 稳定账号身份：邮箱优先，其次 actor_arn / 租户的摘要；不依赖会轮换的令牌。
    pub fn identity(&self) -> String {
        let who = if !self.email.is_empty() {
            self.email.clone()
        } else if !self.actor_arn.is_empty() {
            self.actor_arn.clone()
        } else {
            self.tenant()
        };
        if who.is_empty() {
            return String::new();
        }
        format!("aws-quick-{}", util::hash(&who, 16))
    }
}

/// 手工导入：接受会话 JSON、`{"secret": {...}}` 包装或单个令牌文本。
pub fn from_manual(payload: &Value) -> Result<Session> {
    let mut value = payload.clone();
    if value.get("secret").is_some_and(Value::is_object) {
        if value
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|p| p != endpoints::PROVIDER)
        {
            return Err(errors::invalid("凭据所属提供商不是 Amazon Quick"));
        }
        value = value["secret"].clone();
    } else if value.get("id_token").is_none()
        && value.get("access_token").is_none()
        && value.get("jwt").is_none()
    {
        if let Some(text) = value.as_str() {
            let parsed: Value = serde_json::from_str(text.trim())
                .map_err(|_| errors::invalid("请粘贴 Amazon Quick 会话 JSON 或 OAuth 账号导出"))?;
            return from_manual(&parsed);
        }
        return Err(errors::invalid(
            "请粘贴 Amazon Quick 会话 JSON 或 OAuth 账号导出",
        ));
    }
    // magpie 的会话记录字段：jwt / tokens{access_token,…} / client{client_id,…}
    // 先收集自有副本再写回 value，避免只读借用期间做可变索引。
    let mut updates: Vec<(String, String)> = Vec::new();
    if let Some(tokens) = value.get("tokens").and_then(Value::as_object) {
        for key in ["access_token", "refresh_token", "id_token"] {
            let missing = value
                .get(key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if missing {
                if let Some(token) = tokens.get(key).and_then(Value::as_str) {
                    if !token.is_empty() {
                        updates.push((key.to_string(), token.to_string()));
                    }
                }
            }
        }
    }
    if value.get("access_token").is_none() && value.get("id_token").is_none() {
        if let Some(jwt) = value.get("jwt").and_then(Value::as_str) {
            if !jwt.is_empty() {
                updates.push(("id_token".to_string(), jwt.to_string()));
            }
        }
    }
    if let Some(client) = value.get("client").and_then(Value::as_object) {
        for (from, to) in [
            ("clientId", "client_id"),
            ("client_id", "client_id"),
            ("clientSecret", "client_secret"),
            ("client_secret", "client_secret"),
            ("idcRegion", "idc_region"),
            ("idc_region", "idc_region"),
            ("issuerUrl", "issuer_url"),
            ("issuer_url", "issuer_url"),
        ] {
            let missing = value
                .get(to)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if missing {
                if let Some(text) = client.get(from).and_then(Value::as_str) {
                    if !text.is_empty() {
                        updates.push((to.to_string(), text.to_string()));
                    }
                }
            }
        }
    }
    if let Some(discovery) = value.get("discovery").and_then(Value::as_object) {
        for key in ["issuer_url", "tenant_url", "idc_region"] {
            let missing = value
                .get(key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if missing {
                if let Some(text) = discovery.get(key).and_then(Value::as_str) {
                    if !text.is_empty() {
                        updates.push((key.to_string(), text.to_string()));
                    }
                }
            }
        }
    }
    if let Some(user) = value.get("user_info").and_then(Value::as_object) {
        for (from, to) in [
            ("email", "email"),
            ("user_arn", "actor_arn"),
            ("aws_account_id", "aws_account_id"),
            ("account_name", "account_name"),
            ("display_name", "display_name"),
        ] {
            let missing = value
                .get(to)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if missing {
                if let Some(text) = user.get(from).and_then(Value::as_str) {
                    if !text.is_empty() {
                        updates.push((to.to_string(), text.to_string()));
                    }
                }
            }
        }
    }
    for (key, text) in updates {
        value[key] = json!(text);
    }
    if value
        .get("idc_region")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        if let Some(region) = value
            .get("region")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
        {
            value["idc_region"] = json!(region);
        }
    }
    if value
        .get("expires_at")
        .and_then(Value::as_i64)
        .is_none_or(|exp| exp <= 0)
    {
        if let Some(until) = util::number(value.get("usable_until")).filter(|until| *until > 0.0) {
            value["expires_at"] = json!(until as i64);
        } else if let (Some(expires_in), Some(obtained_at)) = (
            util::number(value.pointer("/tokens/expires_in")),
            util::number(value.get("obtained_at")),
        ) {
            if expires_in > 0.0 && obtained_at > 0.0 {
                value["expires_at"] = json!((obtained_at + expires_in) as i64);
            }
        }
    }
    if value["ws_host"].is_null() {
        let tenant = util::text(&value, &["tenant_url", "tenantUrl"]);
        let host = url::Url::parse(&format!(
            "https://{}",
            tenant
                .trim_start_matches("https://")
                .trim_start_matches("http://")
        ))
        .ok()
        .and_then(|url| url.host_str().map(str::to_string));
        if let Some(host) = host {
            value["ws_host"] = json!(host);
        }
    }
    let mut session = Session::parse(&value)?;
    if session.access_token.is_empty() && !session.id_token.is_empty() {
        session.access_token = session.id_token.clone();
    }
    let claims = util::jwt_claims(&session.id_token);
    if session.actor_arn.is_empty() {
        if let Some(sub) = claims["sub"].as_str().filter(|sub| sub.starts_with("arn:")) {
            session.actor_arn = sub.to_string();
        }
    }
    if session.expires_at == 0 {
        if let Some(exp) = claims["exp"].as_i64() {
            session.expires_at = exp;
        }
    }
    if !session.device_id.is_empty() && !util::is_uuid(&session.device_id) {
        session.device_id = String::new();
    }
    session.email = util::clean(&session.email);
    session.display_name = util::clean(&session.display_name);
    session.name = util::clean(&session.name);
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magpie_session_records_import() {
        let record = json!({
            "provider": "social", "tenant_url": "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev",
            "jwt": "a.b.c", "actor_arn": "arn:aws:quicksight:us-east-1:1:user/u", "email": "me@example.com",
            "usable_until": 1_900_000_000,
            "tokens": { "access_token": "aoa", "refresh_token": "rt", "id_token": "a.b.c", "expires_in": 3600 },
            "client": { "client_id": "cid", "client_secret": "cs", "idc_region": "us-east-1", "issuer_url": "https://oidc.us-east-1.amazonaws.com" }
        });
        let session = from_manual(&record).unwrap();
        assert_eq!(session.access_token, "aoa");
        assert_eq!(session.refresh_token, "rt");
        assert_eq!(session.client_id, "cid");
        assert_eq!(
            session.ws_host,
            "qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        );
        assert_eq!(
            session.identity(),
            format!("aws-quick-{}", util::hash("me@example.com", 16))
        );
        assert_eq!(session.bearer(), "a.b.c");
        assert!(session.tenant().starts_with("https://qbs-cell001."));
    }

    #[test]
    fn wrapped_secrets_and_invalid_input() {
        let wrapped = json!({ "provider": "aws-quick", "secret": { "access_token": "x", "refresh_token": "r" } });
        let session = from_manual(&wrapped).unwrap();
        assert_eq!(session.access_token, "x");
        assert!(
            from_manual(&json!({ "provider": "other", "secret": { "access_token": "x" } }))
                .is_err()
        );
        assert!(from_manual(&json!({ "hello": 1 })).is_err());
        assert!(Session::parse(&json!({ "access_token": "x", "tenant_url": "https://x", "ws_host": "evil.example.com" })).is_err());
        let foreign = json!({ "access_token": "x", "tenant_url": "https://qbs-cell001.dp.appintegrations.eu-west-1.prod.plato.ai.aws.dev" });
        assert_eq!(
            from_manual(&foreign).unwrap().ws_host,
            "qbs-cell001.dp.appintegrations.eu-west-1.prod.plato.ai.aws.dev"
        );
    }

    #[test]
    fn token_response_accepts_both_spellings_and_rotates() {
        let tokens = Tokens::from_response(
            &json!({ "accessToken": "a", "refreshToken": "r2", "idToken": "i", "expiresIn": 3600 }),
            "r1",
        )
        .unwrap();
        assert_eq!(
            (tokens.access.as_str(), tokens.refresh.as_str()),
            ("a", "r2")
        );
        let kept = Tokens::from_response(&json!({ "access_token": "a", "expires_in": "60" }), "r1")
            .unwrap();
        assert_eq!(kept.refresh, "r1");
        assert_eq!(kept.expires_in, 60);
        assert!(Tokens::from_response(&json!({ "refresh_token": "r" }), "r1").is_err());
    }
}
