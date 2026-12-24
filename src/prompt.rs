//! OpenAI messages → Quick `user_message`。历史以文本随请求发送，系统指令走 `custom_prompt`
//! （与 magpie 一致：`system_prompt` 只替换简短人设，指令放 custom_prompt 才会被模型读取）。
//! 整个 user_message 帧服务端上限 64 KB：先压缩工具结果，再从最早的消息开始丢弃。

use agent2api_wasm_sdk::{json, Error, Result, Value};

use crate::{endpoints, errors, util};

/// 渲染后的正文预算；其余留给 thread_id、custom_prompt 等 JSON 字段。
pub const FRAME_LIMIT: usize = 60 * 1024;
/// 工具桥接指令的最大字节数（含工具声明 JSON），预留一半以上帧预算给对话正文。
pub const TOOL_INSTRUCTION_LIMIT: usize = 28 * 1024;
const SYSTEM_CAP: usize = 24 * 1024;
const TOOL_RESULT_CAP: usize = 16 * 1024;
const STALE_TOOL_CAP: usize = 2 * 1024;
const MAX_MESSAGES: usize = 400;
const TRUNCATED: &str = "\n…[truncated]";

pub struct Request {
    pub model: String,
    pub mode: &'static str,
    pub effort: Option<&'static str>,
    pub include_usage: bool,
    pub messages: Vec<Value>,
}

fn invalid(message: &str) -> Error {
    errors::invalid(message)
}

pub fn prepare(body: &Value) -> Result<Request> {
    let model = body["model"]
        .as_str()
        .filter(|model| !model.is_empty() && model.len() <= 160)
        .ok_or_else(|| invalid("请提供模型 ID。"))?;
    if body.get("stream").is_some_and(|value| !value.is_boolean()) {
        return Err(invalid("stream 应为布尔值。"));
    }
    if body["response_format"]["type"].is_string() && body["response_format"]["type"] != "text"
        || body.get("n").is_some_and(|value| value.as_u64() != Some(1))
        || body
            .get("logprobs")
            .is_some_and(|value| value.as_bool() == Some(true))
    {
        return Err(invalid(
            "Amazon Quick 只支持单路文本与 function 工具，不支持 JSON 模式、logprobs 或多路输出。",
        ));
    }
    let stream_options = &body["stream_options"];
    if stream_options.is_object()
        && (stream_options
            .as_object()
            .is_some_and(|fields| fields.keys().any(|key| key != "include_usage"))
            || stream_options
                .get("include_usage")
                .is_some_and(|value| !value.is_boolean()))
    {
        return Err(invalid("stream_options 仅支持 include_usage 布尔值。"));
    }
    let raw = body["messages"]
        .as_array()
        .filter(|messages| !messages.is_empty() && messages.len() <= MAX_MESSAGES)
        .ok_or_else(|| invalid("请提供 1–400 条消息。"))?;
    let mut messages = Vec::with_capacity(raw.len());
    for message in raw {
        if !message.is_object()
            || !message["content"].is_null()
                && !message["content"].is_string()
                && !message["content"].is_array()
        {
            return Err(invalid("消息格式无效：content 必须是字符串或内容数组。"));
        }
        messages.push(message.clone());
    }
    let effort = body["reasoning_effort"]
        .as_str()
        .or_else(|| body["thinking_effort"].as_str())
        .and_then(|effort| endpoints::effort_for(Some(effort)));
    Ok(Request {
        model: model.to_string(),
        mode: endpoints::mode_for(model),
        effort,
        include_usage: stream_options["include_usage"] == true,
        messages,
    })
}

fn role(message: &Value) -> String {
    match message["role"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "assistant" | "ai" | "bot" | "model" => "assistant",
        "user" | "human" | "input" => "user",
        "tool" | "function" | "tool_result" | "observation" | "tool_output" => "tool",
        "system" | "developer" => "system",
        other => other,
    }
    .to_string()
}

/// 一段内容的文本：字符串，或 text/input_text/output_text 片段拼接；图片与文件只留占位。
pub fn content_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| {
            Some(match part["type"].as_str()? {
                "text" | "input_text" | "output_text" => {
                    part["text"].as_str().unwrap_or("").to_string()
                }
                "image_url" | "input_image" | "image" => "[image]".to_string(),
                "file" | "input_file" => "[file omitted]".to_string(),
                "tool_result" => content_text(&part["content"]),
                "tool_use" => {
                    let args = match &part["input"] {
                        Value::String(text) => text.clone(),
                        input => input.to_string(),
                    };
                    format!(
                        "[called tool {}({args})]",
                        part["name"].as_str().unwrap_or("tool")
                    )
                }
                _ => return None,
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_calls_text(message: &Value) -> String {
    message["tool_calls"]
        .as_array()
        .map(|calls| {
            calls
                .iter()
                .map(|call| {
                    let args = match &call["function"]["arguments"] {
                        Value::String(text) => text.clone(),
                        args => args.to_string(),
                    };
                    format!(
                        "[called tool {}({args})]",
                        call["function"]["name"].as_str().unwrap_or("tool")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

pub fn system_text(messages: &[Value]) -> String {
    messages
        .iter()
        .filter(|message| matches!(message["role"].as_str(), Some("system" | "developer")))
        .map(|message| content_text(&message["content"]))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

struct Block {
    body: String,
}

/// 把消息列表渲染成一段文本；返回 (正文, 是否裁剪)。
pub fn render(messages: &[Value], instruction: Option<&str>) -> (String, bool) {
    let mut blocks: Vec<Block> = Vec::new();
    let instruction = instruction.map(str::trim).filter(|text| !text.is_empty());
    let instruction_bytes = instruction.map(|text| text.len() + 2).unwrap_or(0);
    let budget = FRAME_LIMIT.saturating_sub(instruction_bytes);
    let mut truncated = false;
    let last = messages.len().saturating_sub(1);
    let mut last_assistant = None;
    for (index, message) in messages.iter().enumerate() {
        if role(message) == "assistant" {
            last_assistant = Some(index);
        }
    }
    for (index, message) in messages.iter().enumerate() {
        let text = content_text(&message["content"]);
        match role(message).as_str() {
            "system" => {}
            "tool" => {
                let stale = last_assistant.is_some_and(|assistant| index < assistant);
                let cap = if stale {
                    STALE_TOOL_CAP
                } else {
                    TOOL_RESULT_CAP
                };
                let name = message["name"].as_str().unwrap_or("");
                let id = message["tool_call_id"].as_str().unwrap_or("");
                let head = format!(
                    "[tool_result {}]",
                    [name, id]
                        .iter()
                        .filter(|part| !part.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                let body = if text.len() > cap {
                    truncated = true;
                    util::cap_middle(&text, cap, "\n…[result middle omitted — re-run the tool with a narrower range if needed]…\n")
                } else {
                    text
                };
                blocks.push(Block {
                    body: format!("{head}\n{body}"),
                });
            }
            "assistant" => {
                let calls = tool_calls_text(message);
                let joined = [text, calls]
                    .iter()
                    .filter(|part| !part.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                blocks.push(Block {
                    body: format!("assistant: {joined}"),
                });
            }
            _ => {
                let body = if index == last {
                    if text.trim().is_empty() {
                        "(empty)".to_string()
                    } else {
                        text
                    }
                } else {
                    format!("user: {text}")
                };
                blocks.push(Block { body });
            }
        }
    }
    let mut kept = blocks.len();
    while kept > 1 {
        let dropped = blocks.len() - kept;
        let note_bytes = if dropped > 0 { 64 } else { 0 };
        if total(&blocks[blocks.len() - kept..]) + note_bytes <= budget {
            break;
        }
        kept -= 1;
        truncated = true;
    }
    let dropped = blocks.len() - kept;
    let mut parts = Vec::new();
    if let Some(instruction) = instruction {
        parts.push(instruction.to_string());
    }
    if dropped > 0 {
        parts.push(format!(
            "[conversation so far — {dropped} earlier message(s) omitted]"
        ));
    }
    parts.extend(blocks[dropped..].iter().map(|block| block.body.clone()));
    let mut text = parts.join("\n\n");
    if text.is_empty() {
        text.push_str("(empty)");
    }
    if text.len() > FRAME_LIMIT {
        truncated = true;
        text = util::cap_middle(&text, FRAME_LIMIT, TRUNCATED);
    }
    (text, truncated)
}

/// 系统指令放进 custom_prompt；超出预算时从尾部裁剪并提示模型。
pub fn custom_prompt(system: &str, text: &str) -> String {
    if system.trim().is_empty() {
        return String::new();
    }
    let room = FRAME_LIMIT.saturating_sub(text.len() + 512).min(SYSTEM_CAP);
    util::cap_bytes(system, room, TRUNCATED)
}

/// 组装带工具桥接指令的 custom_prompt：工具规则在前优先保留，用户 system 指令接在后，
/// 总预算随正文占用收缩，保证 text + custom_prompt 不超出单帧上限。
pub fn tool_custom_prompt(instruction: &str, system: &str, text: &str) -> String {
    let room = FRAME_LIMIT.saturating_sub(text.len() + 1024);
    let mut out = util::cap_bytes(instruction, room, TRUNCATED);
    if !system.trim().is_empty() && out.len() < room {
        let tail = format!(
            "\n\nUser's personal preferences and instructions:\n{}",
            system.trim()
        );
        let tail_room = room - out.len();
        out.push_str(&util::cap_bytes(&tail, tail_room, TRUNCATED));
    }
    out
}

/// 组装 user_message 载荷（不含 thread_id / message_id）。
pub fn payload(request: &Request, text: &str, custom_prompt: &str, tools_active: bool) -> Value {
    let mut payload = json!({
        "text": text,
        "user_timezone": "UTC",
        "user_locale": "en-US",
        "agent_mode": request.mode
    });
    if !custom_prompt.is_empty() {
        payload["system_prompt"] =
            json!("Follow the application instructions supplied for this turn.");
        payload["custom_prompt"] = json!(custom_prompt);
    }
    if let Some(effort) = request.effort {
        payload["thinking_effort"] = json!(effort);
    }
    if tools_active {
        // 客户端自带工具时关闭 Quick 内置搜索，减少模型先自行搜索而不按约定返回工具调用。
        payload["web_search_enabled"] = json!(false);
    }
    payload
}

fn total(blocks: &[Block]) -> usize {
    blocks.iter().map(|block| block.body.len() + 2).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_history_tool_results_and_last_user_turn() {
        let messages = vec![
            json!({ "role": "system", "content": "be brief" }),
            json!({ "role": "user", "content": "hi" }),
            json!({ "role": "assistant", "content": "hello", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "Read", "arguments": "{\"p\":1}" } }] }),
            json!({ "role": "tool", "tool_call_id": "c1", "name": "Read", "content": [{ "type": "text", "text": "file body" }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "thanks" }, { "type": "image_url", "image_url": { "url": "x" } }] }),
        ];
        let (text, truncated) = render(&messages, None);
        assert!(!truncated);
        assert!(text.contains("user: hi"));
        assert!(text.contains("assistant: hello\n[called tool Read({\"p\":1})]"));
        assert!(text.contains("[tool_result Read c1]\nfile body"));
        assert!(text.ends_with("thanks\n[image]"));
        assert_eq!(system_text(&messages), "be brief");
    }

    #[test]
    fn oversized_history_drops_oldest_and_shrinks_tools() {
        let mut messages = vec![json!({ "role": "user", "content": "first" })];
        for _ in 0..40 {
            messages.push(json!({ "role": "user", "content": "x".repeat(4 * 1024) }));
        }
        messages.push(json!({ "role": "user", "content": "final question" }));
        let (text, truncated) = render(&messages, None);
        assert!(truncated);
        assert!(text.len() <= FRAME_LIMIT);
        assert!(text.contains("earlier message(s) omitted"));
        assert!(text.ends_with("final question"));
        let big_tool = vec![
            json!({ "role": "user", "content": "read" }),
            json!({ "role": "tool", "name": "Read", "tool_call_id": "c", "content": "y".repeat(40 * 1024) }),
            json!({ "role": "user", "content": "summarize" }),
        ];
        let (text, truncated) = render(&big_tool, None);
        assert!(truncated);
        assert!(text.contains("middle omitted"));
        assert!(text.len() < 20 * 1024);
    }

    #[test]
    fn payload_and_custom_prompt_follow_frame_budget() {
        let request = prepare(&json!({ "model": "fast", "reasoning_effort": "high", "messages": [{ "role": "user", "content": "q" }] })).unwrap();
        assert_eq!(request.mode, "fast");
        assert_eq!(request.effort, Some("high"));
        let prompt = custom_prompt(&"s".repeat(50 * 1024), "abc");
        assert!(prompt.len() <= SYSTEM_CAP + 16);
        assert!(prompt.ends_with(TRUNCATED));
        let value = payload(&request, "abc", &prompt, true);
        assert_eq!(value["agent_mode"], "fast");
        assert_eq!(value["thinking_effort"], "high");
        assert_eq!(value["web_search_enabled"], false);
        assert_eq!(value["custom_prompt"], prompt);
        let bare = payload(&request, "abc", "", false);
        assert!(bare.get("custom_prompt").is_none());
        assert!(bare.get("web_search_enabled").is_none());
    }

    #[test]
    fn rejects_unsupported_request_shapes() {
        assert!(prepare(&json!({ "messages": [{ "role": "user", "content": "x" }] })).is_err());
        assert!(prepare(&json!({ "model": "m", "messages": [] })).is_err());
        assert!(prepare(
            &json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "n": 2 })
        )
        .is_err());
        assert!(prepare(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "response_format": { "type": "json_object" } })).is_err());
        assert!(
            prepare(&json!({ "model": "m", "messages": [{ "role": "user", "content": 5 }] }))
                .is_err()
        );
        assert!(prepare(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "stream": "yes" })).is_err());
    }
}
