//! 静态模型目录：Quick 以 agent_mode 区分四档；没有可拉取的模型列表接口，
//! 因此 models.list 返回静态目录，models.refresh 报告静态目录条目数（ID 为 aws-quick/<mode>，短名也可用）。

use agent2api_wasm_sdk::{json, Result, Value};

use crate::endpoints;

pub fn models() -> Vec<Value> {
    endpoints::models()
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!({
                        "id": format!("aws-quick/{}", row["id"].as_str().unwrap_or("smart")),
                        "name": row["name"],
                        "context_length": row["context_length"],
                        "output_limit": row["output_limit"],
                        "supportsToolCall": true,
                        "supportsReasoningEffort": true
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn list() -> Result<Value> {
    Ok(json!({
        "models": models(),
        "meta": { "remote": false, "refreshed_at": 0 }
    }))
}

pub fn refresh() -> Result<Value> {
    Ok(json!({
        "refreshed": true,
        "count": models().len()
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_every_mode_once() {
        let list = super::list().unwrap();
        let models = list["models"].as_array().unwrap();
        assert_eq!(models.len(), 4);
        assert_eq!(models[0]["id"], "aws-quick/fast");
        assert!(models.iter().all(|model| model["supportsToolCall"] == true));
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn catalog_shapes_match_gateway_protocol() {
        let list: agent2api_provider_protocol::ModelList =
            serde_json::from_value(super::list().unwrap()).unwrap();
        assert_eq!(list.models.len(), 4);
        let outcome: agent2api_provider_protocol::RefreshOutcome =
            serde_json::from_value(super::refresh().unwrap()).unwrap();
        assert!(outcome.refreshed && outcome.count == 4);
    }
}
