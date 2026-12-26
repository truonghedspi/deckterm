//! Local mux daemon: keeps sessions alive across UI disconnects.
//!
//! `deckterm --daemon` listens on `127.0.0.1` and owns the session tasks; the
//! UI (`deckterm --attach`) connects and proxies bytes. Closing the UI
//! *detaches* (sessions keep running), while closing a tab *kills* that
//! session. Protocol is newline-delimited JSON over TCP; binary payloads are
//! base64-encoded.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};

use crate::app::SessionMsg;
use crate::config::Profile;

pub const DEFAULT_PORT: u16 = 9777;

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum ClientMsg {
    List,
    /// Ensure session `id` exists (spawning a local shell if new) and start
    /// streaming it to the caller.
    Attach { id: usize },
    /// Spawn a new session: an SSH session for `Some(profile)`, or a local
    /// shell for `None`. The daemon replies with the assigned id.
    New { profile: Option<Profile> },
    Input { id: usize, b64: String },
    Resize { id: usize, cols: u16, rows: u16 },
    /// Kill session `id`.
    Close { id: usize },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t", content = "c", rename_all = "snake_case")]
pub enum ServerMsg {
    Session { id: usize, name: String },
    ListEnd,
    Output { id: usize, b64: String },
    Status { id: usize, status: String },
    Closed { id: usize },
}

fn b64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn b64_decode(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .context("decoding base64 payload")
}

/// Retained output replay (bytes) per daemon session for reattaching UIs.
pub const REPLAY_BUFFER_BYTES: usize = 200_000;

struct SessionHandles {
    name: String,
    in_tx: mpsc::UnboundedSender<Vec<u8>>,
    resize_tx: mpsc::UnboundedSender<(u32, u32)>,
    /// Recent raw output replayed on attach (scrollback retention).
    buffer: Vec<u8>,
}

struct MuxState {
    sessions: HashMap<usize, SessionHandles>,
    next_id: usize,
    clients: Vec<mpsc::UnboundedSender<ServerMsg>>,
    /// Local shell used for mux-owned local sessions (`--daemon --shell`).
    default_shell: Option<String>,
}

impl Default for MuxState {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            next_id: 0,
            clients: Vec::new(),
            default_shell: None,
        }
    }
}

impl MuxState {
    fn broadcast(&self, msg: ServerMsg) {
        for c in &self.clients {
            let _ = c.send(msg.clone());
        }
    }
}

/// Run the daemon until the process is killed. Never returns on success.
pub async fn run_daemon(addr: SocketAddr) -> Result<()> {
    run_daemon_with_shell(addr, None).await
}

/// Run the daemon with a default local shell for mux-owned local sessions.
pub async fn run_daemon_with_shell(addr: SocketAddr, default_shell: Option<String>) -> Result<()> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding mux daemon to {addr}"))?;

    let mut initial = MuxState::default();
    initial.default_shell = default_shell;
    let state = Arc::new(Mutex::new(initial));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(usize, SessionMsg)>();

    // Pump session output/status/closed to every connected client.
    {
        let state = state.clone();
        tokio::spawn(async move {
            while let Some((id, msg)) = out_rx.recv().await {
                let server = match msg {
                    SessionMsg::Output(data) => {
                        let mut s = state.lock().await;
                        if let Some(h) = s.sessions.get_mut(&id) {
                            h.buffer.extend_from_slice(&data);
                            if h.buffer.len() > REPLAY_BUFFER_BYTES {
                                let excess = h.buffer.len() - REPLAY_BUFFER_BYTES;
                                h.buffer.drain(..excess);
                            }
                        }
                        ServerMsg::Output {
                            id,
                            b64: b64_encode(&data),
                        }
                    }
                    SessionMsg::Status(status) => ServerMsg::Status { id, status },
                    SessionMsg::Closed => ServerMsg::Closed { id },
                };
                let mut s = state.lock().await;
                if matches!(server, ServerMsg::Closed { .. }) {
                    s.sessions.remove(&id);
                }
                s.broadcast(server);
            }
        });
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        let out_tx = out_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, state, out_tx).await {
                eprintln!("[deckterm] mux client error: {e:#}");
            }
        });
    }
}

async fn handle_client(
    stream: TcpStream,
    state: Arc<Mutex<MuxState>>,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
) -> Result<()> {
    let (client_tx, client_rx) = mpsc::unbounded_channel::<ServerMsg>();
    {
        let mut s = state.lock().await;
        s.clients.push(client_tx.clone());
    }

    let (read, mut write) = stream.into_split();

    // Writer: drain broadcasts and write them to the socket.
    let writer = tokio::spawn(async move {
        let mut rx = client_rx;
        let mut buf = String::new();
        while let Some(msg) = rx.recv().await {
            buf.clear();
            buf.push_str(&serde_json::to_string(&msg).unwrap_or_default());
            buf.push('\n');
            if write.write_all(buf.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    });

    // Reader: dispatch client commands.
    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(msg) = serde_json::from_str::<ClientMsg>(&line) else {
            continue;
        };
        match msg {
            ClientMsg::List => {
                let s = state.lock().await;
                for (id, h) in &s.sessions {
                    let _ = client_tx.send(ServerMsg::Session {
                        id: *id,
                        name: h.name.clone(),
                    });
                }
                let _ = client_tx.send(ServerMsg::ListEnd);
            }
            ClientMsg::Attach { id } => {
                ensure_session(&state, &out_tx, id).await;
                // Replay retained scrollback so a reattaching UI restores context.
                let s = state.lock().await;
                if let Some(h) = s.sessions.get(&id) {
                    if !h.buffer.is_empty() {
                        let _ = client_tx.send(ServerMsg::Output {
                            id,
                            b64: b64_encode(&h.buffer),
                        });
                    }
                }
            }
            ClientMsg::New { profile } => {
                let (id, name) = spawn_session(&state, &out_tx, profile).await;
                let _ = client_tx.send(ServerMsg::Session { id, name });
            }
            ClientMsg::Input { id, b64 } => {
                let data = b64_decode(&b64)?;
                let s = state.lock().await;
                if let Some(h) = s.sessions.get(&id) {
                    let _ = h.in_tx.send(data);
                }
            }
            ClientMsg::Resize { id, cols, rows } => {
                let s = state.lock().await;
                if let Some(h) = s.sessions.get(&id) {
                    let _ = h.resize_tx.send((cols as u32, rows as u32));
                }
            }
            ClientMsg::Close { id } => {
                // Dropping the handles makes the session task's recv() return
                // None, which shuts the connection/child down.
                let mut s = state.lock().await;
                s.sessions.remove(&id);
                s.broadcast(ServerMsg::Closed { id });
            }
        }
    }

    // Client disconnected: stop broadcasting to it.
    {
        let mut s = state.lock().await;
        s.clients.retain(|c| !c.same_channel(&client_tx));
    }
    drop(client_tx);
    let _ = writer.await;
    Ok(())
}

async fn ensure_session(
    state: &Arc<Mutex<MuxState>>,
    out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
    id: usize,
) {
    let mut s = state.lock().await;
    if s.sessions.contains_key(&id) {
        return;
    }
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let shell = s.default_shell.clone();
    tokio::spawn(crate::pty::run(id, shell, out_tx.clone(), in_rx, resize_rx));
    s.sessions.insert(
        id,
        SessionHandles {
            name: format!("local{id}"),
            in_tx,
            resize_tx,
            buffer: Vec::new(),
        },
    );
    s.next_id = s.next_id.max(id + 1);
}

/// Spawn a session in the daemon (SSH for `Some(profile)`, local shell for
/// `None`) and register it. Returns its assigned id and name.
async fn spawn_session(
    state: &Arc<Mutex<MuxState>>,
    out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
    profile: Option<Profile>,
) -> (usize, String) {
    let mut s = state.lock().await;
    let id = s.next_id;
    s.next_id += 1;
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let shell = s.default_shell.clone();
    let name = match profile {
        Some(p) => {
            let name = p.name.clone();
            tokio::spawn(crate::ssh::run(p, id, out_tx.clone(), in_rx, resize_rx));
            name
        }
        None => {
            tokio::spawn(crate::pty::run(id, shell, out_tx.clone(), in_rx, resize_rx));
            format!("local{id}")
        }
    };
    s.sessions.insert(
        id,
        SessionHandles {
            name: name.clone(),
            in_tx,
            resize_tx,
            buffer: Vec::new(),
        },
    );
    (id, name)
}

async fn send_msg<W: AsyncWrite + Unpin>(write: &mut W, msg: &ClientMsg) -> Result<()> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    write.write_all(s.as_bytes()).await?;
    Ok(())
}

/// Ask the daemon for its session list.
pub async fn list_sessions(addr: &str) -> Result<Vec<(usize, String)>> {
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connecting to mux daemon at {addr}"))?;
    let (read, mut write) = stream.into_split();
    send_msg(&mut write, &ClientMsg::List).await?;

    let mut lines = BufReader::new(read).lines();
    let mut out = Vec::new();
    while let Some(line) = lines.next_line().await? {
        match serde_json::from_str::<ServerMsg>(&line) {
            Ok(ServerMsg::Session { id, name }) => out.push((id, name)),
            Ok(ServerMsg::ListEnd) | Err(_) => break,
            _ => {}
        }
    }
    Ok(out)
}

/// Ask the daemon to spawn a new session, returning its assigned id and name.
pub async fn new_session(addr: &str, profile: Option<Profile>) -> Result<(usize, String)> {
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connecting to mux daemon at {addr}"))?;
    let (read, mut write) = stream.into_split();
    send_msg(&mut write, &ClientMsg::New { profile }).await?;

    let mut lines = BufReader::new(read).lines();
    while let Some(line) = lines.next_line().await? {
        if let Ok(ServerMsg::Session { id, name }) = serde_json::from_str(&line) {
            return Ok((id, name));
        }
    }
    anyhow::bail!("daemon closed before assigning a session id")
}

/// Proxy one session to the daemon: connect, attach, then pump bytes between
/// the daemon and the UI. Detaches (just disconnects) when the UI drops the
/// session; kills the daemon session on `close_rx`.
pub async fn proxy_run(
    id: usize,
    addr: String,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    mut in_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize_rx: mpsc::UnboundedReceiver<(u32, u32)>,
    mut close_rx: mpsc::UnboundedReceiver<()>,
) {
    let result = proxy_inner(id, &addr, &out_tx, &mut in_rx, &mut resize_rx, &mut close_rx).await;
    match &result {
        Ok(()) => {
            let _ = out_tx.send((id, SessionMsg::Status("closed".into())));
        }
        Err(e) => {
            let _ = out_tx.send((id, SessionMsg::Status(format!("error: {e}"))));
        }
    }
    let _ = out_tx.send((id, SessionMsg::Closed));
}

async fn proxy_inner(
    id: usize,
    addr: &str,
    out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
    in_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    resize_rx: &mut mpsc::UnboundedReceiver<(u32, u32)>,
    close_rx: &mut mpsc::UnboundedReceiver<()>,
) -> Result<()> {
    let stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connecting to mux daemon at {addr}"))?;
    let (read, mut write) = stream.into_split();

    let _ = out_tx.send((id, SessionMsg::Status("connecting".into())));
    send_msg(&mut write, &ClientMsg::Attach { id }).await?;
    let _ = out_tx.send((id, SessionMsg::Status("running".into())));

    let mut lines = BufReader::new(read).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(l)) => {
                        match serde_json::from_str::<ServerMsg>(&l) {
                            Ok(ServerMsg::Output { id: mid, b64 }) if mid == id => {
                                let data = b64_decode(&b64)?;
                                if out_tx.send((id, SessionMsg::Output(data))).is_err() {
                                    break;
                                }
                            }
                            Ok(ServerMsg::Status { id: mid, status }) if mid == id => {
                                let _ = out_tx.send((id, SessionMsg::Status(status)));
                            }
                            Ok(ServerMsg::Closed { id: mid }) if mid == id => break,
                            _ => {}
                        }
                    }
                    _ => break, // EOF or protocol error: daemon is gone
                }
            }
            bytes = in_rx.recv() => {
                match bytes {
                    Some(b) if !b.is_empty() => {
                        send_msg(&mut write, &ClientMsg::Input { id, b64: b64_encode(&b) }).await?;
                    }
                    Some(_) => {}
                    None => break, // UI dropped the session without close → detach
                }
            }
            resize = resize_rx.recv() => {
                match resize {
                    Some((cols, rows)) => {
                        send_msg(&mut write, &ClientMsg::Resize {
                            id,
                            cols: cols.min(u16::MAX as u32) as u16,
                            rows: rows.min(u16::MAX as u32) as u16,
                        })
                        .await?;
                    }
                    None => break,
                }
            }
            _ = close_rx.recv() => {
                let _ = send_msg(&mut write, &ClientMsg::Close { id }).await;
                break;
            }
        }
    }
    Ok(())
}
