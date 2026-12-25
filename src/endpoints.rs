//! 上游端点、区域与托管登录档位；所有域名都来自 wasm.json 的静态声明。

use agent2api_wasm_sdk::json;
use agent2api_wasm_sdk::Value;

pub const PROVIDER: &str = "aws-quick";
/// 桌面客户端在握手、session_connect 与 user_message 中携带的版本号。
pub const APP_VERSION: &str = "1.2.4660";
pub const SURFACE: &str = "QUICK_WORK_DESKTOP_WINDOWS";
pub const CHANNEL: &str = "prod";
/// 社交登录（Amazon 自有 IdP）的 OIDC scope。
pub const SCOPES: &str = "quicksight:read_write";
pub const DISCOVERY_URL: &str = "https://quick.aws.com/sn";
/// 回调未带 tenantUrl 时的默认社交数据面地址（与 magpie-aws-quick 一致）。
pub const DEFAULT_TENANT_URL: &str =
    "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev";
pub const WS_PATH: &str = "/streaming/quickwork-chat-bidirectional-stream";

pub const DISCOVERY_PROFILE: &str = "aws-quick.discovery.v1";
/// 第二跳按发现的 IDC 区域选择档位；每档最多 4 个授权来源（宿主限制）。
const OIDC_PROFILES: [&str; 4] = [
    "aws-quick.oidc-a.v1",
    "aws-quick.oidc-b.v1",
    "aws-quick.oidc-c.v1",
    "aws-quick.oidc-d.v1",
];
const OIDC_REGIONS: [&[&str]; 4] = [
    &["us-east-1", "us-west-2", "eu-central-1", "eu-west-1"],
    &["us-east-2", "us-west-1", "eu-west-2", "eu-north-1"],
    &[
        "eu-south-1",
        "ap-southeast-1",
        "ap-southeast-2",
        "ap-northeast-1",
    ],
    &["ap-northeast-2", "ca-central-1", "sa-east-1"],
];

/// 已声明支持的区域判断：与 wasm.json `origins`（≤32 条）和托管登录档一致。
/// 宿主非 Kiro 插件 `origins` 上限 32 条，OIDC 精确来源与数据面单级通配各需 1 条/区域，
/// 因此只声明这 15 个区域（1 个 quick.aws.com + 15 个 OIDC + 15 个数据面通配 = 31 条）。
pub fn supported_region(region: &str) -> bool {
    OIDC_REGIONS.iter().any(|group| group.contains(&region))
}

pub fn oidc_origin(region: &str) -> Option<String> {
    supported_region(region).then(|| format!("https://oidc.{region}.amazonaws.com"))
}

/// 第二跳（授权码回调）的托管登录档位：区域必须在声明的授权来源内。
pub fn code_profile(region: &str) -> Option<&'static str> {
    OIDC_REGIONS
        .iter()
        .position(|regions| regions.contains(&region))
        .map(|index| OIDC_PROFILES[index])
}

/// 验证会话给出的租户 / WebSocket 主机名属于 wasm.json 已声明的数据面通配范围，
/// 防止把 id_token 发到任意主机。
pub fn data_plane_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return false;
    }
    let Some((label, rest)) = host.split_once(".dp.appintegrations.") else {
        return false;
    };
    // 只允许单级子域（与 wasm.json 的 https://*.dp.appintegrations.<region>... 通配一致）。
    if label.is_empty()
        || label.len() > 63
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return false;
    }
    rest.strip_suffix(".prod.plato.ai.aws.dev")
        .is_some_and(supported_region)
}

pub fn models() -> Value {
    json!([
        { "id": "fast", "name": "Quick Fast", "context_length": 1_000_000, "output_limit": 64_000 },
        { "id": "balanced", "name": "Quick Balanced", "context_length": 1_000_000, "output_limit": 64_000 },
        { "id": "smart", "name": "Quick Smart", "context_length": 1_000_000, "output_limit": 64_000 },
        { "id": "advanced", "name": "Quick Advanced", "context_length": 1_000_000, "output_limit": 64_000 }
    ])
}

/// 模型 ID 即 agent_mode；未知模型回落到 smart。
pub fn mode_for(model: &str) -> &'static str {
    let bare = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    match bare.as_str() {
        "fast" => "fast",
        "balanced" => "balanced",
        "smart" => "smart",
        "advanced" => "advanced",
        _ => "smart",
    }
}

/// reasoning_effort → thinking_effort；无效值返回 None（由服务端决定）。
pub fn effort_for(value: Option<&str>) -> Option<&'static str> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" | "false" => Some("off"),
        "low" | "minimal" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" | "enabled" | "true" => Some("high"),
        "max" | "xhigh" => Some("max"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_and_effort_map_like_magpie() {
        assert_eq!(mode_for("aws-quick/fast"), "fast");
        assert_eq!(mode_for("Advanced"), "advanced");
        assert_eq!(mode_for("claude-x"), "smart");
        assert_eq!(effort_for(Some("xhigh")), Some("max"));
        assert_eq!(effort_for(Some("bogus")), None);
        assert_eq!(effort_for(None), None);
    }

    #[test]
    fn data_plane_hosts_are_region_bound() {
        assert!(data_plane_host(
            "qbs-cell001abc.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        ));
        assert!(data_plane_host(
            "cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        ));
        assert!(data_plane_host(
            "qbs-x.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        ));
        assert!(!data_plane_host(
            "qbs-x.dp.appintegrations.eu-west-3.prod.plato.ai.aws.dev"
        ));
        assert!(oidc_origin("eu-west-3").is_none());
        assert!(!data_plane_host(
            "cell001.dp.appintegrations.us-east-1.beta.plato.ai.aws.dev"
        ));
        assert!(!data_plane_host("evil.example.com"));
        assert!(!data_plane_host(
            "qbs-cell.a.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev"
        ));
    }

    #[test]
    fn code_profiles_cover_declared_regions_only() {
        assert_eq!(code_profile("us-east-1"), Some("aws-quick.oidc-a.v1"));
        assert_eq!(code_profile("sa-east-1"), Some("aws-quick.oidc-d.v1"));
        assert_eq!(code_profile("af-south-1"), None);
        assert!(oidc_origin("af-south-1").is_none());
    }

    #[test]
    fn wasm_json_origins_and_profiles_match_declared_regions() {
        let wasm: serde_json::Value = serde_json::from_str(include_str!("../wasm.json")).unwrap();
        let origins: Vec<&str> = wasm["origins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(origins.len() <= 32, "non-Kiro origins limit is 32");
        let expected_total = 1 + OIDC_REGIONS.iter().map(|g| g.len() * 2).sum::<usize>();
        assert_eq!(origins.len(), expected_total);
        let mut expected = vec!["https://quick.aws.com".to_string()];
        let mut profile_regions = Vec::new();
        for (idx, group) in OIDC_REGIONS.iter().enumerate() {
            for region in group.iter() {
                assert!(supported_region(region));
                expected.push(oidc_origin(region).unwrap());
                expected.push(format!(
                    "https://*.dp.appintegrations.{region}.prod.plato.ai.aws.dev"
                ));
                profile_regions.push(*region);
            }
            // Each profile in wasm.json must declare exactly this group's origins.
            let profile_id = OIDC_PROFILES[idx];
            let profiles = wasm["managed_login"]["custom_loopback_profiles"]
                .as_array()
                .unwrap();
            let prof = profiles
                .iter()
                .find(|p| p["id"].as_str() == Some(profile_id))
                .unwrap();
            let declared: Vec<&str> = prof["authorization_origins"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(declared.len(), group.len());
            for region in group.iter() {
                let want = format!("https://oidc.{region}.amazonaws.com");
                assert!(declared.contains(&want.as_str()));
            }
        }
        assert_eq!(profile_regions.len(), 15);
        for want in &expected {
            assert!(origins.contains(&want.as_str()), "missing origin {want}");
        }
        let auth_origins = wasm["managed_login"]["authorization_origins"]
            .as_array()
            .unwrap();
        assert_eq!(auth_origins.len(), 16);
    }
}
