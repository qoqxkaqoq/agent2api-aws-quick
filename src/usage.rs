//! 账号额度：Quick 以 entitlement 单位（分钟）计量，通过租户数据面的 qbs-event 查询。
//! 与 magpie 的 lib/usage.mjs 一致：POST {tenant}/integration/quick-work/qbs-event，
//! 返回包在 `eventResponse.getAvailableEntitlementUnitsResponse` 下，Authorization 用 `session.bearer()`。

use agent2api_wasm_sdk::{json, Result, Value};

use crate::{account, oauth, util};

const HOUR_UNIT: &str = "AUTOMATION_AGENT_HOUR_UNIT";
const RESEARCH_UNIT: &str = "RESEARCH_AGENT_HOUR_UNIT";
const ENTITLEMENT_EVENT: &str = "getAvailableEntitlementUnits";

fn number(value: &Value) -> f64 {
    util::number(
        value
            .get("numMinsAvailable")
            .or(value.get("num_mins_available")),
    )
    .unwrap_or(0.0)
}

fn hours(minutes: f64) -> f64 {
    (minutes / 60.0 * 100.0).round() / 100.0
}

fn label(unit: &str) -> String {
    if unit == RESEARCH_UNIT {
        return "Research hours".to_string();
    }
    if unit == HOUR_UNIT {
        return "Agent hours".to_string();
    }
    let words = unit
        .trim_end_matches("_UNIT")
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            let mut chars = lower.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>();
    if words.is_empty() {
        "Usage".to_string()
    } else {
        words.join(" ")
    }
}

fn plan_name(kind: &str) -> String {
    let words = kind
        .trim()
        .to_ascii_lowercase()
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>();
    let mut name = words.join(" ");
    if name.starts_with("Quick Lite") && name.contains("Free Trial") {
        name = "Quick Lite（免费试用）".to_string();
    }
    name
}

/// qbs-event 响应解包：优先取 eventResponse.getAvailableEntitlementUnitsResponse。
fn unwrap_response(reply: &Value) -> &Value {
    reply
        .pointer("/eventResponse/getAvailableEntitlementUnitsResponse")
        .filter(|value| value.is_object())
        .unwrap_or(reply)
}

/// 把 entitlements + subscriptionMetadata 转成网关用量报告（窗口 + 来源）。
pub fn report(payload: &Value) -> Value {
    let entitlements = payload["entitlements"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut windows = Vec::new();
    let mut sources = Vec::new();
    let mut seen = Vec::new();
    for row in &entitlements {
        let mins_available = number(row);
        let mins_provisioned = util::number(row.get("numMinsProvisioned")).unwrap_or(0.0);
        let key = format!("{mins_provisioned}|{mins_available}");
        // 共用同一额度池的 entitlement 单位只展示一次（与上游 usage.mjs 一致）。
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let unit = row["unitType"].as_str().unwrap_or("");
        let remaining = hours(mins_available);
        let provisioned = hours(mins_provisioned);
        let used = ((provisioned - remaining) * 100.0).round().max(0.0) / 100.0;
        let title = label(unit);
        windows.push(json!({
            "name": title,
            "label": title,
            "view": format!("剩 {remaining} / {provisioned} 小时"),
            "balance": remaining, "used": used, "total": provisioned, "unit": "hours"
        }));
        sources.push(json!({
            "id": unit.to_ascii_lowercase(), "provider": "aws-quick", "label": title,
            "remaining": remaining, "total": provisioned, "used": used,
            "unit": "hours", "unlimited": false
        }));
    }
    let trial = &payload["subscriptionMetadata"]["freeTrialMetadata"];
    let mut credits = Vec::new();
    if trial.is_object() {
        credits.push(json!({
            "id": "free_trial", "label": "免费试用",
            "status": trial["status"].as_str().unwrap_or("unknown"),
            "expiresAt": trial["expiryDate"].as_str().unwrap_or(""),
            "view": format!(
                "试用{}",
                if trial["status"] == "ACTIVE" { "进行中" } else { "已结束" }
            )
        }));
    }
    json!({
        "provider": "aws-quick",
        "unit": "hours",
        "plan": plan_name(payload["subscriptionMetadata"]["subscriptionType"].as_str().unwrap_or("")),
        "windows": windows,
        "credits": credits,
        "quotaSources": sources
    })
}

pub fn query() -> Result<Value> {
    let current = account::prepared()?;
    let session = &current.session;
    if session.tenant_url.is_empty() {
        return Ok(report(&json!({})));
    }
    let body = json!({
        "eventType": ENTITLEMENT_EVENT,
        "eventBody": { ENTITLEMENT_EVENT: { "awsAccountId": session.aws_account_id } }
    });
    let url = format!("{}/integration/quick-work/qbs-event", session.tenant_url);
    let reply = oauth::post_json(&url, &body, Some(session.bearer()))?;
    Ok(report(unwrap_response(&reply)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entitlements_become_windows_and_sources() {
        let report = report(&json!({
            "entitlements": [
                { "unitType": "AUTOMATION_AGENT_HOUR_UNIT", "numMinsAvailable": 5400, "numMinsProvisioned": 7200 },
                { "unitType": "RESEARCH_AGENT_HOUR_UNIT", "numMinsAvailable": 90, "numMinsProvisioned": 300 }
            ],
            "subscriptionMetadata": {
                "subscriptionType": "QUICK_LITE_FREE_TRIAL",
                "freeTrialMetadata": { "status": "ACTIVE", "expiryDate": "2026-12-31" }
            }
        }));
        let windows = report["windows"].as_array().unwrap();
        assert_eq!(windows[0]["balance"], 90.0);
        assert_eq!(windows[0]["used"], 30.0);
        assert_eq!(windows[1]["label"], "Research hours");
        assert_eq!(report["plan"], "Quick Lite（免费试用）");
        assert_eq!(report["credits"][0]["status"], "ACTIVE");
        assert_eq!(report["quotaSources"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn qbs_event_envelope_is_unwrapped_and_deduped() {
        let reply = json!({
            "eventResponse": {
                "getAvailableEntitlementUnitsResponse": {
                    "entitlements": [
                        { "unitType": "AUTOMATION_AGENT_HOUR_UNIT", "numMinsAvailable": 5400, "numMinsProvisioned": 7200 },
                        { "unitType": "SHARED_POOL_UNIT", "numMinsAvailable": 5400, "numMinsProvisioned": 7200 }
                    ],
                    "subscriptionMetadata": { "subscriptionType": "QUICK_PRO" }
                }
            }
        });
        let report = report(unwrap_response(&reply));
        assert_eq!(report["windows"].as_array().unwrap().len(), 1);
        assert_eq!(report["plan"], "Quick Pro");
    }

    #[test]
    fn empty_payload_stays_empty() {
        let report = report(&json!({}));
        assert!(report["windows"].as_array().unwrap().is_empty());
        assert_eq!(report["plan"], "");
    }
}
