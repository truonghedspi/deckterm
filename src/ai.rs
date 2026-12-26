//! OpenAI-compatible AI assistant client (chat completions) used by the AI
//! panel. Works with OpenAI, Azure OpenAI-compatible gateways, Ollama/LM
//! Studio's `/v1/chat/completions`, etc.

use std::io::Read;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::settings::AiConfig;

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
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json");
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
        ai.api_key = Some("sk-unit-test".into());
        let reply = chat(&ai, &[ChatMessage::user("ping")]).unwrap();
        assert_eq!(reply, "echo:ping");
        let (request, body) = server.join().unwrap();
        assert!(request.to_lowercase().contains("authorization: bearer sk-unit-test"));
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["role"], "user");
    }
}
