use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_LINE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Operation {
    Screenshot,
    Mouse(MouseAction),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MouseAction {
    Click {
        button: String,
        x: u32,
        y: u32,
    },
    Drag {
        from_x: u32,
        from_y: u32,
        to_x: u32,
        to_y: u32,
    },
    Move {
        x: u32,
        y: u32,
    },
    Scroll {
        direction: String,
        x: u32,
        y: u32,
    },
}
#[derive(Debug, Clone)]
pub struct Screenshot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}
#[derive(Debug, Clone)]
pub enum Response {
    Screenshot(Screenshot),
    Mouse,
}
pub struct GuiRequest {
    pub token: String,
    pub operation: Operation,
    pub reply: mpsc::Sender<Result<Response, String>>,
}
#[derive(Clone)]
pub struct Broker {
    tx: mpsc::Sender<GuiRequest>,
}
pub fn channel() -> (Broker, mpsc::Receiver<GuiRequest>) {
    let (tx, rx) = mpsc::channel();
    (Broker { tx }, rx)
}
impl Broker {
    pub fn perform(&self, token: &str, operation: Operation) -> Result<Response, String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(GuiRequest {
                token: token.to_owned(),
                operation,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => "computer-use request timed out".to_string(),
                mpsc::RecvTimeoutError::Disconnected => {
                    "computer-use request channel closed".to_string()
                }
            })?
    }
}
#[derive(Default, Clone)]
pub struct Grants {
    values: Arc<Mutex<std::collections::HashMap<String, String>>>,
}
impl Grants {
    pub fn grant(&self, session_id: &str) -> Result<String, String> {
        let mut bytes = [0u8; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| "OS random generator failed".to_string())?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        self.values
            .lock()
            .map_err(|e| e.to_string())?
            .insert(session_id.to_owned(), token.clone());
        Ok(token)
    }
    pub fn revoke(&self, session_id: &str) {
        if let Ok(mut g) = self.values.lock() {
            g.remove(session_id);
        }
    }
    pub fn has(&self, session_id: &str) -> bool {
        self.values
            .lock()
            .ok()
            .is_some_and(|g| g.contains_key(session_id))
    }
    pub fn token_for(&self, session_id: &str) -> Option<String> {
        self.values.lock().ok()?.get(session_id).cloned()
    }
    pub fn authorize(
        &self,
        token: &str,
        active_session: &str,
        is_live: bool,
    ) -> Result<String, String> {
        if !is_live {
            return Err("session is not live".into());
        }
        if self.token_for(active_session).as_deref() != Some(token) {
            return Err("computer-use grant denied".into());
        }
        Ok(active_session.to_owned())
    }
}
pub fn parse_mouse_action(v: &Value) -> Result<MouseAction, String> {
    let x = || {
        v.get("x")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("missing or invalid x coordinate".to_string())
    };
    let y = || {
        v.get("y")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("missing or invalid y coordinate".to_string())
    };
    match v.get("action").and_then(Value::as_str).unwrap_or("") {
        "click" => {
            let (x, y) = (x()?, y()?);
            let button = v.get("button").and_then(Value::as_str).unwrap_or("left");
            if !["left", "right", "middle"].contains(&button) {
                return Err("unsupported mouse button".into());
            }
            Ok(MouseAction::Click {
                button: button.into(),
                x,
                y,
            })
        }
        "move" => Ok(MouseAction::Move { x: x()?, y: y()? }),
        "drag" => Ok(MouseAction::Drag {
            from_x: x()?,
            from_y: y()?,
            to_x: v
                .get("to_x")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing to_x".to_string())?,
            to_y: v
                .get("to_y")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("missing to_y".to_string())?,
        }),
        "scroll" => {
            let direction = v.get("direction").and_then(Value::as_str).unwrap_or("");
            if !["up", "down"].contains(&direction) {
                return Err("unsupported scroll direction".into());
            }
            Ok(MouseAction::Scroll {
                direction: direction.into(),
                x: x()?,
                y: y()?,
            })
        }
        _ => Err("unsupported mouse action".into()),
    }
}

pub struct BridgeHandle {
    addr: SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl BridgeHandle {
    pub fn address(&self) -> SocketAddr {
        self.addr
    }
}
impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
pub fn start_bridge(
    _runtime: &tokio::runtime::Handle,
    broker: Broker,
) -> Result<BridgeHandle, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let active_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let thread = thread::Builder::new()
        .name("computer-use-bridge".into())
        .spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, peer)) if peer.ip().is_loopback() => {
                        let count =
                            active_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if count >= 8 {
                            active_requests.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            continue;
                        }
                        let broker = broker.clone();
                        let request_counter = active_requests.clone();
                        if thread::Builder::new()
                            .name("computer-use-request".into())
                            .spawn(move || {
                                handle_bridge(stream, broker);
                                request_counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            })
                            .is_err()
                        {
                            active_requests.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    Ok((_stream, _peer)) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(BridgeHandle {
        addr,
        stop,
        thread: Some(thread),
    })
}
fn handle_bridge(mut stream: TcpStream, broker: Broker) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let reader = BufReader::new(clone);
    let mut line = String::new();
    if reader
        .take((MAX_LINE + 1) as u64)
        .read_line(&mut line)
        .is_err()
        || line.len() > MAX_LINE
    {
        return;
    }
    let result = (|| {
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        let token = v
            .get("token")
            .and_then(Value::as_str)
            .ok_or("missing grant token")?;
        let op: Operation =
            serde_json::from_value(v.get("operation").cloned().ok_or("missing operation")?)
                .map_err(|e| e.to_string())?;
        broker.perform(token, op)
    })();
    let response = match result {
        Ok(Response::Screenshot(s)) => {
            json!({"ok":true,"png":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,s.png),"width":s.width,"height":s.height})
        }
        Ok(Response::Mouse) => json!({"ok":true}),
        Err(e) => json!({"ok":false,"error":e}),
    };
    let _ = writeln!(stream, "{}", response);
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf().map_err(|e| e.to_string())?;
        if chunk.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                String::from_utf8(line).map(Some).map_err(|e| e.to_string())
            };
        }
        let count = chunk
            .iter()
            .position(|b| *b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        if line.len() + count > MAX_LINE {
            return Err("MCP line too large".into());
        }
        let done = chunk.get(count - 1) == Some(&b'\n');
        line.extend_from_slice(&chunk[..count]);
        reader.consume(count);
        if done {
            return String::from_utf8(line).map(Some).map_err(|e| e.to_string());
        }
    }
}

pub fn serve_stdio<R: BufRead, W: Write>(
    mut input: R,
    mut output: W,
    addr: SocketAddr,
    token: &str,
) -> Result<(), String> {
    while let Some(line) = read_bounded_line(&mut input)? {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = v.get("id").cloned().unwrap_or(Value::Null);
        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Some(
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"deckterm-computer-use","version":env!("CARGO_PKG_VERSION")}}),
            ),
            "notifications/initialized" => None,
            "tools/list" => Some(
                json!({"tools":[{"name":"terminal_screenshot","description":"Capture the active terminal pane","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},{"name":"terminal_mouse","description":"Send a mouse action to the active terminal pane","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["click","drag","move","scroll"]},"button":{"type":"string","enum":["left","right","middle"]},"direction":{"type":"string","enum":["up","down"]},"x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"to_x":{"type":"integer","minimum":0},"to_y":{"type":"integer","minimum":0}},"required":["action"],"additionalProperties":false}}]}),
            ),
            "tools/call" => Some(call_tool(&params, addr, token)),
            _ => {
                writeln!(output,"{}",json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})).map_err(|e|e.to_string())?;
                continue;
            }
        };
        if let Some(result) = result {
            writeln!(
                output,
                "{}",
                json!({"jsonrpc":"2.0","id":id,"result":result})
            )
            .map_err(|e| e.to_string())?;
            output.flush().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
fn call_tool(params: &Value, addr: SocketAddr, token: &str) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let operation = match name {
        "terminal_screenshot" => Ok(Operation::Screenshot),
        "terminal_mouse" => parse_mouse_action(&args).map(Operation::Mouse),
        _ => Err("unknown tool".to_string()),
    };
    let response = operation.and_then(|operation| bridge_request(addr, token, operation));
    match response {
        Ok(Response::Screenshot(s)) => {
            json!({"content":[{"type":"image","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,s.png),"mimeType":"image/png"}]})
        }
        Ok(Response::Mouse) => json!({"content":[{"type":"text","text":"Mouse action completed"}]}),
        Err(e) => json!({"isError":true,"content":[{"type":"text","text":e}]}),
    }
}
fn bridge_request(addr: SocketAddr, token: &str, operation: Operation) -> Result<Response, String> {
    let mut s = TcpStream::connect(addr).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(35)))
        .map_err(|e| e.to_string())?;
    write!(s, "{}\n", json!({"token":token,"operation":operation})).map_err(|e| e.to_string())?;
    s.flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s)
        .take((MAX_LINE + 1) as u64)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.len() > MAX_LINE {
        return Err("bridge response too large".into());
    }
    let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    if !v["ok"].as_bool().unwrap_or(false) {
        return Err(v["error"]
            .as_str()
            .unwrap_or("bridge denied request")
            .into());
    }
    if let Some(encoded) = v["png"].as_str() {
        let png = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
            .map_err(|e| e.to_string())?;
        Ok(Response::Screenshot(Screenshot {
            png,
            width: v["width"].as_u64().unwrap_or(0) as u32,
            height: v["height"].as_u64().unwrap_or(0) as u32,
        }))
    } else {
        Ok(Response::Mouse)
    }
}
pub fn run_stdio_from_env() -> Result<(), String> {
    let addr: SocketAddr = std::env::var("DECKTERM_COMPUTER_USE_ADDR")
        .map_err(|_| "missing DECKTERM_COMPUTER_USE_ADDR")?
        .parse()
        .map_err(|e| format!("invalid bridge address: {e}"))?;
    if !addr.ip().is_loopback() {
        return Err("bridge address must be loopback".into());
    }
    let token = std::env::var("DECKTERM_COMPUTER_USE_TOKEN")
        .map_err(|_| "missing DECKTERM_COMPUTER_USE_TOKEN")?;
    serve_stdio(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        addr,
        &token,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (BridgeHandle, Grants, String, String) {
        let grants = Grants::default();
        let token = grants.grant("active").unwrap();
        let wrong_session = grants.grant("other").unwrap();
        let (broker, rx) = channel();
        let store = grants.clone();
        thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                let auth = store.authorize(&req.token, "active", true);
                let result = auth.and_then(|_| match req.operation {
                    Operation::Screenshot => Ok(Response::Screenshot(Screenshot {
                        png: vec![137, 80, 78, 71],
                        width: 2,
                        height: 3,
                    })),
                    Operation::Mouse(_) => Ok(Response::Mouse),
                });
                let _ = req.reply.send(result);
            }
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let bridge = start_bridge(&rt.handle(), broker).unwrap();
        (bridge, grants, token, wrong_session)
    }

    fn rpc(id: u32, method: &str, params: Value) -> String {
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
    }
    fn invoke(addr: SocketAddr, token: &str, name: &str, args: Value, id: u32) -> Value {
        let mut input = rpc(id, "initialize", json!({}));
        input.push_str(&rpc(
            id + 1,
            "tools/call",
            json!({"name":name,"arguments":args}),
        ));
        let mut out = Vec::new();
        serve_stdio(BufReader::new(input.as_bytes()), &mut out, addr, token).unwrap();
        let lines = String::from_utf8(out).unwrap();
        serde_json::from_str(lines.lines().nth(1).unwrap()).unwrap()
    }
    #[test]
    fn stdio_mcp_calls_real_loopback_bridge_and_enforces_grants() {
        let (bridge, grants, token, other) = fixture();
        let addr = bridge.address();
        let shot = invoke(addr, &token, "terminal_screenshot", json!({}), 10);
        assert_eq!(shot["result"]["content"][0]["type"], "image");
        assert_eq!(shot["result"]["content"][0]["mimeType"], "image/png");
        let mouse = invoke(
            addr,
            &token,
            "terminal_mouse",
            json!({"action":"click","button":"left","x":5,"y":7}),
            20,
        );
        assert_eq!(mouse["result"]["content"][0]["type"], "text");
        assert!(
            invoke(addr, "", "terminal_screenshot", json!({}), 30)["result"]["isError"]
                .as_bool()
                .unwrap()
        );
        assert!(
            invoke(
                addr,
                &other,
                "terminal_mouse",
                json!({"action":"move","x":1,"y":2}),
                40
            )["result"]["isError"]
                .as_bool()
                .unwrap()
        );
        grants.revoke("active");
        assert!(
            invoke(addr, &token, "terminal_screenshot", json!({}), 50)["result"]["isError"]
                .as_bool()
                .unwrap()
        );
    }
    #[test]
    fn grants_require_the_live_active_session() {
        let grants = Grants::default();
        let token = grants.grant("session-a").unwrap();
        assert_eq!(
            grants.authorize(&token, "session-a", true).unwrap(),
            "session-a"
        );
        assert!(grants.authorize(&token, "session-b", true).is_err());
        assert!(grants.authorize(&token, "session-a", false).is_err());
        grants.revoke("session-a");
        assert!(grants.authorize(&token, "session-a", true).is_err());
    }

    #[test]
    fn advertised_tools_exclude_other_capabilities() {
        let (bridge, _grants, _token, _) = fixture();
        let input = rpc(1, "tools/list", json!({}));
        let mut out = Vec::new();
        serve_stdio(
            BufReader::new(input.as_bytes()),
            &mut out,
            bridge.address(),
            "unused",
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        let names: Vec<_> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["terminal_screenshot", "terminal_mouse"]);
        let serialized = v.to_string().to_lowercase();
        for forbidden in ["keyboard", "session", "shell", "file"] {
            assert!(!serialized.contains(forbidden));
        }
    }
}
