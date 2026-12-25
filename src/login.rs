//! 宿主托管的两跳登录：第一跳 `/callback` 发现租户并注册 OIDC 客户端，第二跳 `/` 收授权码换令牌。
//! 监听端口、步骤发布与输入消费全部来自宿主；流程状态存于 Login 作用域并以 CAS 写入，
//! 失败不重发授权码、不延长原流程期限。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::managed,
    state::{self, Scope, Snapshot},
    Error, Result, Value,
};
use url::Url;

use crate::{account, credentials::LOGIN_TTL_MS, endpoints, errors, oauth, util};

const KEY: &str = "aws-quick.oauth";
const SCHEMA: u32 = 1;
const INSTRUCTIONS: &str = "本登录共需先后打开两个不同的网页，不是重复打开同一页面：第 1 步打开【第 1 个网页】Amazon 登录页，登录后自动回到面板；第 2 步打开【第 2 个网页】AWS 授权页，在第 1 步完成后出现，需点击其授权链接打开并确认允许。两步共用 5 分钟期限，超时需重新发起登录。";
const HINT_DISCOVERY: &str =
    "第 1/2 步：请在打开的 Amazon 页面完成登录，登录后浏览器会显示回执页并自动返回面板；完成当前页后还需打开【第 2 个网页】完成 AWS 授权。";
const HINT_CODE: &str = "第 2/2 步（最后一步）：现在打开【第 2 个网页】（最后一个）完成 AWS 授权——请点击上方「第 2 步（最后一步）：AWS 授权」卡片里的授权链接。若浏览器未自动弹出，请手动点击该链接，不要在按钮处干等。两步共用 5 分钟期限，超时请重新发起登录。";

fn pending_hint(hint: &str) -> Value {
    // 宿主按 proto::LoginPoll 反序列化，Pending 的提示字段名是 hint（SDK 的 login::pending 用 interaction 字段，不会写入 hint）。
    json!({ "state": "pending", "hint": hint })
}

pub fn methods() -> Value {
    json!({ "methods": [
        {
            "methodIndex": 0, "type": "oauth", "label": "Amazon Quick 网页登录",
            "instructions": INSTRUCTIONS,
            "prompts": [
                { "key": "name", "type": "text", "label": "备注名", "optional": true }
            ],
            "browserMode": "choice", "manualCallback": true, "callbackInput": "url",
            "validatesCallback": true, "localOnly": false
        },
        {
            "methodIndex": 1, "type": "api", "label": "导入会话 JSON",
            "instructions": "粘贴 magpie-aws-quick 导出的 OAuth 会话记录或包含 id_token / refresh_token 的账号 JSON；包含 refresh_token 时支持自动续期。",
            "prompts": [
                { "key": "session", "type": "text", "label": "会话 JSON", "secret": true,
                    "placeholder": "{\"jwt\":\"…\",\"tokens\":{\"refresh_token\":\"…\"},\"client\":{…}}" },
                { "key": "name", "type": "text", "label": "备注名", "optional": true }
            ]
        }
    ] })
}

fn invalid() -> Error {
    Error::http(409, "Amazon Quick 登录流程已失效或阶段不一致，请重新发起")
        .with_code("aws_quick_login_invalid")
}

fn failed(message: &str) -> Value {
    json!({ "state": "failed", "message": message })
}

fn nonce_like(value: &str) -> bool {
    (16..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn context(params: &Value) -> Result<managed::Context> {
    let context = managed::context()?;
    if context.provider != endpoints::PROVIDER
        || context.method_index != 0
        || params["provider"].as_str() != Some(endpoints::PROVIDER)
        || params["flow"].as_str() != Some(context.flow.as_str())
        || params["interaction"].as_str() != Some(context.interaction.as_str())
        || !nonce_like(&context.interaction)
        || !nonce_like(&context.flow)
        || !context.flow.starts_with("managed_")
        || context.remaining_ms == 0
        || context.expires_at <= util::now()?
        || !context
            .authorization_origins
            .iter()
            .any(|origin| origin == "https://quick.aws.com")
    {
        return Err(invalid());
    }
    Ok(context)
}

fn ttl(context: &managed::Context) -> Result<i64> {
    let left = context
        .expires_at
        .checked_sub(util::now()?)
        .filter(|left| *left >= 1)
        .ok_or_else(invalid)?;
    let left = left
        .min(i64::try_from(context.remaining_ms).map_err(|_| invalid())?)
        .min(LOGIN_TTL_MS);
    if left < 1000 {
        return Err(invalid());
    }
    Ok(left)
}

fn save(before: &Snapshot, value: Value, context: &managed::Context) -> Result<Snapshot> {
    if !before.compatible
        || !state::compare_exchange(
            Scope::Login,
            KEY,
            SCHEMA,
            before.revision,
            value.clone(),
            ttl(context)?,
        )?
    {
        return Err(invalid());
    }
    let after = state::get(Scope::Login, KEY, SCHEMA)?;
    if !after.compatible || after.value != value {
        return Err(invalid());
    }
    Ok(after)
}

fn clear(before: &Snapshot) -> Result<()> {
    if !before.compatible
        || !state::compare_exchange(
            Scope::Login,
            KEY,
            SCHEMA,
            before.revision,
            Value::Null,
            1000,
        )?
    {
        return Err(invalid());
    }
    let after = state::get(Scope::Login, KEY, SCHEMA)?;
    if !after.compatible || !after.value.is_null() {
        return Err(invalid());
    }
    Ok(())
}

/// 只清理仍属于本 flow 的快照，避免迟到失败覆盖用户新发起的登录。
fn clear_if_current(context: &managed::Context) {
    if let Ok(latest) = state::get(Scope::Login, KEY, SCHEMA) {
        if latest.compatible
            && !latest.value.is_null()
            && latest.value["flow"] == context.flow
            && latest.value["expiresAt"].as_i64() == Some(context.expires_at)
        {
            let _ = clear(&latest);
        }
    }
}

fn current(context: &managed::Context) -> Result<Snapshot> {
    let snapshot = state::get(Scope::Login, KEY, SCHEMA)?;
    if !snapshot.compatible
        || snapshot.value["flow"] != context.flow
        || snapshot.value["interaction"] != context.interaction
        || snapshot.value["expiresAt"].as_i64() != Some(context.expires_at)
        || !matches!(snapshot.value["phase"].as_str(), Some("discovery" | "code"))
    {
        return Err(invalid());
    }
    ttl(context)?;
    Ok(snapshot)
}

/// 宿主签发的本机回调租约；端口从回调地址解析，第二跳必须复用同一端口。
#[derive(Clone)]
struct Lease {
    id: String,
    url: String,
    port: u16,
}

impl Lease {
    fn open(profile: &str, context: &managed::Context) -> Result<Self> {
        let value = managed::open_loopback(profile, &context.interaction)?;
        let lease = Self {
            id: value.lease_id,
            url: value.callback_url,
            port: 0,
        };
        let parsed = Url::parse(&lease.url).map_err(|_| invalid())?;
        let port = parsed.port().ok_or_else(invalid)?;
        if !nonce_like(&lease.id)
            || lease.url.len() > 256
            || parsed.scheme() != "http"
            || !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            || port < 1024
            || parsed.query().is_some()
            || value.expires_at <= util::now()?
        {
            return Err(invalid());
        }
        Ok(Self { port, ..lease })
    }

    fn value(&self) -> Value {
        json!({ "id": self.id, "url": self.url })
    }

    fn from_saved(value: &Value, profile_path: &str) -> Result<Self> {
        let lease = Self {
            id: value["id"]
                .as_str()
                .filter(|id| nonce_like(id))
                .ok_or_else(invalid)?
                .to_string(),
            url: value["url"].as_str().ok_or_else(invalid)?.to_string(),
            port: 0,
        };
        let parsed = Url::parse(&lease.url).map_err(|_| invalid())?;
        if parsed.scheme() != "http"
            || !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            || parsed.path() != profile_path
            || parsed.query().is_some()
            || lease.url.split('?').next() != Some(lease.url.as_str())
        {
            return Err(invalid());
        }
        let port = parsed
            .port()
            .filter(|port| *port >= 1024)
            .ok_or_else(invalid)?;
        Ok(Self { port, ..lease })
    }
}

/// AWS OIDC 公共客户端只接受空路径（无尾斜杠）的回环 redirect_uri；
/// 注册 redirectUris、authorize 的 redirect_uri 与换码的 redirectUri 必须完全一致。
fn loopback_redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn publish(
    context: &managed::Context,
    title: &str,
    message: &str,
    url: &str,
    lease: &Lease,
) -> Result<String> {
    let step = managed::publish_browser(&context.interaction, title, message, url, &lease.id)?;
    let id = step["id"]
        .as_str()
        .filter(|id| nonce_like(id))
        .ok_or_else(invalid)?
        .to_string();
    if id == context.interaction
        || step["type"] != "managed"
        || step["provider"] != context.provider
        || step["flow"] != context.flow
        || step["methodIndex"].as_u64() != Some(context.method_index)
        || step["status"] != "ready"
        || step["expiresAt"].as_i64() != Some(context.expires_at)
        || !step["captcha"].is_null()
        || step["browser"]["url"] != url
        || step["browser"]["manualCallback"] != true
        || step["browser"]["callbackInput"] != "url"
    {
        return Err(invalid());
    }
    Ok(id)
}

/// 回调地址必须精确落在当前租约上；与宿主 loopback::check 的基址约束保持一致。
fn parse_callback(input: &Value, lease: &Lease) -> Result<Url> {
    let raw = input["url"]
        .as_str()
        .or_else(|| input.as_str())
        .filter(|raw| {
            !raw.is_empty()
                && raw.len() <= 8192
                && !raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                && !raw.bytes().any(|byte| byte == b'\\')
        })
        .ok_or_else(invalid)?;
    let url = Url::parse(raw).map_err(|_| invalid())?;
    let lease_parsed = Url::parse(&lease.url).map_err(|_| invalid())?;
    let expected_host = lease_parsed.host_str().unwrap_or("").to_string();
    let expected_path = lease_parsed.path().to_string();
    let port = url.port().unwrap_or(80);
    if url.scheme() != "http"
        || url.host_str() != Some(expected_host.as_str())
        || port != lease.port
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path() != expected_path
    {
        return Err(invalid());
    }
    if url.query().is_none() {
        return Err(invalid());
    }
    Ok(url)
}

/// 查询串校验：限制数量、键值长度、控制字符、重复键与替换字符；不拒绝多余的非关键参数，
/// 只由 `get` 读取白名单字段（与上游 URLSearchParams 行为一致）。
fn query(url: &Url) -> Result<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (key, value) in url.query_pairs() {
        if pairs.len() >= 32
            || key.is_empty()
            || key.len() > 128
            || value.len() > 8192
            || key.chars().any(char::is_control)
            || value.chars().any(char::is_control)
            || value.contains('\u{fffd}')
            || pairs.iter().any(|(seen, _)| seen == key.as_ref())
        {
            return Err(invalid());
        }
        pairs.push((key.into_owned(), value.into_owned()));
    }
    Ok(pairs)
}

fn get<'a>(pairs: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| {
            pairs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        })
        .filter(|value| !value.is_empty())
}

fn denied(pairs: &[(String, String)]) -> Option<Value> {
    let error = get(pairs, &["error"])?;
    let description = get(pairs, &["error_description"]).unwrap_or("");
    Some(failed(&format!("Amazon 登录被拒绝：{error} {description}")))
}

pub fn start(params: &Value) -> Result<Value> {
    if params["payload"]["methodIndex"]
        .as_u64()
        .is_some_and(|index| index != 0)
        || params["method"].as_str() != Some("browser")
    {
        return Err(errors::invalid(
            "会话 JSON 请通过添加账号表单提交，不发起网页登录",
        ));
    }
    let context = context(params)?;
    let inputs = params["payload"]["inputs"].as_object();
    if inputs.is_some_and(|fields| {
        fields.iter().any(|(key, value)| {
            key != "name" || !value.is_string() || value.as_str().is_none_or(|v| v.len() > 200)
        })
    }) {
        return Err(errors::invalid("Amazon Quick 登录包含未声明字段"));
    }
    let name = inputs
        .and_then(|fields| fields.get("name"))
        .and_then(Value::as_str)
        .map(util::clean)
        .unwrap_or_default();
    let before = state::get(Scope::Login, KEY, SCHEMA)?;
    if !before.compatible || !before.value.is_null() {
        return Err(invalid());
    }
    let attempt = util::nonce(24)?;
    save(
        &before,
        json!({
            "phase": "reserving", "flow": context.flow, "interaction": context.interaction,
            "expiresAt": context.expires_at, "attempt": attempt
        }),
        &context,
    )?;
    let result = (|| {
        let lease = Lease::open(endpoints::DISCOVERY_PROFILE, &context)?;
        let nonce = util::nonce(24)?;
        let state_value = util::nonce(24)?;
        let verifier = util::nonce(48)?;
        let surface = format!("desktop:{nonce}:{}:{}", lease.port, endpoints::APP_VERSION);
        let url = format!(
            "{}?qwSurface={}&nonce={}",
            endpoints::DISCOVERY_URL,
            util::query(&surface),
            util::query(&nonce)
        );
        let interaction = publish(
            &context,
            "第 1 步（共 2 步）：Amazon 登录（【第 1 个网页】）",
            "请在打开的 Amazon 页面完成登录（这是【第 1 个网页】）。登录成功后浏览器会显示回执页并回到面板，随后还需打开【第 2 个网页】完成 AWS 授权。两步共用 5 分钟期限，超时需重新发起登录。",
            &url,
            &lease,
        )?;
        let reserved = state::get(Scope::Login, KEY, SCHEMA)?;
        if !reserved.compatible || reserved.value["attempt"] != attempt {
            return Err(invalid());
        }
        save(
            &reserved,
            json!({
                "phase": "discovery", "flow": context.flow, "interaction": interaction,
                "expiresAt": context.expires_at, "lease": lease.value(), "nonce": nonce,
                "state": state_value, "verifier": verifier, "name": name, "attempt": attempt
            }),
            &context,
        )?;
        Ok(json!({
            "flow": context.flow, "url": "", "poll_interval_ms": 1000, "external_browser": true,
            "allowed_hosts": [], "instructions": INSTRUCTIONS
        }))
    })();
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            clear_if_current(&context);
            Err(error)
        }
    }
}

fn discovery(context: &managed::Context, snapshot: &Snapshot, input: &Value) -> Result<Value> {
    let lease = Lease::from_saved(&snapshot.value["lease"], "/callback")?;
    let url = parse_callback(input, &lease)?;
    let pairs = query(&url)?;
    if let Some(denied) = denied(&pairs) {
        clear(snapshot)?;
        return Ok(denied);
    }
    if get(&pairs, &["nonce"]) != snapshot.value["nonce"].as_str().filter(|s| !s.is_empty()) {
        return Err(invalid());
    }
    let issuer_url = get(&pairs, &["issuerUrl", "issuer_url", "issuer"])
        .ok_or_else(invalid)?
        .to_string();
    let tenant_raw = get(&pairs, &["tenantUrl", "tenant_url"]).unwrap_or("");
    let region = get(&pairs, &["idcRegion", "idc_region"])
        .unwrap_or("us-east-1")
        .to_ascii_lowercase();
    let profile = endpoints::code_profile(&region).ok_or_else(|| {
        Error::http(
            400,
            format!("当前 AWS 目录地区 {region} 不在插件声明支持的 15 个区域内，无法登录"),
        )
        .with_code("unsupported_region")
    })?;
    let tenant_url = if tenant_raw.is_empty() {
        endpoints::DEFAULT_TENANT_URL.to_string()
    } else {
        oauth::normalize_tenant(tenant_raw)?
    };
    // 注册客户端与第二跳监听都在本次调用内完成；先 CAS 占用流程，不让 poll 并行介入。
    let attempt = util::nonce(24)?;
    let mut reserved = snapshot.value.clone();
    reserved["phase"] = json!("registering");
    reserved["attempt"] = json!(attempt);
    save(snapshot, reserved, context)?;
    let result = (|| {
        let redirect_uri = loopback_redirect_uri(lease.port);
        let redirect_uris = vec![redirect_uri.clone()];
        let (client_id, client_secret) =
            oauth::register_client(&region, &issuer_url, &redirect_uris)?;
        let next = Lease::open(profile, context)?;
        if next.port != lease.port {
            return Err(
                Error::http(409, "本机回调端口在两步授权之间被占用，请重新发起登录")
                    .with_code("aws_quick_login_invalid"),
            );
        }
        let authorize = oauth::authorize_url(
            &region,
            &client_id,
            &redirect_uri,
            snapshot.value["state"].as_str().unwrap_or(""),
            &util::challenge(snapshot.value["verifier"].as_str().unwrap_or("")),
        )?;
        let interaction = publish(
            context,
            "第 2 步（最后一步）：AWS 授权（【第 2 个网页】）",
            "第 1 步已完成，现在请打开【第 2 个网页】（最后一个）：点击下方授权链接打开 AWS 授权页并确认允许。若浏览器未自动弹出，请手动点击此授权链接，不要只等按钮；两步共用 5 分钟期限，超时需重新发起登录。",
            &authorize,
            &next,
        )?;
        let owned = state::get(Scope::Login, KEY, SCHEMA)?;
        if !owned.compatible || owned.value["attempt"] != attempt {
            return Err(invalid());
        }
        save(
            &owned,
            json!({
                "phase": "code", "flow": context.flow, "interaction": interaction,
                "expiresAt": context.expires_at, "lease": next.value(), "nonce": snapshot.value["nonce"],
                "state": snapshot.value["state"], "verifier": snapshot.value["verifier"],
                "name": snapshot.value["name"], "attempt": attempt,
                "region": region, "issuer_url": issuer_url,
                "tenant_url": tenant_url, "client_id": client_id, "client_secret": client_secret
            }),
            context,
        )?;
        Ok(pending_hint(HINT_CODE))
    })();
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            clear_if_current(context);
            Err(error)
        }
    }
}

fn code(context: &managed::Context, snapshot: &Snapshot, input: &Value) -> Result<Value> {
    let lease = Lease::from_saved(&snapshot.value["lease"], "/")?;
    let url = parse_callback(input, &lease)?;
    let pairs = query(&url)?;
    if let Some(denied) = denied(&pairs) {
        clear(snapshot)?;
        return Ok(denied);
    }
    if get(&pairs, &["state"]) != snapshot.value["state"].as_str().filter(|s| !s.is_empty()) {
        return Err(invalid());
    }
    let code = get(&pairs, &["code"]).ok_or_else(invalid)?;
    let value = &snapshot.value;
    let region = value["region"].as_str().unwrap_or("us-east-1");
    let redirect_uri = loopback_redirect_uri(lease.port);
    let exchange = oauth::exchange(
        region,
        value["client_id"].as_str().unwrap_or(""),
        value["client_secret"].as_str().unwrap_or(""),
        code,
        &redirect_uri,
        value["verifier"].as_str().unwrap_or(""),
    );
    // 授权码只能用一次：先清除共享流程材料，后续结果绝不允许再次换码。
    clear(snapshot)?;
    let tokens = exchange?;
    ttl(context)?;
    let tenant_url = value
        .get("tenant_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(endpoints::DEFAULT_TENANT_URL)
        .to_string();
    let info = oauth::user_info(&tenant_url, &tokens.access)?;
    let device_id = util::uuid()?;
    let login = oauth::Login {
        region: region.to_string(),
        issuer_url: value["issuer_url"].as_str().unwrap_or("").to_string(),
        tenant_url,
        client_id: value["client_id"].as_str().unwrap_or("").to_string(),
        client_secret: value["client_secret"].as_str().unwrap_or("").to_string(),
        info,
        device_id,
    };
    let mut session = oauth::build_session(&tokens, &login, util::now_sec()?);
    session.name = value["name"].as_str().map(util::clean).unwrap_or_default();
    ttl(context)?;
    Ok(sdk::login::done(account::from_session(&session)?))
}

pub fn callback(params: &Value) -> Result<Value> {
    let context = context(params)?;
    let snapshot = current(&context)?;
    let input = managed::take_input()?;
    let phase = snapshot.value["phase"].as_str().unwrap_or("").to_string();
    let result = match phase.as_str() {
        "discovery" => discovery(&context, &snapshot, &input),
        "code" => code(&context, &snapshot, &input),
        _ => Err(invalid()),
    };
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            if errors::host_stop(&error) {
                return Err(error);
            }
            // 本地校验或交换失败：终止本 flow 状态，避免用旧材料重试换码；只清理仍属于本 flow 的记录。
            clear_if_current(&context);
            Err(error)
        }
    }
}

pub fn poll(params: &Value) -> Result<Value> {
    let context = context(params)?;
    let snapshot = current(&context)?;
    let hint = if snapshot.value["phase"].as_str() == Some("code") {
        HINT_CODE
    } else {
        HINT_DISCOVERY
    };
    Ok(pending_hint(hint))
}

pub fn cancel(params: &Value) -> Result<Value> {
    let flow = params["flow"]
        .as_str()
        .filter(|flow| flow.starts_with("managed_") && nonce_like(flow))
        .ok_or_else(invalid)?;
    for _ in 0..3 {
        let before = state::get(Scope::Login, KEY, SCHEMA)?;
        if !before.compatible || !before.value.is_null() && before.value["flow"] != flow {
            return Err(invalid());
        }
        if before.value.is_null() {
            return Ok(Value::Null);
        }
        if state::compare_exchange(
            Scope::Login,
            KEY,
            SCHEMA,
            before.revision,
            Value::Null,
            1000,
        )? {
            return Ok(Value::Null);
        }
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(path: &str) -> Lease {
        Lease {
            id: "lease_0123456789abcdef".into(),
            url: format!("http://127.0.0.1:43641{path}"),
            port: 43641,
        }
    }

    #[test]
    fn pending_hint_matches_host_login_poll_contract() {
        let value = pending_hint(HINT_CODE);
        assert_eq!(value["state"], "pending");
        assert_eq!(value["hint"], HINT_CODE);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let parsed: agent2api_provider_protocol::LoginPoll =
                serde_json::from_value(value).unwrap();
            assert!(matches!(
                parsed,
                agent2api_provider_protocol::LoginPoll::Pending { hint: Some(ref h) } if h == HINT_CODE
            ));
        }
    }

    #[test]
    fn instructions_state_two_distinct_pages_and_shared_deadline() {
        // 用户反馈：必须明确“共需先后打开两个不同网页”，并说明两步共用 5 分钟期限。
        assert!(INSTRUCTIONS.contains("两个不同的网页"));
        assert!(INSTRUCTIONS.contains("不是重复打开同一页面"));
        assert!(INSTRUCTIONS.contains("Amazon 登录页"));
        assert!(INSTRUCTIONS.contains("AWS 授权页"));
        assert!(INSTRUCTIONS.contains("5 分钟"));
        assert!(INSTRUCTIONS.contains("重新发起"));
        assert!(INSTRUCTIONS.contains("第 1 步"));
        assert!(INSTRUCTIONS.contains("第 2 步"));
        // 宿主为纯文本渲染（web_shim.rs 用 escapeHtml + white-space:pre-wrap，
        // plugin-login-managed.tsx 用 whitespace-pre-wrap 文本节点），Markdown 星号与 HTML 都不会生效，
        // 因此关键短语用【】包裹做可见强调。
        assert!(INSTRUCTIONS.contains("【第 1 个网页】"));
        assert!(INSTRUCTIONS.contains("【第 2 个网页】"));
    }

    #[test]
    fn hints_cover_second_page_when_not_auto_opened() {
        // 第 1 步提示要预告还需打开第 2 个网页；第 2 步提示要明确“现在打开第 2 个网页（最后一个）”。
        assert!(HINT_DISCOVERY.contains("第 1/2 步"));
        assert!(HINT_DISCOVERY.contains("第 2 个网页"));
        assert!(!HINT_DISCOVERY.contains("已完成"));
        assert!(HINT_CODE.contains("第 2/2 步"));
        assert!(HINT_CODE.contains("最后一个"));
        assert!(HINT_CODE.contains("第 2 个网页"));
        // 第 2 步必须要求手动点链接，不得只等按钮；不承诺一定自动弹出。
        assert!(HINT_CODE.contains("手动点击该链接"));
        assert!(HINT_CODE.contains("不要"));
        assert!(HINT_CODE.contains("5 分钟"));
        // 按钮/链接指代与现有 UI 卡片标题一致。
        assert!(HINT_CODE.contains("第 2 步（最后一步）：AWS 授权"));
        assert_eq!(INSTRUCTIONS, methods()["methods"][0]["instructions"]);
    }

    #[test]
    fn key_page_phrases_use_bracket_emphasis_not_markup() {
        // 宿主只做纯文本 + HTML 转义渲染，不解析 Markdown/HTML；文案里不得出现字面 ** 或标签，
        // 关键短语统一用【】强调，避免在 UI 上原样显示星号。
        let method = &methods()["methods"][0];
        let all = [
            INSTRUCTIONS,
            HINT_DISCOVERY,
            HINT_CODE,
            method["instructions"].as_str().unwrap_or(""),
        ];
        for text in all {
            assert!(!text.contains("**"), "unexpected Markdown bold: {text}");
            assert!(!text.contains("<b>"), "unexpected HTML tag: {text}");
            assert!(!text.contains("<strong>"), "unexpected HTML tag: {text}");
        }
        assert!(HINT_DISCOVERY.contains("【第 2 个网页】"));
        assert!(HINT_CODE.contains("【第 2 个网页】"));
        assert_eq!(HINT_DISCOVERY, pending_hint(HINT_DISCOVERY)["hint"]);
    }

    #[test]
    fn custom_loopback_profiles_disable_redirect_in_query_host_default_true() {
        // 宿主 CustomLoopbackProfile 的 redirect_in_query 默认 true，会拿 redirect_uri 参数与
        // lease.uri（带尾斜杠的 http://127.0.0.1:<port>/）逐字节比对；而 AWS OIDC 公共客户端
        // 只接受无尾斜杠的 redirect_uri，所以所有自定义档都必须显式关闭 redirect_in_query。
        let wasm: Value = serde_json::from_str(include_str!("../wasm.json")).unwrap();
        let profiles = wasm["managed_login"]["custom_loopback_profiles"]
            .as_array()
            .unwrap();
        assert_eq!(profiles.len(), 5);
        for prof in profiles {
            assert_eq!(prof["redirect_in_query"], false, "{}", prof["id"]);
            assert!(prof.get("redirect_param").is_none());
            assert_eq!(prof["require_state"], true);
        }
        for prof in &profiles[1..] {
            assert_eq!(prof["state_param"], "state");
            assert_eq!(prof["code_param"], "code");
        }
        assert_eq!(profiles[0]["state_param"], "nonce");
        assert_eq!(profiles[0]["code_param"], "issuerUrl");
        // Amazon /sn 第一跳固定回跳 http://localhost:<port>/callback（非 127.0.0.1），
        // 宿主会校验 HTTP Host 头与租约 host 一致，故发现档必须用 localhost（双栈监听）；
        // 第二跳 AWS OIDC 按我们声明的 redirect_uri 回跳 127.0.0.1，OIDC 档保持 127.0.0.1。
        assert_eq!(profiles[0]["host"], "localhost");
        for prof in &profiles[1..] {
            assert_eq!(prof["host"], "127.0.0.1");
        }
    }

    #[test]
    fn localhost_lease_host_must_match_callback_host_exactly() {
        let local_lease = Lease {
            id: "lease_0123456789abcdef".into(),
            url: "http://localhost:43641/callback".into(),
            port: 43641,
        };
        // Real browser callback shape captured from Chrome: includes account/idcInstanceId and localhost host.
        let ok = parse_callback(
            &json!({ "url": "http://localhost:43641/callback?nonce=abc&account=123&issuerUrl=https%3A%2F%2Foidc.us-east-1.amazonaws.com&tenantUrl=https%3A%2F%2Fcell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev&idcInstanceId=inst&idcRegion=us-east-1" }),
            &local_lease,
        );
        assert!(ok.is_ok());
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/callback?nonce=abc" }),
            &local_lease
        )
        .is_err());
    }

    #[test]
    fn callback_must_match_lease_exactly() {
        let lease = lease("/callback");
        let ok = parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/callback?nonce=abc&issuerUrl=https%3A%2F%2Foidc.us-east-1.amazonaws.com" }),
            &lease,
        );
        assert!(ok.is_ok());
        assert!(
            parse_callback(&json!({ "url": "http://127.0.0.1:43641/callback" }), &lease).is_err()
        );
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43642/callback?nonce=abc" }),
            &lease
        )
        .is_err());
        assert!(parse_callback(
            &json!({ "url": "http://localhost:43641/callback?nonce=abc" }),
            &lease
        )
        .is_err());
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/other?nonce=abc" }),
            &lease
        )
        .is_err());
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/callback?nonce=abc#frag" }),
            &lease
        )
        .is_err());
        assert!(parse_callback(
            &json!({ "url": "http://user@127.0.0.1:43641/callback?nonce=abc" }),
            &lease
        )
        .is_err());
    }

    #[test]
    fn query_format_duplicates_and_extra_keys() {
        let lease = lease("/");
        let url = parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/?code=c&state=s" }),
            &lease,
        )
        .unwrap();
        let pairs = query(&url).unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(get(&pairs, &["code"]), Some("c"));
        let extra = parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/?code=c&state=s&extra=ok" }),
            &lease,
        )
        .unwrap();
        assert_eq!(query(&extra).unwrap().len(), 3);
        let dup = parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/?code=a&code=b&state=s" }),
            &lease,
        )
        .unwrap();
        assert!(query(&dup).is_err());
    }

    #[test]
    fn loopback_redirect_uri_is_empty_path_and_parse_callback_normalizes_slash() {
        let uri = loopback_redirect_uri(43641);
        assert_eq!(uri, "http://127.0.0.1:43641");
        let parsed = Url::parse(&uri).unwrap();
        assert_eq!(parsed.path(), "/");
        assert!(!uri.ends_with('/'));

        let root = lease("/");
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641?code=c&state=s" }),
            &root
        )
        .is_ok());
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/?code=c&state=s" }),
            &root
        )
        .is_ok());
        assert!(parse_callback(
            &json!({ "url": "http://127.0.0.1:43641/callback?code=c&state=s" }),
            &root
        )
        .is_err());
    }

    #[test]
    fn saved_lease_restores_port_and_path() {
        let value = lease("/").value();
        let restored = Lease::from_saved(&value, "/").unwrap();
        assert_eq!(restored.port, 43641);
        assert_eq!(restored.id, "lease_0123456789abcdef");
        assert!(Lease::from_saved(&value, "/callback").is_err());
        let bad = json!({ "id": "x", "url": "http://127.0.0.1:80/" });
        assert!(Lease::from_saved(&bad, "/").is_err());
    }

    #[test]
    fn denial_becomes_failed_state() {
        let pairs = vec![("error".to_string(), "access_denied".to_string())];
        assert_eq!(denied(&pairs).unwrap()["state"], "failed");
        assert!(denied(&[]).is_none());
    }
}
