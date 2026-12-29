//! OpenAI-compatible AI assistant client (chat completions) used by the AI
//! panel. Works with OpenAI, Azure OpenAI-compatible gateways, Ollama/LM
//! Studio's `/v1/chat/completions`, etc.

use base64::Engine;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::settings::AiConfig;

/// Token accounting reported by providers (OpenAI `usage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.total_tokens += other.total_tokens;
    }
}

/// Final assistant reply plus accumulated token usage.
#[derive(Debug, Clone, Default)]
pub struct AiReply {
    pub content: String,
    pub usage: Usage,
    pub tool_calls: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}

/// Resolve the API key from the configured environment variable, falling back
/// to the literal key stored (encrypted at rest) in settings.
pub fn resolve_api_key(ai: &AiConfig) -> Option<String> {
    let env_name = ai.api_key_env.trim();
    if !env_name.is_empty() {
        if let Ok(v) = std::env::var(env_name) {
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    ai.api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn endpoint(ai: &AiConfig) -> String {
    let e = ai.endpoint.trim();
    if e.is_empty() {
        "https://api.openai.com/v1/chat/completions".into()
    } else {
        e.to_string()
    }
}

/// Extract assistant text from an OpenAI-style response JSON.
pub fn parse_completion(v: &Value) -> Result<String, String> {
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_else(|| "provider error");
        return Err(format!("AI provider error: {msg}"));
    }
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| "response has no choices[0].message.content".to_string())?;
    Ok(content.trim().to_string())
}

/// Send a chat completion request (blocking; call from a background thread).
pub fn chat(ai: &AiConfig, messages: &[ChatMessage]) -> Result<String, String> {
    let url = endpoint(ai);
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("AI endpoint must start with http:// or https://".into());
    }
    let model = if ai.model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        ai.model.trim()
    };
    let body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": 1024,
    });
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut req = agent.post(&url).header("Content-Type", "application/json");
    if let Some(key) = resolve_api_key(ai) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req
        .send_json(body)
        .map_err(|e| format!("AI request failed: {e}"))?;
    let status = resp.status().as_u16();
    let mut buf = String::new();
    resp.body_mut()
        .as_reader()
        .read_to_string(&mut buf)
        .map_err(|e| format!("reading AI response: {e}"))?;
    let value: Value = serde_json::from_str(&buf)
        .map_err(|e| format!("AI response is not JSON (HTTP {status}): {e}: {buf}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "AI request failed (HTTP {status}): {}",
            value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(&buf)
        ));
    }
    parse_completion(&value)
}

/// Build an OpenAI `tools` entry from a name/description/JSON schema.
pub fn function_tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    })
}

fn header_contains(resp: &ureq::http::Response<ureq::Body>, name: &str, needle: &str) -> bool {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains(needle))
}

fn parse_usage(v: &Value) -> Usage {
    Usage {
        prompt_tokens: v
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completion_tokens: v
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        total_tokens: v
            .pointer("/usage/total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

/// Parsed assistant turn from one provider response.
#[derive(Default)]
struct Turn {
    content: String,
    tool_calls: Vec<(String, String, String)>,
    usage: Usage,
}

fn apply_delta(
    turn: &mut Turn,
    delta: &Value,
    parts: &mut BTreeMap<u64, (String, String, String)>,
) {
    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        turn.content.push_str(text);
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for (i, call) in calls.iter().enumerate() {
            let idx = call
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(i as u64);
            let entry = parts.entry(idx).or_default();
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    entry.0 = id.to_string();
                }
            }
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                entry.1.push_str(name);
            }
            if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                entry.2.push_str(args);
            }
        }
    }
}

fn parse_assistant_value(turn: &mut Turn, v: &Value) {
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("provider error");
        turn.content = format!("\u{0}ERR:{msg}");
        return;
    }
    if let Some(msg) = v.pointer("/choices/0/message") {
        if let Some(text) = msg.get("content").and_then(Value::as_str) {
            turn.content.push_str(text);
        }
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_string();
                turn.tool_calls.push((id, name, args));
            }
        }
    }
    turn.usage.add(parse_usage(v));
}

/// Perform one chat completion request. Streams content deltas through
/// `on_delta` when the server answers `text/event-stream`.
fn one_turn(
    agent: &ureq::Agent,
    ai: &AiConfig,
    body: &Value,
    on_delta: &mut dyn FnMut(&str),
) -> Result<Turn, String> {
    let url = endpoint(ai);
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(key) = resolve_api_key(ai) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req
        .send_json(body.clone())
        .map_err(|e| format!("AI request failed: {e}"))?;
    let status = resp.status().as_u16();
    let is_sse = header_contains(&resp, "content-type", "text/event-stream");
    if !is_sse {
        let mut buf = String::new();
        resp.body_mut()
            .as_reader()
            .read_to_string(&mut buf)
            .map_err(|e| format!("reading AI response: {e}"))?;
        let value: Value = serde_json::from_str(&buf)
            .map_err(|e| format!("AI response is not JSON (HTTP {status}): {e}: {buf}"))?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "AI request failed (HTTP {status}): {}",
                value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or(&buf)
            ));
        }
        let mut turn = Turn::default();
        parse_assistant_value(&mut turn, &value);
        if let Some(err) = turn.content.strip_prefix("\u{0}ERR:") {
            return Err(format!("AI provider error: {err}"));
        }
        if !turn.content.is_empty() {
            on_delta(&turn.content);
        }
        return Ok(turn);
    }
    if !(200..300).contains(&status) {
        let mut buf = String::new();
        let _ = resp.body_mut().as_reader().read_to_string(&mut buf);
        return Err(format!("AI request failed (HTTP {status}): {buf}"));
    }
    let mut turn = Turn::default();
    let mut parts: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
    let mut reader = BufReader::new(resp.body_mut().as_reader());
    let mut saw_done = false;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("reading AI stream: {e}"))?;
        if n == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            saw_done = true;
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if v.get("error").is_some() {
            let msg = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("stream error");
            return Err(format!("AI provider error: {msg}"));
        }
        if v.get("usage").is_some() {
            turn.usage.add(parse_usage(&v));
        }
        if let Some(delta) = v.pointer("/choices/0/delta") {
            let before = turn.content.len();
            apply_delta(&mut turn, delta, &mut parts);
            if turn.content.len() > before {
                on_delta(&turn.content[before..]);
            }
        }
    }
    if !saw_done && turn.content.is_empty() && parts.is_empty() && turn.usage.total_tokens == 0 {
        return Err("AI stream ended without data".into());
    }
    for (_idx, (id, name, args)) in parts {
        turn.tool_calls.push((id, name, args));
    }
    Ok(turn)
}

/// A tool result that can be sent back to an OpenAI-compatible provider.
/// Image bytes are request-local and are never added to persisted chat history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolResult {
    Text(Value),
    PngImage { description: String, png: Vec<u8> },
}

impl From<Value> for ToolResult {
    fn from(value: Value) -> Self {
        Self::Text(value)
    }
}

/// Chat with OpenAI-style function/tool calling, streaming deltas to
/// `on_delta`, executing requested tools with `execute`, and looping until the
/// model produces a final answer. `tools` is a list of [`function_tool`]
/// entries. At most five tool rounds are allowed.
pub fn chat_with_tools<E, D, R>(
    ai: &AiConfig,
    messages: &[ChatMessage],
    tools: &[Value],
    execute: &mut E,
    on_delta: &mut D,
) -> Result<AiReply, String>
where
    E: FnMut(&str, Value) -> Result<R, String>,
    R: Into<ToolResult>,
    D: FnMut(&str),
{
    let url = endpoint(ai);
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("AI endpoint must start with http:// or https://".into());
    }
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut api_messages: Vec<Value> = messages
        .iter()
        .map(|m| json!({"role": m.role, "content": m.content}))
        .collect();
    let model = if ai.model.trim().is_empty() {
        "gpt-4o-mini"
    } else {
        ai.model.trim()
    };
    let mut total = AiReply::default();
    for _round in 0..5 {
        let mut body = json!({
            "model": model,
            "messages": api_messages,
            "stream": true,
        });
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.to_vec());
            body["tool_choice"] = json!("auto");
        }
        let mut turn = one_turn(&agent, ai, &body, on_delta)?;
        total.usage.add(turn.usage);
        if turn.tool_calls.is_empty() {
            total.content = turn.content;
            return Ok(total);
        }
        total.tool_calls += turn.tool_calls.len();
        let mut calls_json = Vec::new();
        for (id, name, args) in &turn.tool_calls {
            calls_json.push(json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": args}
            }));
        }
        api_messages.push(json!({
            "role": "assistant",
            "content": turn.content,
            "tool_calls": calls_json,
        }));
        for (id, name, args) in turn.tool_calls.drain(..) {
            let args_value: Value =
                serde_json::from_str(&args).unwrap_or_else(|_| json!({"raw": args}));
            let result = match execute(&name, args_value) {
                Ok(v) => v.into(),
                Err(e) => ToolResult::Text(json!({"error": e})),
            };
            match result {
                ToolResult::Text(value) => {
                    let text = if let Some(s) = value.as_str() {
                        s.to_string()
                    } else {
                        serde_json::to_string(&value).unwrap_or_default()
                    };
                    api_messages.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": text,
                    }));
                }
                ToolResult::PngImage { description, png } => {
                    api_messages.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": description,
                    }));
                    let data_url = format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(png)
                    );
                    api_messages.push(json!({
                        "role": "user",
                        "content": [
                            {"type": "text", "text": description},
                            {"type": "image_url", "image_url": {"url": data_url}}
                        ]
                    }));
                }
            }
        }
        let _ = &mut turn.content;
    }
    Err("AI tool loop exceeded 5 rounds".into())
}

/// Conversation persistence next to the app config (JSON array of messages).
pub fn save_history(path: &Path, messages: &[ChatMessage]) -> Result<(), String> {
    let start = messages.len().saturating_sub(200);
    let text = serde_json::to_string_pretty(&messages[start..]).map_err(|e| e.to_string())?;
    crate::fsutil::write_atomic_backup(path, text.as_bytes())
        .map_err(|e| format!("saving AI history: {e}"))
}

pub fn load_history(path: &Path) -> Vec<ChatMessage> {
    crate::fsutil::read_with_backup(path, |t| {
        serde_json::from_str::<Vec<ChatMessage>>(t).map_err(|e| e.to_string())
    })
    .unwrap_or_default()
}

/// Build the prompt for "Explain error": recent terminal context plus an
/// optional question.
pub fn explain_prompt(terminal_context: &str, question: &str) -> Vec<ChatMessage> {
    let context = terminal_context.trim();
    let context = if context.len() > 12_000 {
        &context[context.len() - 12_000..]
    } else {
        context
    };
    let system = "You are a concise terminal assistant inside deckterm. Explain errors, suggest fixes, and give copy-pasteable commands. Use the terminal context provided.";
    let mut user = String::new();
    if !question.trim().is_empty() {
        user.push_str(question.trim());
        user.push_str("\n\n");
    } else {
        user.push_str("Explain the error in this terminal output and how to fix it.\n\n");
    }
    if !context.is_empty() {
        user.push_str("Terminal output:\n```\n");
        user.push_str(context);
        user.push_str("\n```");
    }
    vec![ChatMessage::system(system), ChatMessage::user(user)]
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn parses_completion_and_errors() {
        let ok = json!({
            "choices": [{"message": {"role": "assistant", "content": " hello "}}]
        });
        assert_eq!(parse_completion(&ok).unwrap(), "hello");
        let err = json!({"error": {"message": "bad key"}});
        assert!(parse_completion(&err).unwrap_err().contains("bad key"));
        assert!(parse_completion(&json!({})).is_err());
    }

    #[test]
    fn explain_prompt_includes_terminal_context() {
        let msgs = explain_prompt("Error: E0502\nline 2", "");
        assert_eq!(msgs.len(), 2);
        assert!(msgs[1].content.contains("E0502"));
        assert!(msgs[1].content.contains("Explain the error"));
        let msgs = explain_prompt("ctx", "Why did it fail?");
        assert!(msgs[1].content.starts_with("Why did it fail?"));
    }

    #[test]
    fn chat_posts_openai_payload_and_parses_reply() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut data = Vec::new();
            // Read headers then content-length body.
            let mut expected = None;
            loop {
                let n = sock.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if expected.is_none() {
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        expected = Some((pos + 4, len));
                    }
                }
                if let Some((start, len)) = expected {
                    if data.len() >= start + len {
                        break;
                    }
                }
            }
            let (start, _) = expected.unwrap();
            let request = String::from_utf8_lossy(&data).into_owned();
            let body: Value = serde_json::from_slice(&data[start..]).unwrap();
            let reply = json!({
                "choices": [{"message": {"role": "assistant", "content": format!("echo:{}", body["messages"][0]["content"].as_str().unwrap_or(""))}}]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            );
            sock.write_all(resp.as_bytes()).unwrap();
            (request, body)
        });

        let mut ai = AiConfig::default();
        ai.endpoint = format!("http://{addr}/v1/chat/completions");
        ai.model = "test-model".into();
        // Neutralize api_key_env so a developer's real OPENAI_API_KEY cannot
        // override the literal test key.
        ai.api_key_env = String::new();
        ai.api_key = Some("sk-unit-test".into());
        let reply = chat(&ai, &[ChatMessage::user("ping")]).unwrap();
        assert_eq!(reply, "echo:ping");
        let (request, body) = server.join().unwrap();
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer sk-unit-test")
        );
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["role"], "user");
    }
    #[test]
    fn streaming_tool_calling_and_usage_roundtrip() {
        // Positional tool registry stands in for MCP tools.
        fn tool_results(
            calls: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        ) -> impl Fn(&str, Value) -> Result<Value, String> {
            let calls = calls.clone();
            move |name, args| {
                calls.lock().unwrap().push(format!("{name}:{args}"));
                Ok(json!({"content":[{"type":"text","text":"42"}]}))
            }
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for round in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&data[..pos]);
                            content_len = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                        }
                    }
                    if let (Some(start), true) = (header_end, content_len > 0) {
                        if data.len() >= start + content_len {
                            break;
                        }
                    }
                }
                let start = header_end.unwrap_or(data.len());
                let body = String::from_utf8_lossy(&data[start..]);
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                assert!(parsed["stream"].as_bool().unwrap_or(false));
                if round == 0 {
                    assert_eq!(parsed["tools"][0]["function"]["name"], "weather");
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Let me check. \"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Hanoi\\\"}\"}}]}}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sse.len()
                    );
                    sock.write_all(head.as_bytes()).unwrap();
                    sock.write_all(sse.as_bytes()).unwrap();
                } else {
                    assert_eq!(parsed["messages"][2]["role"], "tool");
                    let tool_msg = parsed["messages"][2]["content"].as_str().unwrap_or("");
                    assert!(
                        tool_msg.contains("42") && tool_msg.contains("content"),
                        "{tool_msg}"
                    );
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"It is 42\"}}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        sse.len()
                    );
                    sock.write_all(head.as_bytes()).unwrap();
                    sock.write_all(sse.as_bytes()).unwrap();
                }
                let _ = sock.flush();
            }
        });
        let mut ai = AiConfig::default();
        ai.endpoint = format!("http://{addr}/v1/chat/completions");
        ai.model = "test".into();
        let tools = vec![function_tool(
            "weather",
            "Get weather",
            json!({"type":"object","properties":{"city":{"type":"string"}}}),
        )];
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut exec = tool_results(&calls);
        let mut deltas = String::new();
        let mut on_delta = |d: &str| deltas.push_str(d);
        let reply = chat_with_tools(
            &ai,
            &[ChatMessage::user("weather in Hanoi")],
            &tools,
            &mut exec,
            &mut on_delta,
        )
        .unwrap();
        assert_eq!(reply.content, "It is 42");
        assert_eq!(reply.tool_calls, 1);
        assert_eq!(reply.usage.total_tokens, 15);
        assert_eq!(deltas, "Let me check. It is 42");
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(calls.lock().unwrap()[0].contains("weather:"));
        server.join().unwrap();
    }

    #[test]
    fn image_tool_result_is_sent_as_ephemeral_multimodal_user_message() {
        fn read_request(sock: &mut std::net::TcpStream) -> Value {
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = sock.read(&mut buf).unwrap();
                assert_ne!(n, 0, "request ended before complete body");
                data.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        content_len = String::from_utf8_lossy(&data[..pos])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                    }
                }
                if let Some(start) = header_end {
                    if data.len() >= start + content_len {
                        return serde_json::from_slice(&data[start..start + content_len]).unwrap();
                    }
                }
            }
        }
        fn respond(sock: &mut std::net::TcpStream, body: &str) {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).unwrap();
            sock.write_all(body.as_bytes()).unwrap();
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let _ = read_request(&mut first);
            respond(
                &mut first,
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"snap1\",\"function\":{\"name\":\"snapshot\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n",
            );
            let (mut second, _) = listener.accept().unwrap();
            let request = read_request(&mut second);
            let messages = request["messages"].as_array().unwrap();
            let image_message = messages.last().unwrap();
            assert_eq!(image_message["role"], "user");
            assert_eq!(image_message["content"][0]["type"], "text");
            assert_eq!(image_message["content"][0]["text"], "Current terminal view");
            assert_eq!(image_message["content"][1]["type"], "image_url");
            assert_eq!(
                image_message["content"][1]["image_url"]["url"],
                "data:image/png;base64,iVBORw=="
            );
            assert_eq!(messages[messages.len() - 2]["role"], "tool");
            assert_eq!(messages[messages.len() - 2]["tool_call_id"], "snap1");
            assert_eq!(
                messages[messages.len() - 2]["content"],
                "Current terminal view"
            );
            respond(
                &mut second,
                "data: {\"choices\":[{\"delta\":{\"content\":\"Seen\"}}]}\n\ndata: [DONE]\n\n",
            );
        });
        let mut ai = AiConfig::default();
        ai.endpoint = format!("http://{addr}/v1/chat/completions");
        ai.model = "test".into();
        let tools = vec![function_tool(
            "snapshot",
            "Take screenshot",
            json!({"type":"object"}),
        )];
        let mut execute = |_: &str, _: Value| {
            Ok(ToolResult::PngImage {
                description: "Current terminal view".into(),
                png: vec![137, 80, 78, 71],
            })
        };
        let mut on_delta = |_: &str| {};
        let reply = chat_with_tools(
            &ai,
            &[ChatMessage::user("look")],
            &tools,
            &mut execute,
            &mut on_delta,
        )
        .unwrap();
        assert_eq!(reply.content, "Seen");
        server.join().unwrap();
    }

    #[test]
    fn history_roundtrips_and_caps() {
        let path =
            std::env::temp_dir().join(format!("deckterm-ai-hist-{}.json", std::process::id()));
        let msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")];
        save_history(&path, &msgs).unwrap();
        assert_eq!(load_history(&path), msgs);
        let many: Vec<_> = (0..250)
            .map(|i| ChatMessage::user(format!("m{i}")))
            .collect();
        save_history(&path, &many).unwrap();
        let loaded = load_history(&path);
        assert_eq!(loaded.len(), 200);
        assert_eq!(loaded[0].content, "m50");
        let _ = std::fs::remove_file(&path);
    }
}
