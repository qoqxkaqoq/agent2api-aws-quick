//! Amazon Quick 社交登录的 OIDC 部分：动态客户端注册、PKCE 授权地址、换码、刷新与 user-info。
//! 与 magpie-aws-quick 的 lib/oauth.mjs 保持相同的请求字段（AWS OIDC 使用 camelCase）。

use agent2api_wasm_sdk::{http, json, Error, Result, Value};
use url::Url;

use crate::{
    credentials::{Session, Tokens},
    endpoints, errors, util,
};

const HTTP_TIMEOUT_MS: u64 = 30_000;
const RESPONSE_LIMIT: usize = 1024 * 1024;
/// AWS OIDC 公共客户端名称；redirect_uri 必须是空路径回环地址（不带尾斜杠）。
pub const CLIENT_NAME: &str = "AmazonQuick-Desktop";

/// 一次成功登录得到的非令牌材料，用于组装账号凭据。
pub struct Login {
    pub region: String,
    pub issuer_url: String,
    pub tenant_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub info: Value,
    pub device_id: String,
}

fn origin_of(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}

/// 确认请求地址落在 wasm.json 已声明的来源内（精确 OIDC 来源或数据面通配）。
fn ensure_declared(url: &str) -> Result<()> {
    let Some(origin) = origin_of(url) else {
        return Err(errors::upstream("Amazon Quick 请求地址无效"));
    };
    let oidc = origin
        .strip_prefix("https://oidc.")
        .and_then(|rest| rest.strip_suffix(".amazonaws.com"))
        .is_some_and(|region| endpoints::oidc_origin(region).is_some());
    let data_plane = origin
        .strip_prefix("https://")
        .is_some_and(endpoints::data_plane_host);
    if origin == "https://quick.aws.com" || oidc || data_plane {
        return Ok(());
    }
    Err(Error::http(403, "请求地址不在插件声明的网络范围内").with_code("forbidden"))
}

/// POST JSON 并返回解析后的回应；非 2xx 转成带上游业务码的结构化错误。
pub fn post_json(url: &str, body: &Value, bearer: Option<&str>) -> Result<Value> {
    ensure_declared(url)?;
    let mut headers = json!({ "Content-Type": "application/json", "Accept": "application/json" });
    if let Some(bearer) = bearer.filter(|bearer| !bearer.is_empty()) {
        headers["Authorization"] = json!(format!("Bearer {bearer}"));
    }
    let response = http::open_timeout("POST", url, headers, Some(body), HTTP_TIMEOUT_MS)?;
    let status = response.status;
    let bytes = response.bytes(RESPONSE_LIMIT)?;
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    if !(200..300).contains(&status) {
        let snippet = util::cap_bytes(&String::from_utf8_lossy(&bytes), 300, "…");
        let error = match status {
            401 | 403 => errors::login_expired(&format!(
                "Amazon Quick 拒绝了请求（HTTP {status}）：{snippet}"
            )),
            429 => errors::quota(
                &format!("Amazon Quick 触发限流或用量上限（HTTP 429）：{snippet}"),
                None,
            ),
            _ => Error::http(
                502,
                format!("Amazon Quick 接口返回 HTTP {status}：{snippet}"),
            )
            .with_code(format!("aws_quick_http_{status}")),
        };
        return Err(Error {
            upstream_code: parsed.as_ref().and_then(parsed_code),
            ..error
        });
    }
    Ok(parsed.unwrap_or(Value::Null))
}

fn parsed_code(body: &Value) -> Option<i64> {
    body["code"]
        .as_i64()
        .or_else(|| body["error_code"].as_i64())
}

fn oidc_url(region: &str, path: &str) -> Result<String> {
    Ok(format!(
        "{}/{}",
        endpoints::oidc_origin(region).ok_or_else(|| invalid_region(region))?,
        path
    ))
}

fn invalid_region(region: &str) -> Error {
    errors::invalid(&format!("AWS 目录地区 {region} 不在插件声明范围内"))
}

/// 动态注册公共客户端；授权码与刷新令牌两种 grant，回调地址必须与第二跳租约一致。
pub fn register_client(
    region: &str,
    issuer_url: &str,
    redirect_uris: &[String],
) -> Result<(String, String)> {
    if issuer_url.len() > 2048
        || !issuer_url.starts_with("https://")
        || issuer_url.contains(char::is_control)
    {
        return Err(errors::invalid("登录回调给出的 issuerUrl 无效"));
    }
    let reply = post_json(
        &oidc_url(region, "client/register")?,
        &json!({
            "clientName": CLIENT_NAME,
            "clientType": "public",
            "scopes": [endpoints::SCOPES],
            "grantTypes": ["authorization_code", "refresh_token"],
            "redirectUris": redirect_uris,
            "issuerUrl": issuer_url
        }),
        None,
    )?;
    let client_id = util::text(&reply, &["clientId", "client_id"]);
    if client_id.is_empty() {
        return Err(errors::upstream("OIDC 客户端注册未返回 clientId"));
    }
    Ok((
        client_id,
        util::text(&reply, &["clientSecret", "client_secret"]),
    ))
}

pub fn authorize_url(
    region: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> Result<String> {
    let mut url = Url::parse(&oidc_url(region, "authorize")?)
        .map_err(|_| errors::upstream("OIDC 授权地址无效"))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", endpoints::SCOPES)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url.to_string())
}

fn token_request(region: &str, body: Value, previous_refresh: &str) -> Result<Tokens> {
    let reply = post_json(&oidc_url(region, "token")?, &body, None)?;
    Tokens::from_response(&reply, previous_refresh)
}

pub fn exchange(
    region: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<Tokens> {
    token_request(
        region,
        json!({
            "clientId": client_id, "clientSecret": client_secret, "grantType": "authorization_code",
            "code": code, "redirectUri": redirect_uri, "codeVerifier": verifier
        }),
        "",
    )
}

pub fn refresh(region: &str, session: &Session) -> Result<Tokens> {
    if session.refresh_token.is_empty() {
        return Err(errors::login_expired(
            "账号没有 refresh_token，无法续期，请重新登录",
        ));
    }
    token_request(
        region,
        json!({
            "clientId": session.client_id, "clientSecret": session.client_secret,
            "grantType": "refresh_token", "refreshToken": session.refresh_token
        }),
        &session.refresh_token,
    )
}

/// 规范化 `user-info` 回应；字段名在 snake_case 与 camelCase 间摇摆，两者都接受。
pub fn normalize_user_info(raw: &Value) -> Value {
    let source = if raw.get("userInfo").is_some_and(Value::is_object) {
        &raw["userInfo"]
    } else {
        raw
    };
    let pick = |keys: &[&str]| util::text(source, keys);
    let mut info = json!({});
    for (key, keys) in [
        ("email", &["email", "emailAddress"][..]),
        ("user_name", &["userName", "user_name", "username"][..]),
        ("display_name", &["displayName", "display_name"][..]),
        ("user_arn", &["userArn", "user_arn"][..]),
        (
            "aws_account_id",
            &["awsAccountId", "aws_account_id", "accountId"][..],
        ),
        ("account_name", &["accountName", "account_name"][..]),
        ("role", &["role"][..]),
        ("identity_type", &["identityType", "identity_type"][..]),
    ] {
        let value = pick(keys);
        if !value.is_empty() {
            info[key] = json!(util::clean(&value));
        }
    }
    info
}

pub fn user_info(tenant_url: &str, access_token: &str) -> Result<Value> {
    let base = tenant_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(errors::upstream(
            "登录回调没有提供 tenantUrl，无法读取账号信息",
        ));
    }
    let url = format!("{base}/integration/quick-work/user-info");
    let reply = post_json(&url, &json!({}), Some(access_token))?;
    Ok(normalize_user_info(&reply))
}

/// 登录回调里的租户地址必须是插件声明范围内的数据面主机。
pub fn normalize_tenant(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let candidate = if trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with("http://") {
        return Err(errors::invalid("登录回调给出的 tenantUrl 不是 HTTPS 地址"));
    } else {
        format!("https://{trimmed}")
    };
    let url =
        Url::parse(&candidate).map_err(|_| errors::invalid("登录回调给出的 tenantUrl 无效"))?;
    let host = url.host_str().unwrap_or("");
    if url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (!url.path().is_empty() && url.path() != "/")
    {
        return Err(errors::invalid(
            "登录回调给出的 tenantUrl 不是规范的 HTTPS 来源",
        ));
    }
    if !endpoints::data_plane_host(host) {
        return Err(Error::http(
            403,
            "登录回调指向的 Amazon Quick 数据面主机不在插件声明范围内",
        )
        .with_code("forbidden"));
    }
    Ok(format!("https://{host}"))
}

/// 由换码结果、租户发现与 user-info 组装账号凭据。
pub fn build_session(tokens: &Tokens, login: &Login, now: i64) -> Session {
    let claims = util::jwt_claims(&tokens.id_token);
    let expires_at = if tokens.expires_in > 0 {
        now + tokens.expires_in
    } else {
        claims["exp"].as_i64().unwrap_or(0)
    };
    let host = Url::parse(&login.tenant_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    let info = &login.info;
    let arn = util::text(info, &["user_arn"]);
    let actor_arn = if !arn.is_empty() {
        arn
    } else {
        claims["sub"]
            .as_str()
            .filter(|sub| sub.starts_with("arn:"))
            .unwrap_or("")
            .to_string()
    };
    Session {
        access_token: tokens.access.clone(),
        refresh_token: tokens.refresh.clone(),
        id_token: tokens.id_token.clone(),
        expires_at,
        client_id: login.client_id.clone(),
        client_secret: login.client_secret.clone(),
        idc_region: login.region.clone(),
        issuer_url: login.issuer_url.clone(),
        tenant_url: login.tenant_url.clone(),
        ws_host: host,
        actor_arn,
        aws_account_id: util::text(info, &["aws_account_id"]),
        region: login.region.clone(),
        email: util::text(info, &["email"]),
        display_name: util::text(info, &["display_name"]),
        account_name: util::text(info, &["account_name"]),
        device_id: login.device_id.clone(),
        name: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_url_carries_pkce_and_scope() {
        let url = authorize_url(
            "us-east-1",
            "cid",
            "http://127.0.0.1:43641/",
            "state123",
            "challenge",
        )
        .unwrap();
        assert!(url.starts_with("https://oidc.us-east-1.amazonaws.com/authorize?"));
        for pair in [
            "response_type=code",
            "client_id=cid",
            "redirect_uri=http%3A%2F%2F127.0.0.1%3A43641%2F",
            "scope=quicksight%3Aread_write",
            "state=state123",
            "code_challenge=challenge",
            "code_challenge_method=S256",
        ] {
            assert!(url.contains(pair), "missing {pair} in {url}");
        }
        assert!(authorize_url("mars-1", "cid", "u", "s", "c").is_err());
    }

    #[test]
    fn declared_origins_guard_requests() {
        assert!(ensure_declared("https://oidc.us-east-1.amazonaws.com/token").is_ok());
        assert!(ensure_declared(
            "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/x"
        )
        .is_ok());
        assert!(ensure_declared("https://oidc.mars-1.amazonaws.com/token").is_err());
        assert!(ensure_declared("https://evil.example.com/token").is_err());
    }

    #[test]
    fn tenant_normalization_rejects_foreign_hosts() {
        assert_eq!(
            normalize_tenant(
                "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/"
            )
            .unwrap(),
            "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        );
        assert_eq!(
            normalize_tenant("cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev").unwrap(),
            "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        );
        assert!(normalize_tenant("https://evil.example.com").is_err());
        assert!(normalize_tenant(
            "http://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        )
        .is_err());
    }

    #[test]
    fn user_info_and_session_build() {
        let info = normalize_user_info(
            &json!({ "userInfo": { "emailAddress": "a@b.c", "userArn": "arn:aws:x", "accountId": "123" } }),
        );
        assert_eq!(info["email"], "a@b.c");
        assert_eq!(info["user_arn"], "arn:aws:x");
        assert_eq!(info["aws_account_id"], "123");
        let tokens = Tokens {
            access: "a".into(),
            refresh: "r".into(),
            id_token: String::new(),
            expires_in: 3600,
        };
        let login = Login {
            region: "us-east-1".into(),
            issuer_url: "https://oidc.us-east-1.amazonaws.com".into(),
            tenant_url: "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
                .into(),
            client_id: "cid".into(),
            client_secret: "cs".into(),
            info,
            device_id: "dev".into(),
        };
        let session = build_session(&tokens, &login, 1000);
        assert_eq!(session.expires_at, 4600);
        assert_eq!(session.actor_arn, "arn:aws:x");
        assert_eq!(session.device_id, "dev");
    }
}
