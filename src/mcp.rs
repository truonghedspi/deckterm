//! Minimal MCP (Model Context Protocol) stdio client: spawn a configured
//! server, perform the initialize handshake, list tools, and call tools over
//! newline-delimited JSON-RPC 2.0.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

use crate::settings::McpServerConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
}

pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    pub server_info: Value,
}

impl McpClient {
    /// Spawn the server and complete the MCP initialize handshake.
    pub fn connect(server: &McpServerConfig) -> Result<Self, String> {
        if server.command.trim().is_empty() {
            return Err("MCP server command is empty".into());
        }
        let mut cmd = Command::new(server.command.trim());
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
        let stdout = child
            .stdout
            .take()
            .ok_or("MCP server stdout unavailable")?;
        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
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

    fn send(&mut self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("writing MCP request: {e}"))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| format!("reading MCP response: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "MCP server '{}' closed the connection before replying",
                    method
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            // Ignore server notifications (no matching id).
            if v.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = v.get("error") {
                return Err(format!("MCP error: {err}"));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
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
            })
            .filter(|t| !t.name.is_empty())
            .collect())
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Render an MCP tool call result (content blocks) to plain text for display.
pub fn render_tool_result(result: &Value) -> String {
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|c| {
                if c.get("type").and_then(Value::as_str) == Some("text") {
                    c.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    Some(format!("[{} content]", c.get("type").and_then(Value::as_str).unwrap_or("unknown")))
                }
            })
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_text_content_blocks() {
        let r = json!({"content": [{"type": "text", "text": "hi"}, {"type": "text", "text": "there"}]});
        assert_eq!(render_tool_result(&r), "hi\nthere");
        let r = json!({"ok": true});
        assert!(render_tool_result(&r).contains("true"));
    }

    #[test]
    fn stdio_server_e2e_lists_and_calls_tools() {
        // Node is present on Windows dev machines; skip only if unavailable.
        if Command::new("node").arg("--version").output().is_err() {
            eprintln!("node not available; skipping MCP stdio E2E");
            return;
        }
        let script = std::env::temp_dir().join(format!(
            "deckterm-mcp-echo-{}.js",
            std::process::id()
        ));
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
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{tools:[{name:'echo', description:'Echo text'}]}}));
  } else if (msg.method === 'tools/call') {
    const text = msg.params && msg.params.arguments && msg.params.arguments.text || '';
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, result:{content:[{type:'text', text:'mcp:' + text}]}}));
  } else if (msg.id !== undefined) {
    console.log(JSON.stringify({jsonrpc:'2.0', id: msg.id, error:{code:-32601, message:'not found'}}));
  }
});
"#,
        )
        .unwrap();
        let cfg = McpServerConfig {
            name: "echo".into(),
            command: "node".into(),
            args: vec![script.to_string_lossy().into_owned()],
            env: Vec::new(),
        };
        let mut client = McpClient::connect(&cfg).unwrap();
        assert_eq!(client.server_info["serverInfo"]["name"], "echo");
        let tools = client.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let result = client.call_tool("echo", json!({"text": "hello"})).unwrap();
        assert_eq!(render_tool_result(&result), "mcp:hello");
        let _ = std::fs::remove_file(&script);
    }
}
