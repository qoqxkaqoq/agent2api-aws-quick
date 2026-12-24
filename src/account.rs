//! 账号记录、公开视图、身份与凭据写回；令牌只存在于账号 secret，写回走 CAS。
//! OIDC 刷新令牌按一次性轮换处理：刷新前预约、落盘后确认，结果未知不重复消耗。

use agent2api_wasm_sdk::{self as sdk, json, refresh_guard, Error, Result, Value};

use crate::{
    credentials::{from_manual, Session, Tokens, REFRESH_MARGIN_SECS},
    endpoints::PROVIDER,
    errors, oauth, util,
};

pub struct Current {
    pub record: Value,
    pub session: Session,
}

fn account_changed(message: &str) -> Error {
    Error::http(409, message).with_code("account_changed")
}

pub fn own_provider(params: &Value) -> Result<()> {
    if params["provider"]
        .as_str()
        .is_some_and(|provider| !provider.is_empty() && provider != PROVIDER)
    {
        return Err(account_changed("当前账号不属于 Amazon Quick 提供商"));
    }
    Ok(())
}

pub fn record() -> Result<Value> {
    let record = sdk::account()?;
    if record["provider"].as_str() != Some(PROVIDER)
        || record["id"].as_str().is_none_or(str::is_empty)
    {
        return Err(account_changed("Amazon Quick 当前账号不属于所选提供商"));
    }
    Ok(record)
}

fn token_tail(token: &str) -> String {
    if token.chars().count() <= 8 {
        return String::new();
    }
    token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// 公开视图：只含显示名、邮箱、计划与令牌尾号，不含任何令牌。
pub fn view_of(session: &Session) -> Value {
    let name = if !session.name.is_empty() {
        session.name.clone()
    } else {
        session.display()
    };
    let mut view = json!({
        "name": name,
        "nickname": name,
        "email": if session.email.is_empty() { Value::Null } else { json!(session.email) },
        "accountId": if session.aws_account_id.is_empty() { Value::Null } else { json!(session.aws_account_id) },
        "tokenTail": token_tail(&session.access_token),
        "hasCredentials": !session.access_token.is_empty() || !session.id_token.is_empty(),
        "hasRefreshToken": !session.refresh_token.is_empty(),
        "canRefresh": !session.refresh_token.is_empty() && !session.client_id.is_empty(),
        "longLived": !session.refresh_token.is_empty(),
        "available": true,
        "validation": "online_identity"
    });
    if session.expires_at > 0 {
        view["expiresAt"] = json!(session.expires_at);
    }
    if !session.account_name.is_empty() {
        view["plan"] = json!(session.account_name);
    }
    view
}

/// 账号规范化结果：身份 + 公开视图 + secret。
pub fn from_session(session: &Session) -> Result<Value> {
    let identity = session.identity();
    if identity.is_empty() {
        return Err(Error::http(
            409,
            "Amazon Quick 账号缺少稳定身份，请重新登录或补全 user-info",
        )
        .with_code("identity_missing"));
    }
    Ok(json!({
        "identity": identity,
        "public": view_of(session),
        "secret": session.to_value()
    }))
}

pub fn identity(secret: &Value) -> Result<String> {
    let session = Session::parse(secret)?;
    let id = session.identity();
    if id.is_empty() {
        return Err(
            Error::http(409, "Amazon Quick 账号缺少稳定身份，请重新登录")
                .with_code("identity_missing"),
        );
    }
    Ok(id)
}

pub fn view(secret: &Value) -> Result<Value> {
    let session = Session::parse(secret).unwrap_or_default();
    Ok(view_of(&session))
}

/// 手工导入：会话 JSON 文本或对象，可带备注名。
pub fn normalize(params: &Value) -> Result<Value> {
    let payload = match params["source"]["kind"].as_str() {
        Some("file_text") => json!(params["source"]["content"].as_str().unwrap_or("")),
        Some("manual") => params["source"]["payload"].clone(),
        _ => return Err(errors::invalid("请通过添加账号表单导入 Amazon Quick 会话")),
    };
    let (value, name) = if let Some(fields) = payload.as_object() {
        if fields.contains_key("methodIndex") {
            own_provider(&payload)?;
            if payload["methodIndex"].as_u64() != Some(1) {
                return Err(errors::invalid("请选择会话 JSON 导入"));
            }
            let inputs = payload["inputs"]
                .as_object()
                .ok_or_else(|| errors::invalid("Amazon Quick 登录字段必须为对象"))?;
            if inputs.iter().any(|(key, value)| {
                !matches!(key.as_str(), "credentialJson" | "session" | "name") || !value.is_string()
            }) {
                return Err(errors::invalid("Amazon Quick 登录包含未声明字段"));
            }
            let session_text = inputs
                .get("credentialJson")
                .or_else(|| inputs.get("session"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let input_name = inputs
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| util::text(params, &["name"]));
            (json!(session_text), input_name)
        } else {
            (payload.clone(), util::text(params, &["name"]))
        }
    } else {
        (payload.clone(), util::text(params, &["name"]))
    };
    let mut session = from_manual(&value)?;
    let cleaned_name = util::clean(&name);
    if !cleaned_name.is_empty() {
        session.name = cleaned_name;
    }
    from_session(&session)
}

/// 以 CAS 方式写回 secret；账号已被替换时中止。
pub fn persist(before: &Value, session: &Session) -> Result<()> {
    let mut secret = before["secret"].clone();
    if let Some(fields) = session.to_value().as_object() {
        for (key, value) in fields {
            secret[key] = value.clone();
        }
    }
    let result = sdk::host(
        "account.update",
        json!({ "expect": before["secret"], "secret": secret, "public": view_of(session) }),
    )?;
    if result["updated"] != true {
        return Err(account_changed(
            "Amazon Quick 凭据在续期写回时被并发更新，已放弃本次旧令牌结果，请重试",
        ));
    }
    Ok(())
}

/// 对话与查询期间账号被替换、停用或凭据被改写时中止本次操作。
pub fn unchanged(before: &Value) -> Result<()> {
    let after = sdk::account()?;
    if ["id", "provider", "identity", "secret"]
        .iter()
        .any(|key| before[*key] != after[*key])
        || sdk::account_disabled(&after)
    {
        return Err(account_changed(
            "Amazon Quick 账号在操作期间已变化，请重新发起",
        ));
    }
    Ok(())
}

fn refresh_key(record: &Value) -> String {
    format!(
        "aws-quick:refresh:{}",
        util::hash(record["id"].as_str().unwrap_or(""), 32)
    )
}

/// 用刷新令牌换新凭据并落盘；预约保证同一刷新令牌只消耗一次。
pub fn renew(record: &Value, session: &Session) -> Result<Session> {
    if session.refresh_token.is_empty() {
        return Err(errors::login_expired(
            "Amazon Quick 登录已过期且没有 refresh_token，请重新登录",
        ));
    }
    let key = refresh_key(record);
    let material = util::hash(&session.refresh_token, 64);
    let reservation = refresh_guard::Reservation::acquire(&key, &material)?;
    let region = if session.idc_region.is_empty() {
        "us-east-1"
    } else {
        session.idc_region.as_str()
    };
    let now = util::now_sec()?;
    let mut fresh = session.clone();
    let outcome = oauth::refresh(region, session).and_then(|tokens| {
        apply_tokens(&mut fresh, &tokens, now);
        persist(record, &fresh)?;
        Ok(())
    });
    match outcome {
        Ok(()) => {
            reservation.complete()?;
            Ok(fresh)
        }
        Err(error) if error.status == Some(401) || error.status == Some(403) => {
            // 上游明确拒绝：刷新令牌已失效，释放预约以便用户重新登录后不再被拦。
            let _ = reservation.complete();
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub fn apply_tokens(session: &mut Session, tokens: &Tokens, now: i64) {
    session.access_token = tokens.access.clone();
    if !tokens.refresh.is_empty() {
        session.refresh_token = tokens.refresh.clone();
    }
    if !tokens.id_token.is_empty() {
        session.id_token = tokens.id_token.clone();
    }
    if tokens.expires_in > 0 {
        session.expires_at = now + tokens.expires_in;
    } else {
        let claims = util::jwt_claims(&session.id_token);
        if let Some(exp) = claims["exp"].as_i64() {
            session.expires_at = exp;
        }
    }
}

/// 读取当前账号并在需要时续期；结果写回 secret 后重新读取。
pub fn prepared() -> Result<Current> {
    let current = record()?;
    if sdk::account_disabled(&current) {
        return Err(Error::http(409, "Amazon Quick 账号已停用").with_code("account_disabled"));
    }
    let session = Session::parse(&current["secret"])?;
    let now = util::now_sec()?;
    if !session.refresh_token.is_empty()
        && session.expires_at > 0
        && session.expiring(REFRESH_MARGIN_SECS, now)
    {
        let _lock = sdk::AccountLock::acquire()?;
        let latest = record()?;
        let latest_session = Session::parse(&latest["secret"])?;
        let fresh = if latest_session.expiring(REFRESH_MARGIN_SECS, util::now_sec()?) {
            renew(&latest, &latest_session)?
        } else {
            latest_session
        };
        // renew 已写回新 secret；重新读取记录，确保后续 unchanged 比对的是最新凭据。
        let latest = record()?;
        return Ok(Current {
            record: latest,
            session: fresh,
        });
    }
    Ok(Current {
        record: current,
        session,
    })
}

pub fn ensure() -> Result<String> {
    Ok(prepared()?.session.bearer().to_string())
}

pub fn expiring(lead_ms: i64) -> Result<bool> {
    let session = Session::parse(&record()?["secret"])?;
    let lead_secs = lead_ms.div_euclid(1000);
    Ok(!session.refresh_token.is_empty()
        && session.expires_at > 0
        && session.expiring(REFRESH_MARGIN_SECS.max(lead_secs), util::now_sec()?))
}

pub fn force() -> Result<String> {
    let current = record()?;
    let session = Session::parse(&current["secret"])?;
    let _lock = sdk::AccountLock::acquire()?;
    let fresh = renew(&current, &session)?;
    Ok(fresh.bearer().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            access_token: "aoa-token-123456".into(),
            refresh_token: "rt".into(),
            id_token: "jwt".into(),
            client_id: "cid".into(),
            expires_at: 1_900_000_000,
            email: "me@example.com".into(),
            aws_account_id: "123".into(),
            tenant_url: "https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
                .into(),
            ws_host: "qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev".into(),
            ..Session::default()
        }
    }

    #[test]
    fn public_view_hides_tokens() {
        let view = view_of(&session());
        let text = view.to_string();
        assert!(!text.contains("aoa-token"));
        assert!(!text.contains("jwt"));
        assert_eq!(view["email"], "me@example.com");
        assert_eq!(view["tokenTail"], "3456");
        assert_eq!(view["canRefresh"], true);
        assert_eq!(view["hasRefreshToken"], true);
    }

    #[test]
    fn normalized_account_carries_identity_and_secret() {
        let value = from_session(&session()).unwrap();
        assert!(value["identity"]
            .as_str()
            .unwrap()
            .starts_with("aws-quick-"));
        assert_eq!(value["secret"]["access_token"], "aoa-token-123456");
        assert!(identity(&value["secret"]).is_ok());
    }

    #[test]
    fn manual_input_accepts_only_declared_fields() {
        let ok = normalize(
            &json!({ "provider": "aws-quick", "source": { "kind": "manual", "payload": {
                "methodIndex": 1, "inputs": { "session": "{\"access_token\":\"x\",\"refresh_token\":\"r\",\"tenant_url\":\"https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev\"}", "name": "工作" }
            }}}),
        )
        .unwrap();
        assert_eq!(ok["secret"]["name"], "工作");
        let top_name = normalize(&json!({ "name": "别名", "source": { "kind": "manual", "payload": {
            "methodIndex": 1, "inputs": { "credentialJson": "{\"access_token\":\"x\",\"tenant_url\":\"https://qbs-cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev\"}" }
        }}}))
        .unwrap();
        assert_eq!(top_name["secret"]["name"], "别名");
        assert!(normalize(&json!({ "source": { "kind": "manual", "payload": { "methodIndex": 1, "inputs": { "cookie": "x" } } } })).is_err());
        assert!(normalize(&json!({ "source": { "kind": "desktop" } })).is_err());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn normalized_account_matches_gateway_type() {
        let value = from_session(&session()).unwrap();
        let parsed: std::result::Result<agent2api_provider_protocol::NormalizedAccount, _> =
            serde_json::from_value(value);
        assert!(
            parsed.is_ok(),
            "NormalizedAccount deserialize failed: {parsed:?}"
        );
    }

    #[test]
    fn tokens_rotate_refresh_and_expiry() {
        let mut current = session();
        let tokens = Tokens {
            access: "new".into(),
            refresh: "rotated".into(),
            id_token: String::new(),
            expires_in: 3600,
        };
        apply_tokens(&mut current, &tokens, 1000);
        assert_eq!(current.refresh_token, "rotated");
        assert_eq!(current.expires_at, 4600);
        assert_eq!(current.id_token, "jwt");
    }
}
