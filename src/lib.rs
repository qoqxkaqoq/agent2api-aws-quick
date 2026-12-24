//! Amazon Quick（社区版）Agent2API WASM 提供商插件，由 magpie-aws-quick 移植。
//! 无 WASI；仅访问 wasm.json 声明的 quick.aws.com、oidc.<region>.amazonaws.com 与
//! *.dp.appintegrations.<region>.prod.plato.ai.aws.dev，凭据只存在于账号 secret。

mod account;
mod catalog;
mod chat;
mod credentials;
mod endpoints;
mod errors;
mod eventstream;
mod login;
mod oauth;
mod prompt;
mod usage;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{attach, class, rule};
    let meta = json!({
        "id": endpoints::PROVIDER, "label": "Amazon Quick（社区版）", "order": 32,
        "capabilities": {
            "chat": true, "stateful": false, "refresh": true, "model_refresh": false,
            "usage": true, "checkin": false, "claims": false, "web_login": true,
            "sse_model_rewrite": false, "sse_strip_newline_chunks": false,
            "anonymous_default_session": false, "env_credentials": false,
            "system_proxy_when_unset": true, "refresh_uses_account": true,
            "supports_default_model": false
        },
        // 宿主按 LoginMethod 枚举反序列化：只接受 token / browser / sms / desktop / guest。
        "login_methods": [
            { "kind": "browser", "label": "Amazon Quick 网页登录",
                "instructions": "先在打开的 Amazon 页面完成登录，再回到面板点击第二步的 AWS 授权链接。",
                "extra_fields": [] },
            { "kind": "token", "label": "导入会话 JSON",
                "placeholder": "{\"access_token\":\"…\",\"refresh_token\":\"…\",\"id_token\":\"…\"}",
                "extra_fields": [
                    { "key": "name", "label": "备注名", "placeholder": "可留空", "optional": true }
                ] }
        ]
    });
    attach(
        meta,
        vec![
            class("auth", &[401], &["aws_quick_login_expired", "account_login_required"]),
            class("quota", &[429], &["aws_quick_quota_exhausted"]),
            class("rate_limit", &[429], &["upstream_rate_limited"]),
            class("unsupported", &[400], &["unsupported_parameter"]),
        ],
        vec![rule(
            "aws_quick_usage_limit",
            "Quick 账号用量达上限",
            "上游明确返回 usage limit 时冷却该账号并切换其他账号；额度按会话窗口重置。",
            "quota",
            &[429],
            "aws_quick_quota_exhausted",
            "switch_account",
            "fixed",
            1800,
            false,
            7200,
            "account",
        )],
    )
}

fn handle(method: &str, params: Value) -> Result<Value> {
    if method != "init" {
        account::own_provider(&params)?;
    }
    match method {
        "init" => Ok(json!([metadata()])),
        "provider.info" => Ok(metadata()),
        "ping" => Ok(json!(true)),
        "shutdown" => Ok(Value::Null),
        "account.normalize" => account::normalize(&params),
        "account.view" => account::view(&params["secret"]),
        "account.identity" => Ok(json!(account::identity(&params["secret"])?)),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.expiring" => Ok(json!(account::expiring(300_000)?)),
        "token.refresh" => account::force().map(|_| Value::Null),
        "models.list" => catalog::list(),
        "models.refresh" => catalog::list(),
        "usage.query" => usage::query(),
        "conversation" | "chat" | "chat.stream" => chat::forward(params),
        "login.start" => login::start(&params),
        "login.poll" => login::poll(&params),
        "login.callback" => login::callback(&params),
        "login.cancel" => login::cancel(&params),
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false, "ready": false })),
        "images.generate" | "images.edit" => Err(Error::unsupported()),
        "admin.action" => admin(&params),
        "classify" => Ok(errors::classify(status(&params), &params["body"])),
        "is_error_response" => Ok(json!(false)),
        "error.policy" => Ok(json!({ "stop": false })),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        _ => Err(Error::unsupported()),
    }
}

fn status(params: &Value) -> u16 {
    params["status"].as_u64().and_then(|status| u16::try_from(status).ok()).unwrap_or(0)
}

fn admin(params: &Value) -> Result<Value> {
    match params["action"].as_str().unwrap_or("") {
        "auth.methods" => Ok(login::methods()),
        _ => Err(Error::unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_matches_pack_identity() {
        let meta = metadata();
        assert_eq!(meta["id"], endpoints::PROVIDER);
        assert_eq!(meta["login_methods"].as_array().unwrap().len(), 2);
        for method in meta["login_methods"].as_array().unwrap() {
            assert!(matches!(method["kind"].as_str(), Some("token" | "browser" | "sms" | "desktop" | "guest")));
        }
        assert_eq!(meta["capabilities"]["refresh"], true);
    }
}
