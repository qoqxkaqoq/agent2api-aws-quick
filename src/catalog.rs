//! 静态模型目录：Quick 以 agent_mode 区分四档；没有可拉取的模型列表接口，
//! 因此 models.refresh 与 models.list 返回同一份静态目录（ID 为 aws-quick/<mode>，短名也可用）。

use agent2api_wasm_sdk::{json, Result, Value};

use crate::endpoints;

pub fn list() -> Result<Value> {
    let models: Vec<Value> = endpoints::models()
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!({
                        "id": format!("aws-quick/{}", row["id"].as_str().unwrap_or("smart")),
                        "name": row["name"],
                        "supportsToolCall": true,
                        "supportsReasoningEffort": true
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "models": models }))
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
}
