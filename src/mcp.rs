//! MCP (Model Context Protocol) client supporting three transports:
//!
//! * `stdio` — spawn a server and exchange newline-delimited JSON-RPC 2.0.
//! * `http` — Streamable HTTP: JSON-RPC POSTs, optional `Mcp-Session-Id`
//!   header, JSON or `text/event-stream` responses.
//! * `sse` — legacy HTTP+SSE: GET an event stream whose `endpoint` event gives
//!   the POST URL, then read JSON-RPC responses from that stream.
//!
//! Tool listing and calling are uniform across transports.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::process::hidden_command;
use crate::settings::McpServerConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    /// JSON schema of tool input parameters (for AI tool calling).
    pub input_schema: Value,
}

struct StdioBackend {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

struct HttpBackend {
    url: String,
    session_id: Option<String>,
    headers: Vec<(String, String)>,
}

struct SseBackend {
    endpoint: String,
    stream: BufReader<ureq::BodyReader<'static>>,
    session_id: Option<String>,
    headers: Vec<(String, String)>,
}

fn server_headers(server: &McpServerConfig) -> Vec<(String, String)> {
    server
        .headers
        .iter()
        .filter(|h| !h.name.trim().is_empty())
        .map(|h| (h.name.trim().to_string(), h.value.clone()))
        .collect()
}

enum Backend {
    Stdio(StdioBackend),
    Http(HttpBackend),
    Sse(SseBackend),
}

pub struct McpClient {
    backend: Backend,
    next_id: u64,
    pub server_info: Value,
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(90)))
        .http_status_as_error(false)
        .build();
    config.into()
}

fn header_value(resp: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    resp.headers()
        .iter()
        .find(|(k, _)| k.as_str().eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.to_str().ok())
        .map(str::to_string)
}

fn read_body(resp: &mut ureq::http::Response<ureq::Body>) -> Result<String, String> {
    let mut buf = String::new();
    resp.body_mut()
        .as_reader()
        .read_to_string(&mut buf)
        .map_err(|e| format!("reading MCP HTTP body: {e}"))?;
    Ok(buf)
}

/// Extract the JSON-RPC response with `id` from a body that is either a single
/// JSON document or a `text/event-stream` list of `data:` events. Server
/// notifications (requests without our id) are skipped.
fn parse_rpc_body(body: &str, id: u64) -> Result<Option<Value>, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return collect_response(&v, id).transpose();
    }
    let mut saw_sse = false;
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim_start();
        if data.is_empty() {
            continue;
        }
        saw_sse = true;
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            if let Some(r) = collect_response(&v, id) {
                return r.map(Some);
            }
        }
    }
    if saw_sse || line_is_sse(body) {
        return Ok(None);
    }
    Err(format!(
        "MCP response is not JSON-RPC JSON or SSE: {}",
        trimmed.chars().take(120).collect::<String>()
    ))
}

fn line_is_sse(body: &str) -> bool {
    body.lines().any(|l| {
        l.starts_with("event:")
            || l.starts_with("data:")
            || l.starts_with("id:")
            || l.starts_with(':')
    })
}

/// Validate one JSON value; return `Some(result)` when it answers `id`.
fn collect_response(v: &Value, id: u64) -> Option<Result<Value, String>> {
    // A batch response is an array.
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(r) = collect_response(item, id) {
                return Some(r);
            }
        }
        return None;
    }
    if v.get("id").and_then(Value::as_u64) != Some(id) {
        return None;
    }
    if let Some(err) = v.get("error") {
        return Some(Err(format!("MCP error: {err}")));
    }
    Some(Ok(v.get("result").cloned().unwrap_or(Value::Null)))
}

fn resolve_endpoint(base: &str, endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_string();
    }
    if endpoint.starts_with('/') {
        if let Some(pos) = base.find("://") {
            let scheme_end = pos + 3;
            let host_end = base[scheme_end..]
                .find('/')
                .map(|p| scheme_end + p)
                .unwrap_or(base.len());
            return format!("{}{}", &base[..host_end], endpoint);
        }
    }
    // Relative to the directory of `base` without query/fragment.
    let no_query = base.split(['?', '#']).next().unwrap_or(base);
    let dir_end = no_query.rfind('/').map(|p| p + 1).unwrap_or(no_query.len());
    format!("{}{}", &no_query[..dir_end], endpoint)
}

fn next_sse_event<R: BufRead>(reader: &mut R) -> Result<Option<(String, String)>, String> {
    let mut event = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("reading MCP event stream: {e}"))?;
        if n == 0 {
            if data_lines.is_empty() && event.is_empty() {
                return Ok(None);
            }
            return Ok(Some((event, data_lines.join("\n"))));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if data_lines.is_empty() && event.is_empty() {
                continue;
            }
            return Ok(Some((event, data_lines.join("\n"))));
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
        // comments (`:`) and `id:`/`retry:` are ignored
    }
}

impl McpClient {
    /// Connect to the configured server and complete the MCP initialize
    /// handshake.
    pub fn connect(server: &McpServerConfig) -> Result<Self, String> {
        let transport: String = if server.transport.trim().is_empty() {
            if server.url.trim().is_empty() {
                "stdio".into()
            } else {
                "http".into()
            }
        } else {
            server.transport.trim().to_ascii_lowercase()
        };
        let backend = match transport.as_str() {
            "stdio" => Backend::Stdio(StdioBackend::spawn(server)?),
            "http" => {
                let url = server.url.trim();
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("MCP HTTP transport requires an http(s) URL".into());
                }
                Backend::Http(HttpBackend {
                    url: url.to_string(),
                    session_id: None,
                    headers: server_headers(server),
                })
            }
            "sse" => {
                let url = server.url.trim();
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("MCP SSE transport requires an http(s) URL".into());
                }
                Backend::Sse(SseBackend::connect(url, server_headers(server))?)
            }
            other => return Err(format!("unsupported MCP transport '{other}'")),
        };
        let mut client = Self {
            backend,
            next_id: 1,
            server_info: Value::Null,
        };
        let result = client.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "deckterm", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        client.server_info = result;
        client.notify("notifications/initialized", json!({}))?;
        Ok(client)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.send_only(&msg).map(|_| ())
    }

    /// Send a message without waiting for a JSON-RPC reply (notifications).
    fn send_only(&mut self, value: &Value) -> Result<Option<Value>, String> {
        match &mut self.backend {
            Backend::Stdio(b) => {
                let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
                line.push('\n');
                b.stdin
                    .write_all(line.as_bytes())
                    .and_then(|_| b.stdin.flush())
                    .map_err(|e| format!("writing MCP request: {e}"))?;
                Ok(None)
            }
            Backend::Http(h) => {
                let mut req = agent()
                    .post(&h.url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream");
                for (k, v) in &h.headers {
                    req = req.header(k, v);
                }
                if let Some(sid) = &h.session_id {
                    req = req.header("Mcp-Session-Id", sid);
                }
                let mut resp = req
                    .send_json(value.clone())
                    .map_err(|e| format!("MCP HTTP request failed: {e}"))?;
                let status = resp.status().as_u16();
                if let Some(sid) = header_value(&resp, "mcp-session-id") {
                    h.session_id = Some(sid);
                }
                let body = read_body(&mut resp)?;
                if !(200..300).contains(&status) {
                    return Err(format!("MCP HTTP error (HTTP {status}): {body}"));
                }
                let id = value.get("id").and_then(Value::as_u64);
                if let Some(id) = id {
                    parse_rpc_body(&body, id)
                } else {
                    Ok(None)
                }
            }
            Backend::Sse(s) => {
                let mut req = agent()
                    .post(&s.endpoint)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream");
                for (k, v) in &s.headers {
                    req = req.header(k, v);
                }
                if let Some(sid) = &s.session_id {
                    req = req.header("Mcp-Session-Id", sid);
                }
                let mut resp = req
                    .send_json(value.clone())
                    .map_err(|e| format!("MCP SSE POST failed: {e}"))?;
                let status = resp.status().as_u16();
                if let Some(sid) = header_value(&resp, "mcp-session-id") {
                    s.session_id = Some(sid);
                }
                let body = read_body(&mut resp)?;
                if !(200..300).contains(&status) {
                    return Err(format!("MCP SSE error (HTTP {status}): {body}"));
                }
                let id = value.get("id").and_then(Value::as_u64);
                if let Some(id) = id {
                    // Some servers answer the POST directly; otherwise read the
                    // next matching event from the persistent GET stream.
                    if let Some(v) = parse_rpc_body(&body, id)? {
                        return Ok(Some(v));
                    }
                    loop {
                        let Some((_ev, data)) = next_sse_event(&mut s.stream)? else {
                            return Err("MCP SSE stream closed before replying".into());
                        };
                        if let Some(v) = parse_rpc_body(&data, id)? {
                            return Ok(Some(v));
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        match &mut self.backend {
            Backend::Stdio(b) => {
                {
                    let mut line = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
                    line.push('\n');
                    b.stdin
                        .write_all(line.as_bytes())
                        .and_then(|_| b.stdin.flush())
                        .map_err(|e| format!("writing MCP request: {e}"))?;
                }
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = b
                        .stdout
                        .read_line(&mut line)
                        .map_err(|e| format!("reading MCP response: {e}"))?;
                    if n == 0 {
                        return Err(format!(
                            "MCP server closed the connection before replying to {method}"
                        ));
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if let Some(r) = collect_response(&v, id) {
                        return r;
                    }
                }
            }
            Backend::Http(_) | Backend::Sse(_) => match self.send_only(&msg)? {
                Some(v) => Ok(v),
                None => Err(format!("MCP server sent no response for {method}")),
            },
        }
    }

    pub fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let result = self.request("tools/list", json!({}))?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .into_iter()
            .map(|t| McpTool {
                name: t
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                description: t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                input_schema: t.get("inputSchema").cloned().unwrap_or(Value::Null),
            })
            .filter(|t| !t.name.is_empty())
            .collect())
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// List prompt templates exposed by the server.
    pub fn list_prompts(&mut self) -> Result<Vec<(String, String)>, String> {
        let result = self.request("prompts/list", json!({}))?;
        Ok(result
            .get("prompts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        Some((
                            p.get("name")?.as_str()?.to_string(),
                            p.get("description")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Render a prompt template with `arguments`.
    pub fn get_prompt(&mut self, name: &str, arguments: Value) -> Result<String, String> {
        let result = self.request("prompts/get", json!({"name": name, "arguments": arguments}))?;
        if let Some(msgs) = result.get("messages").and_then(Value::as_array) {
            let mut out = Vec::new();
            for m in msgs {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
                if let Some(text) = m.pointer("/content/text").and_then(Value::as_str) {
                    out.push(format!("{role}: {text}"));
                } else if let Some(arr) = m.get("content").and_then(Value::as_array) {
                    for c in arr {
                        if let Some(text) = c.get("text").and_then(Value::as_str) {
                            out.push(format!("{role}: {text}"));
                        }
                    }
                }
            }
            if !out.is_empty() {
                return Ok(out.join("\n"));
            }
        }
        if let Some(desc) = result.get("description").and_then(Value::as_str) {
            return Ok(desc.to_string());
        }
        Ok(render_tool_result(&result))
    }

    /// List resource URIs exposed by the server (empty when unsupported).
    pub fn list_resources(&mut self) -> Result<Vec<(String, String)>, String> {
        let result = self.request("resources/list", json!({}))?;
        Ok(result
            .get("resources")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| {
                        Some((
                            r.get("uri")?.as_str()?.to_string(),
                            r.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Read a resource by URI and render its text content.
    pub fn read_resource(&mut self, uri: &str) -> Result<String, String> {
        let result = self.request("resources/read", json!({"uri": uri}))?;
        let mut texts = VecDeque::new();
        if let Some(arr) = result.get("contents").and_then(Value::as_array) {
            for c in arr {
                if let Some(t) = c.get("text").and_then(Value::as_str) {
                    texts.push_back(t.to_string());
                }
            }
        }
        if texts.is_empty() {
            Ok(render_tool_result(&result))
        } else {
            Ok(texts.into_iter().collect::<Vec<_>>().join("\n"))
        }
    }
}

impl StdioBackend {
    fn spawn(server: &McpServerConfig) -> Result<Self, String> {
        if server.command.trim().is_empty() {
            return Err("MCP server command is empty".into());
        }
        let mut cmd = hidden_command(server.command.trim());
        cmd.args(&server.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for e in &server.env {
            if !e.name.trim().is_empty() {
                cmd.env(e.name.trim(), &e.value);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawning MCP server '{}': {e}", server.command))?;
        let stdin = child.stdin.take().ok_or("MCP server stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("MCP server stdout unavailable")?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }
}

impl SseBackend {
    fn connect(url: &str, headers: Vec<(String, String)>) -> Result<Self, String> {
        let mut req = agent().get(url).header("Accept", "text/event-stream");
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let mut resp = req
            .call()
            .map_err(|e| format!("MCP SSE connect failed: {e}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let mut body = String::new();
            let _ = resp.body_mut().as_reader().read_to_string(&mut body);
            return Err(format!("MCP SSE HTTP {status}: {body}"));
        }
        let session_id = header_value(&resp, "mcp-session-id");
        let mut stream = BufReader::new(resp.into_body().into_reader());
        let endpoint = loop {
            let Some((ev, data)) = next_sse_event(&mut stream)? else {
                return Err("MCP SSE stream ended before endpoint event".into());
            };
            if ev == "endpoint" || data.starts_with('/') || data.starts_with("http") {
                break resolve_endpoint(url, data.trim());
            }
        };
        Ok(Self {
            endpoint,
            stream,
            session_id,
            headers,
        })
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Backend::Stdio(b) = &mut self.backend {
            let _ = b.child.kill();
            let _ = b.child.wait();
        }
    }
}

/// Render an MCP tool call result (content blocks / structured content).
pub fn render_tool_result(result: &Value) -> String {
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|c| {
                if c.get("type").and_then(Value::as_str) == Some("text") {
                    c.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    Some(format!(
                        "[{} content]",
                        c.get("type").and_then(Value::as_str).unwrap_or("unknown")
                    ))
                }
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(v) = result.get("structuredContent") {
        return serde_json::to_string_pretty(v).unwrap_or_default();
    }
    serde_json::to_string_pretty(result).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_text_content_blocks() {
        let r =
            json!({"content": [{"type": "text", "text": "hi"}, {"type": "text", "text": "there"}]});
        assert_eq!(render_tool_result(&r), "hi\nthere");
        let r = json!({"ok": true});
        assert!(render_tool_result(&r).contains("true"));
    }

    #[test]
    fn parses_json_and_sse_responses_and_resolves_endpoints() {
        let id = 7;
        let single = json!({"jsonrpc":"2.0","id":7,"result":{"a":1}}).to_string();
        assert_eq!(parse_rpc_body(&single, id).unwrap(), Some(json!({"a":1})));
        assert_eq!(parse_rpc_body("", id).unwrap(), None);
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(parse_rpc_body(sse, id).unwrap(), Some(json!({"ok":true})));
        let err =
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{\"code\":-1,\"message\":\"bad\"}}\n\n";
        assert!(parse_rpc_body(err, id).unwrap_err().contains("bad"));
        let batch = r#"[{"jsonrpc":"2.0","id":1,"result":1},{"jsonrpc":"2.0","id":7,"result":2}]"#;
        assert_eq!(parse_rpc_body(batch, id).unwrap(), Some(json!(2)));
        assert_eq!(
            resolve_endpoint("http://127.0.0.1:9000/sse?x=1", "/messages"),
            "http://127.0.0.1:9000/messages"
        );
        assert_eq!(
            resolve_endpoint("http://host:9000/api/sse", "post"),
            "http://host:9000/api/post"
        );
        assert_eq!(
            resolve_endpoint("http://host:9000/sse", "https://other/m"),
            "https://other/m"
        );
    }

    #[test]
    fn stdio_server_e2e_lists_and_calls_tools() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("node not available; skipping MCP stdio E2E");
            return;
        }
        let script =
            std::env::temp_dir().join(format!("deckterm-mcp-echo-{}.js", std::process::id()));
        std::fs::write(
            &script,
            r#"
const readline = require('readline');
const rl = readline.createInterface({input: process.stdin});
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{protocolVersion:'2024-11-05', capabilities:{tools:{}}, serverInfo:{name:'echo', version:'1'}}}));
  } else if (msg.method === 'tools/list') {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{tools:[{name:'echo', description:'Echo text', inputSchema:{type:'object'}}]}}));
  } else if (msg.method === 'tools/call') {
    const text = msg.params && msg.params.arguments && msg.params.arguments.text || '';
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{content:[{type:'text', text:'mcp:' + text}]}}));
  } else if (msg.method === 'prompts/list') {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{prompts:[{name:'greet', description:'Greet someone'}]}}));
  } else if (msg.method === 'prompts/get') {
    const who = msg.params && msg.params.arguments && msg.params.arguments.who || 'world';
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{messages:[{role:'user', content:{type:'text', text:'hello ' + who}}]}}));
  } else if (msg.method === 'resources/list') {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{resources:[{uri:'mem://note', name:'note'}]}}));
  } else if (msg.method === 'resources/read') {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{contents:[{uri:'mem://note', text:'resource-text'}]}}));
  } else if (msg.id !== undefined) {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, error:{code:-32601, message:'not found'}}));
  }
});
"#,
        )
        .unwrap();
        let cfg = McpServerConfig {
            name: "echo".into(),
            transport: "stdio".into(),
            url: String::new(),
            command: "node".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: Vec::new(),
            headers: Vec::new(),
        };
        let mut client = McpClient::connect(&cfg).unwrap();
        assert_eq!(client.server_info["serverInfo"]["name"], "echo");
        let tools = client.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].input_schema["type"], "object");
        let result = client.call_tool("echo", json!({"text": "hello"})).unwrap();
        assert_eq!(render_tool_result(&result), "mcp:hello");
        assert_eq!(
            client.list_resources().unwrap(),
            vec![("mem://note".into(), "note".into())]
        );
        assert_eq!(client.read_resource("mem://note").unwrap(), "resource-text");
        let _ = std::fs::remove_file(&script);
    }

    /// Minimal blocking HTTP server (raw TcpListener) for HTTP+SSE E2E.
    fn spawn_mcp_http_mock(sse_legacy: bool) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // The legacy SSE test needs two connections: GET stream + POSTs.
        let handle = std::thread::spawn(move || {
            let mut sse_stream: Option<std::net::TcpStream> = None;
            for _ in 0..12 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("");
                let is_get = first.starts_with("GET ");
                let mut body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                // If headers were split, read the rest by Content-Length.
                let cl = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if body.len() < cl {
                    let mut rest = vec![0u8; cl - body.len()];
                    let _ = sock.read_exact(&mut rest);
                    body.push_str(&String::from_utf8_lossy(&rest));
                }
                if is_get && sse_legacy {
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes());
                    let _ = sock.write_all(
                        format!("event: endpoint\ndata: /messages?session=s1\n\n").as_bytes(),
                    );
                    let _ = sock.flush();
                    sse_stream = Some(sock);
                    continue;
                }
                let msg: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let reply = if id.is_null() {
                    None
                } else {
                    let result = match method {
                        "initialize" => {
                            json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"http-mock"}})
                        }
                        "tools/list" => {
                            json!({"tools":[{"name":"echo","description":"http echo","inputSchema":{"type":"object"}}]})
                        }
                        "tools/call" => {
                            let text = msg
                                .pointer("/params/arguments/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            json!({"content":[{"type":"text","text":format!("http:{text}")}]})
                        }
                        _ => json!({}),
                    };
                    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
                };
                if sse_legacy {
                    let head =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes());
                    if let (Some(stream), Some(reply)) = (sse_stream.as_mut(), reply) {
                        let _ = stream
                            .write_all(format!("event: message\ndata: {}\n\n", reply).as_bytes());
                        let _ = stream.flush();
                    }
                } else if let Some(reply) = reply {
                    let body = (method == "initialize").then(|| reply.clone());
                    // Streamable HTTP: initialize answers JSON, others answer
                    // with an SSE event body to exercise both response types.
                    if let Some(b) = body {
                        let body = b.to_string();
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: abc123\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes());
                        let _ = sock.write_all(body.as_bytes());
                    } else {
                        let body = format!("event: message\ndata: {}\n\n", reply);
                        match (method, &reply) {
                            _ => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = sock.write_all(head.as_bytes());
                                let _ = sock.write_all(body.as_bytes());
                            }
                        }
                    }
                } else {
                    let head =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes());
                }
                let _ = sock.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn http_and_sse_transports_e2e() {
        let (url, _join) = spawn_mcp_http_mock(false);
        let cfg = McpServerConfig {
            name: "http-mock".into(),
            transport: "http".into(),
            url: format!("{url}/mcp"),
            command: String::new(),
            args: vec![],
            env: vec![],
            headers: Vec::new(),
        };
        let mut client = McpClient::connect(&cfg).unwrap();
        assert_eq!(client.server_info["serverInfo"]["name"], "http-mock");
        assert_eq!(client.list_tools().unwrap()[0].name, "echo");
        let r = client.call_tool("echo", json!({"text":"hi"})).unwrap();
        assert_eq!(render_tool_result(&r), "http:hi");

        let (sse_url, _join2) = spawn_mcp_http_mock(true);
        let cfg = McpServerConfig {
            name: "sse-mock".into(),
            transport: "sse".into(),
            url: format!("{sse_url}/sse"),
            command: String::new(),
            args: vec![],
            env: vec![],
            headers: Vec::new(),
        };
        let mut client = McpClient::connect(&cfg).unwrap();
        assert_eq!(client.server_info["serverInfo"]["name"], "http-mock");
        let r = client.call_tool("echo", json!({"text":"sse"})).unwrap();
        assert_eq!(render_tool_result(&r), "http:sse");
    }
}
