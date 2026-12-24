//! 对话转发：建立 Quick 双向 WebSocket，发送 user_message，把 AWS event-stream 事件翻译成
//! OpenAI chat.completion.chunk。首个有效增量前缓冲；Quick 自身的工具活动以推理行呈现。

use agent2api_wasm_sdk::{self as sdk, json, websocket::WebSocket, Error, Result, Value};
use base64::Engine as _;

use crate::{
    account::{self, Current},
    endpoints, errors,
    eventstream::{self, Frame},
    prompt,
    tools::ToolBridge,
    util,
};

/// 单回合上限；Quick 一轮输出约 64k token / 10 分钟，留出余量。
const TURN_LIMIT_MS: i64 = 15 * 60 * 1000;
/// 没有任何实际进展（文本 / 思考 / 工具事件）的最长等待。
const IDLE_LIMIT_MS: i64 = 5 * 60 * 1000;
/// 握手等待 session_established 的上限。
const HANDSHAKE_LIMIT_MS: i64 = 10 * 1000;
/// 响应头最迟在这个时间发出（Quick 可能先静默运行自己的工具）。
const HEADER_WAIT_MS: i64 = 10 * 1000;
/// 与桌面端一致的保活间隔。
const PING_INTERVAL_MS: i64 = 25 * 1000;
const MAX_OUTPUT: usize = 16 * 1024 * 1024;
/// 伪 200 用量上限句子：整条回复只有它时才视为额度耗尽。
const USAGE_LIMIT_SENTENCES: [&str; 2] = [
    "you've reached your usage limit. check your profile for details.",
    "you have reached your usage limit. check your profile for details.",
];
const PROBE_LIMIT: usize = 160;

fn quota_error() -> Error {
    errors::quota(
        "Amazon Quick 账号用量已达上限（usage limit），请等待额度重置或更换账号",
        None,
    )
}

fn normalize_sentence(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn is_usage_limit(text: &str) -> bool {
    let normalized = normalize_sentence(text);
    let without_period = normalized.trim_end_matches('.');
    USAGE_LIMIT_SENTENCES.iter().any(|sentence| {
        *sentence == normalized.as_str() || sentence.trim_end_matches('.') == without_period
    })
}

fn usage_limit_prefix(text: &str) -> bool {
    let normalized = normalize_sentence(text);
    !normalized.is_empty()
        && USAGE_LIMIT_SENTENCES
            .iter()
            .any(|sentence| sentence.starts_with(&normalized))
}

/// event-stream 异常帧映射：额度 / 限流按 429、鉴权按 401 便于网关续期或切号，其余按流式上游错误。
fn failure_error(code: &str, text: &str) -> Error {
    let lower = format!("{code} {text}").to_ascii_lowercase();
    if lower.contains("limitexceeded")
        || lower.contains("quota")
        || lower.contains("throttl")
        || lower.contains("usage limit")
    {
        let message = format!(
            "Amazon Quick 用量受限 {code}：{}",
            util::cap_bytes(text, 300, "…")
        );
        return errors::quota(&message, None);
    }
    if lower.contains("auth")
        || lower.contains("token")
        || lower.contains("expired")
        || lower.contains("credential")
    {
        let message = format!(
            "Amazon Quick 登录态被上游拒绝 {code}：{}",
            util::cap_bytes(text, 300, "…")
        );
        return errors::login_expired(&message);
    }
    let message = format!(
        "Amazon Quick 返回错误帧 {code}：{}",
        util::cap_bytes(text, 300, "…")
    );
    errors::stream_error(&message)
}

/// turn_usage → OpenAI usage；Quick 把非缓存输入、缓存读写分开上报。
pub fn usage_from(payload: &Value) -> Option<Value> {
    let input = util::number(payload.get("input_tokens")).unwrap_or(0.0) as i64;
    let cached = util::number(payload.get("cache_read_tokens"))
        .or_else(|| util::number(payload.get("cached_input_tokens")))
        .unwrap_or(0.0) as i64;
    let written = util::number(payload.get("cache_write_tokens")).unwrap_or(0.0) as i64;
    let completion = util::number(payload.get("output_tokens")).unwrap_or(0.0) as i64;
    let prompt = input + cached + written;
    if prompt == 0 && completion == 0 {
        return None;
    }
    let total = util::number(payload.get("total_tokens"))
        .map(|value| value as i64)
        .unwrap_or(prompt + completion);
    let mut usage =
        json!({ "prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": total });
    if cached > 0 {
        usage["prompt_tokens_details"] = json!({ "cached_tokens": cached });
    }
    Some(usage)
}

fn add_usage(total: &mut Option<Value>, usage: Value) {
    let Some(current) = total else {
        *total = Some(usage);
        return;
    };
    for key in ["prompt_tokens", "completion_tokens", "total_tokens"] {
        current[key] = json!(current[key].as_i64().unwrap_or(0) + usage[key].as_i64().unwrap_or(0));
    }
    let cached = usage["prompt_tokens_details"]["cached_tokens"]
        .as_i64()
        .unwrap_or(0);
    if cached > 0 {
        let prior = current["prompt_tokens_details"]["cached_tokens"]
            .as_i64()
            .unwrap_or(0);
        current["prompt_tokens_details"] = json!({ "cached_tokens": prior + cached });
    }
}

pub fn chunk(id: &str, created: i64, model: &str, delta: Value, finish: Option<&str>) -> Value {
    json!({
        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
    })
}

fn usage_chunk(id: &str, created: i64, model: &str, usage: &Value) -> Value {
    json!({ "id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": [], "usage": usage })
}

/// 向网关写出 SSE：响应头只在首个有效增量或等待超时后发出，避免上游早期错误留下半截响应。
struct Output {
    id: String,
    created: i64,
    model: String,
    started: bool,
    role_sent: bool,
    pending: Vec<Value>,
}

impl Output {
    fn new(model: &str) -> Result<Self> {
        Ok(Self {
            id: format!("chatcmpl-{}", util::uuid()?),
            created: util::now_sec()?,
            model: model.to_string(),
            started: false,
            role_sent: false,
            pending: Vec::new(),
        })
    }

    /// 发出响应头并补发缓冲事件；也用于等待超时后先给网关一个 200。
    fn head(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        sdk::stream_head(200)?;
        self.started = true;
        for pending in self.pending.drain(..) {
            sdk::stream_event(&pending)?;
        }
        Ok(())
    }

    fn push(&mut self, delta: Value, finish: Option<&str>) -> Result<()> {
        let mut delta = delta;
        if finish.is_none() && !self.role_sent {
            delta["role"] = json!("assistant");
            self.role_sent = true;
        }
        let event = chunk(&self.id, self.created, &self.model, delta, finish);
        if !self.started {
            self.pending.push(event);
            if self.pending.len() > 256 {
                return Err(errors::upstream(
                    "Amazon Quick 仅返回控制帧，没有有效内容。",
                ));
            }
            return Ok(());
        }
        sdk::stream_event(&event)
    }

    fn flush(&mut self) -> Result<()> {
        self.head()
    }

    fn finish(&mut self, reason: &str) -> Result<()> {
        self.flush()?;
        sdk::stream_event(&chunk(
            &self.id,
            self.created,
            &self.model,
            json!({}),
            Some(reason),
        ))
    }

    fn usage(&mut self, usage: &Value) -> Result<()> {
        if !self.started {
            // 用量在 finish 之后发送，此时 head 已经发出；兜底仍确保先出头。
            self.head()?;
        }
        sdk::stream_event(&usage_chunk(&self.id, self.created, &self.model, usage))
    }

    fn fail(&self, error: &Error) {
        if self.started {
            let _ = sdk::stream_event(&errors::event(error));
        }
    }
}

/// 一条已建立并完成 session_connect 握手的 Quick 长连接。
struct Socket {
    ws: WebSocket,
    decoder: eventstream::Decoder,
    queue: Vec<Value>,
    last_ping_ms: i64,
    started_ms: i64,
}

impl Socket {
    fn connect(session: &crate::credentials::Session) -> Result<Self> {
        let host = &session.ws_host;
        if !endpoints::data_plane_host(host) {
            return Err(
                Error::http(409, "账号缺少有效的 Amazon Quick 数据面主机，请重新登录")
                    .with_code("account_changed"),
            );
        }
        let mut url = url::Url::parse(&format!("wss://{host}{}", endpoints::WS_PATH))
            .map_err(|_| errors::upstream("Amazon Quick WebSocket 地址无效"))?;
        url.query_pairs_mut()
            .append_pair("surfaceType", endpoints::SURFACE)
            .append_pair("token", session.bearer())
            .append_pair("workingSessionId", &util::uuid()?)
            .append_pair("channel", endpoints::CHANNEL);
        if !session.device_id.is_empty() {
            url.query_pairs_mut()
                .append_pair("outpostId", &session.device_id);
        }
        let ws = WebSocket::open(url.as_str(), json!({}), &[])?;
        let now = util::now()?;
        let mut socket = Self {
            ws,
            decoder: eventstream::Decoder::default(),
            queue: Vec::new(),
            last_ping_ms: now,
            started_ms: now,
        };
        socket.send(&json!({
            "type": "session_connect",
            "payload": {
                "actor_id": session.actor_arn, "surfaceType": endpoints::SURFACE,
                "outpostId": session.device_id, "appVersion": endpoints::APP_VERSION
            }
        }))?;
        // 服务端先回 session_established / connected；之前发送的 user_message 可能被丢弃。
        loop {
            let now_ms = util::now()?;
            if now_ms - socket.started_ms > HANDSHAKE_LIMIT_MS {
                return Err(errors::upstream("Amazon Quick 会话握手超时"));
            }
            match socket.next_event(now_ms + HANDSHAKE_LIMIT_MS)? {
                Some(event)
                    if matches!(
                        event["type"].as_str(),
                        Some("session_established" | "connected")
                    ) =>
                {
                    return Ok(socket);
                }
                Some(event) if event["type"] == "error" => {
                    let message = event["message"]
                        .as_str()
                        .or_else(|| event["code"].as_str())
                        .unwrap_or("error");
                    let code = event["code"].as_str().unwrap_or("").to_string();
                    return Err(failure_error(&code, message));
                }
                Some(_) | None => {}
            }
        }
    }

    fn send(&mut self, inner: &Value) -> Result<()> {
        self.ws.send_bytes(&eventstream::wrap(inner))
    }

    /// 读取下一个内层事件；None 表示本次等待窗口内没有事件（已处理保活）。
    fn next_event(&mut self, deadline_ms: i64) -> Result<Option<Value>> {
        loop {
            if let Some(event) = self.queue.first().cloned() {
                self.queue.remove(0);
                return Ok(Some(event));
            }
            let now_ms = util::now()?;
            if now_ms >= deadline_ms {
                return Ok(None);
            }
            if now_ms - self.last_ping_ms >= PING_INTERVAL_MS {
                self.send(&json!({ "type": "ping", "payload": { "timestamp": now_ms } }))?;
                self.last_ping_ms = now_ms;
            }
            let frame = self.ws.read()?;
            match frame["type"].as_str() {
                Some("binary") => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(frame["data"].as_str().unwrap_or(""))
                        .map_err(|_| errors::stream_error("Amazon Quick 下行帧编码无效"))?;
                    for message in self.decoder.push(&bytes)? {
                        match eventstream::classify(&message) {
                            Some(Frame::Event(event)) => self.queue.push(event),
                            Some(Frame::Failure(code, text)) => {
                                return Err(failure_error(&code, &text));
                            }
                            None => {}
                        }
                    }
                }
                Some("close") => {
                    return Err(Error::http(
                        502,
                        format!("Amazon Quick 连接已关闭（{}）", frame["code"]),
                    )
                    .with_code(errors::UPSTREAM_STREAM));
                }
                Some("error") => return Err(errors::stream_error("Amazon Quick 连接读写失败")),
                // "pending"：宿主 20 秒内没有帧；"text" 不属于该协议，忽略。
                _ => {}
            }
        }
    }
}

/// 回合结束时处理仍被扣住的文本：恰好是用量上限句子则按 429 处理，否则作为正文放出。
fn settle_probe(
    probe: &mut String,
    tools_active: bool,
    output: &mut Output,
    text: &mut String,
) -> Result<()> {
    if probe.is_empty() {
        return Ok(());
    }
    if is_usage_limit(probe) {
        return Err(quota_error());
    }
    let held = std::mem::take(probe);
    emit_text(&held, tools_active, output, text)
}

#[allow(clippy::too_many_arguments)]
fn handle_event(
    event: &Value,
    tools_active: bool,
    output: &mut Output,
    text: &mut String,
    probe: &mut String,
    usage: &mut Option<Value>,
    progress: &mut bool,
    client_tools: &[String],
) -> Result<bool> {
    let kind = event["type"].as_str().unwrap_or("");
    let payload = &event["payload"];
    match kind {
        "text_delta" => {
            let Some(delta) = payload["delta"].as_str().filter(|delta| !delta.is_empty()) else {
                return Ok(false);
            };
            *progress = true;
            // 伪 200 探测：整条回复可能是固定的用量上限句子，先扣住与之前缀一致的开头。
            let candidate = format!("{probe}{delta}");
            if candidate.len() <= PROBE_LIMIT && usage_limit_prefix(&candidate) {
                *probe = candidate;
                return Ok(false);
            }
            let held = std::mem::take(probe);
            emit_text(&format!("{held}{delta}"), tools_active, output, text)?;
            Ok(false)
        }
        "thinking_delta" => {
            if let Some(delta) = payload["delta"].as_str().filter(|delta| !delta.is_empty()) {
                *progress = true;
                if !tools_active {
                    output.push(json!({ "reasoning_content": delta }), None)?;
                }
            }
            Ok(false)
        }
        "tool_start" => {
            let name = payload["tool_name"].as_str().unwrap_or("");
            if !name.is_empty()
                && !client_tools
                    .iter()
                    .any(|tool| tool.eq_ignore_ascii_case(name))
            {
                *progress = true;
                if !tools_active {
                    output.push(
                        json!({ "reasoning_content": format!("\n[Quick: {name}]\n") }),
                        None,
                    )?;
                }
            }
            Ok(false)
        }
        "turn_usage" => {
            if let Some(value) = usage_from(payload) {
                add_usage(usage, value);
            }
            Ok(false)
        }
        "message_complete" => {
            if payload["continuation_expected"] == true {
                return Ok(false);
            }
            if let Some(full) = payload["text"].as_str().filter(|full| !full.is_empty()) {
                if is_usage_limit(full) {
                    return Err(quota_error());
                }
                // message_complete 携带完整正文时，以它为准确认未发出的剩余部分，避免扣住的前缀丢字或重复。
                if full.starts_with(text.as_str()) {
                    let remainder = &full[text.len()..];
                    if !probe.is_empty() && !remainder.starts_with(probe.as_str()) {
                        let held = std::mem::take(probe);
                        emit_text(&held, tools_active, output, text)?;
                    }
                    probe.clear();
                    if !remainder.is_empty() {
                        *progress = true;
                        emit_text(&full[text.len()..], tools_active, output, text)?;
                    }
                } else if text.is_empty() && probe.is_empty() {
                    *progress = true;
                    emit_text(full, tools_active, output, text)?;
                }
            }
            Ok(true)
        }
        "stream_ended" => Ok(true),
        "turn_aborted" => Err(errors::stream_error(
            "Amazon Quick 中止了本轮生成（turn_aborted）",
        )),
        "error" | "guardrail_blocked" | "stream_truncated" => {
            let quota = [
                "error_type",
                "errorType",
                "failure_type",
                "failureType",
                "code",
                "reason",
                "error",
                "type",
            ]
            .iter()
            .any(|key| payload[*key].as_str() == Some("usage_limit"));
            if quota {
                return Err(quota_error());
            }
            let message = ["message", "error", "reason"]
                .iter()
                .filter_map(|key| payload[*key].as_str())
                .find(|value| !value.is_empty())
                .unwrap_or(kind);
            Err(errors::stream_error(&format!(
                "Amazon Quick 生成失败：{}",
                util::cap_bytes(message, 300, "…")
            )))
        }
        _ => Ok(false),
    }
}

fn emit_text(
    delta: &str,
    tools_active: bool,
    output: &mut Output,
    text: &mut String,
) -> Result<()> {
    if text.len() + delta.len() > MAX_OUTPUT {
        return Err(errors::upstream("输出超过网关大小限制。"));
    }
    text.push_str(delta);
    if !tools_active {
        output.push(json!({ "content": delta }), None)?;
    }
    Ok(())
}

fn run(body: &Value, wire_model: Option<String>) -> Result<Value> {
    let request = prompt::prepare(body)?;
    // prepared() 在需要刷新时会自行获取账号锁；此处不能再外层持锁（宿主禁止同次调用嵌套加锁），
    // 也不宜在整个长连接回合持有账号锁阻塞并发请求。
    let current: Current = account::prepared()?;
    let bridge = ToolBridge::new(body)?;
    let client_tools: Vec<String> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| tool["type"].as_str() == Some("function"))
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect();
    let system = prompt::system_text(&request.messages);
    // 工具格式约定必须走 custom_prompt 指令通道（上游实测放 user 正文会被模型当成注入拒绝），
    // 正文 text 只渲染对话本身。
    let (text, _) = prompt::render(&request.messages, None);
    let custom_prompt = if bridge.active() {
        let instruction = bridge.instruction();
        if instruction.len() > prompt::TOOL_INSTRUCTION_LIMIT {
            return Err(errors::unsupported(
                "工具定义总大小超出 Amazon Quick 单帧上限，请减少工具数量或精简参数描述",
            ));
        }
        prompt::tool_custom_prompt(&instruction, &system, &text)
    } else {
        prompt::custom_prompt(&system, &text)
    };
    let mut payload = prompt::payload(&request, &text, &custom_prompt, bridge.active());
    let thread_id = util::uuid()?;
    payload["thread_id"] = json!(thread_id);
    payload["message_id"] = json!(util::uuid()?);
    let model = wire_model
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| request.model.clone());
    let mut output = Output::new(&model)?;
    let result = turn(
        &current,
        bridge.active(),
        &bridge,
        &client_tools,
        &thread_id,
        &payload,
        &mut output,
        request.include_usage,
    );
    match result {
        Ok(()) => Ok(Value::Null),
        Err(error) => {
            let error = errors::redact(&error, &current.session.secrets());
            output.fail(&error);
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn turn(
    current: &Current,
    tools_active: bool,
    bridge: &ToolBridge,
    client_tools: &[String],
    thread_id: &str,
    payload: &Value,
    output: &mut Output,
    include_usage: bool,
) -> Result<()> {
    let mut socket = Socket::connect(&current.session)?;
    socket.send(&json!({ "type": "user_message", "payload": payload }))?;
    let started_ms = util::now()?;
    let mut last_progress_ms = started_ms;
    let mut text = String::new();
    let mut probe = String::new();
    let mut usage = None;
    let mut finished = false;
    while !finished {
        account::unchanged(&current.record)?;
        let now_ms = util::now()?;
        if now_ms - started_ms > TURN_LIMIT_MS {
            let _ = socket
                .send(&json!({ "type": "stop_generation", "payload": { "thread_id": thread_id } }));
            return Err(errors::stream_error("Amazon Quick 本轮生成超过时间上限"));
        }
        if now_ms - last_progress_ms > IDLE_LIMIT_MS {
            let _ = socket
                .send(&json!({ "type": "stop_generation", "payload": { "thread_id": thread_id } }));
            return Err(
                Error::http(504, "Amazon Quick 在限定时间内没有进展，已停止本轮生成")
                    .with_code("upstream_timeout"),
            );
        }
        let idle_deadline = (last_progress_ms + IDLE_LIMIT_MS).min(started_ms + TURN_LIMIT_MS);
        if !output.started && now_ms - started_ms >= HEADER_WAIT_MS {
            output.head()?;
        }
        let Some(event) = socket.next_event(idle_deadline)? else {
            continue;
        };
        let mut progress = false;
        finished = handle_event(
            &event,
            tools_active,
            output,
            &mut text,
            &mut probe,
            &mut usage,
            &mut progress,
            client_tools,
        )?;
        if progress {
            last_progress_ms = util::now()?;
        }
    }
    settle_probe(&mut probe, tools_active, output, &mut text)?;
    if tools_active {
        if text.trim().is_empty() {
            return Err(Error::http(502, "Amazon Quick 未返回文本或工具调用。")
                .with_code("upstream_empty_response"));
        }
        let mut message = bridge.message(&text)?;
        if let Some(calls) = message["tool_calls"].as_array_mut() {
            for (index, call) in calls.iter_mut().enumerate() {
                call["index"] = json!(index);
            }
        }
        let finish_reason = if message["tool_calls"].is_array() {
            "tool_calls"
        } else {
            "stop"
        };
        output.push(message, None)?;
        output.finish(finish_reason)?;
    } else {
        if text.is_empty() {
            return Err(Error::http(502, "Amazon Quick 未返回文本或工具调用。")
                .with_code("upstream_empty_response"));
        }
        output.finish("stop")?;
    }
    if include_usage {
        if let Some(usage) = usage {
            output.usage(&usage)?;
        }
    }
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(())
}

pub fn forward(mut params: Value) -> Result<Value> {
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    let wire_model = params["wire_model"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    drop(params);
    if !body.is_object() {
        return Err(errors::invalid("请提交 JSON 对象。"));
    }
    run(&body, wire_model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_output() -> Output {
        Output {
            id: "chatcmpl-test".into(),
            created: 1_700_000_000,
            model: "fast".into(),
            started: false,
            role_sent: false,
            pending: Vec::new(),
        }
    }

    #[test]
    fn usage_limit_sentence_is_detected_exactly() {
        assert!(is_usage_limit(
            "You've reached your usage limit. Check your profile for details."
        ));
        assert!(is_usage_limit(
            "you have reached  your usage limit. check your profile for details.  "
        ));
        assert!(!is_usage_limit(
            "You've reached your usage limit. Check your profile for details. Quote: done"
        ));
        assert!(!is_usage_limit("hello"));
        assert!(usage_limit_prefix("You've reached your us"));
        assert!(!usage_limit_prefix("Once you've reached"));
    }

    #[test]
    fn usage_sums_across_steps() {
        let first =
            usage_from(&json!({ "input_tokens": 10, "cache_read_tokens": 5, "output_tokens": 3 }))
                .unwrap();
        assert_eq!(first["prompt_tokens"], 15);
        assert_eq!(first["prompt_tokens_details"]["cached_tokens"], 5);
        let mut total = None;
        add_usage(&mut total, first);
        add_usage(
            &mut total,
            usage_from(&json!({ "input_tokens": 1, "output_tokens": 2, "total_tokens": 3 }))
                .unwrap(),
        );
        assert_eq!(total.as_ref().unwrap()["prompt_tokens"], 16);
        assert_eq!(total.as_ref().unwrap()["completion_tokens"], 5);
        assert!(usage_from(&json!({ "model": "fast" })).is_none());
    }

    #[test]
    fn text_events_stream_or_buffer_depending_on_tools() {
        let mut output = test_output();
        let mut text = String::new();
        let mut probe = String::new();
        let mut usage = None;
        let mut progress = false;
        let done = handle_event(
            &json!({ "type": "text_delta", "payload": { "delta": "hi" } }),
            false,
            &mut output,
            &mut text,
            &mut probe,
            &mut usage,
            &mut progress,
            &[],
        )
        .unwrap();
        assert!(!done && progress);
        assert_eq!(text, "hi");
        assert_eq!(output.pending.len(), 1);
        assert_eq!(output.pending[0]["choices"][0]["delta"]["content"], "hi");
        let done = handle_event(
            &json!({ "type": "message_complete", "payload": { "continuation_expected": true } }),
            false,
            &mut output,
            &mut text,
            &mut probe,
            &mut usage,
            &mut progress,
            &[],
        )
        .unwrap();
        assert!(!done);
        let done = handle_event(
            &json!({ "type": "message_complete", "payload": { "text": "hi" } }),
            false,
            &mut output,
            &mut text,
            &mut probe,
            &mut usage,
            &mut progress,
            &[],
        )
        .unwrap();
        assert!(done);

        // 工具桥接开启时不直接下发正文，而是累积到 text 等回合末解析 tool_calls。
        let mut buffered = test_output();
        let mut collected = String::new();
        handle_event(
            &json!({ "type": "text_delta", "payload": { "delta": "{\"name\":\"Read\"}" } }),
            true,
            &mut buffered,
            &mut collected,
            &mut String::new(),
            &mut None,
            &mut false,
            &[],
        )
        .unwrap();
        assert_eq!(collected, "{\"name\":\"Read\"}");
        assert!(buffered.pending.is_empty());
    }

    #[test]
    fn quota_probe_holds_prefix_then_flushes() {
        // 半截前缀先扣住；回合结束时若仍不是完整上限句子则作为正文放出。
        let mut output = test_output();
        let mut text = String::new();
        let mut probe = String::new();
        let mut usage = None;
        let mut progress = false;
        handle_event(&json!({ "type": "text_delta", "payload": { "delta": "You've reached your usage limit." } }), false, &mut output, &mut text, &mut probe, &mut usage, &mut progress, &[]).unwrap();
        assert!(probe.contains("usage limit") && text.is_empty());
        settle_probe(&mut probe, false, &mut output, &mut text).unwrap();
        assert_eq!(text, "You've reached your usage limit.");
        assert!(probe.is_empty());

        // 完整上限句子在回合结束时按 429 处理，不作为正文下发。
        let mut output2 = test_output();
        let mut text2 = String::new();
        let mut probe2 = String::new();
        for part in [
            "You've reached your usage limit. Check your profile",
            " for details.",
        ] {
            handle_event(
                &json!({ "type": "text_delta", "payload": { "delta": part } }),
                false,
                &mut output2,
                &mut text2,
                &mut probe2,
                &mut None,
                &mut false,
                &[],
            )
            .unwrap();
        }
        assert!(text2.is_empty());
        let error = settle_probe(&mut probe2, false, &mut output2, &mut text2).unwrap_err();
        assert_eq!(error.status, Some(429));
        assert!(text2.is_empty());

        // 前缀后继续接普通正文时，扣住部分与普通正文一起放出。
        let mut output3 = test_output();
        let mut text3 = String::new();
        for part in ["You've reached your usage limit.", " But I can help."] {
            handle_event(
                &json!({ "type": "text_delta", "payload": { "delta": part } }),
                false,
                &mut output3,
                &mut text3,
                &mut probe,
                &mut usage,
                &mut progress,
                &[],
            )
            .unwrap();
        }
        assert_eq!(text3, "You've reached your usage limit. But I can help.");
        assert!(probe.is_empty());
    }

    #[test]
    fn quota_probe_flushes_non_limit_text() {
        let mut output = test_output();
        let mut text = String::new();
        let mut probe = String::from("You've reached your");
        settle_probe(&mut probe, false, &mut output, &mut text).unwrap();
        assert_eq!(text, "You've reached your");
        assert!(probe.is_empty());
    }

    #[test]
    fn usage_limit_error_event_maps_to_429() {
        let mut output = test_output();
        let error = handle_event(
            &json!({ "type": "error", "payload": { "error_type": "usage_limit" } }),
            false,
            &mut output,
            &mut String::new(),
            &mut String::new(),
            &mut None,
            &mut false,
            &[],
        )
        .unwrap_err();
        assert_eq!(error.status, Some(429));
    }

    #[test]
    fn failure_frames_classify_quota_and_auth() {
        assert_eq!(
            failure_error("LimitExceededException", "too many").status,
            Some(429)
        );
        assert_eq!(
            failure_error("UnauthorizedException", "bad token").status,
            Some(401)
        );
        assert_eq!(failure_error("InternalException", "boom").status, Some(502));
    }
}
