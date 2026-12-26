//! SSH port forwarding tunnels: local (`-L`) and dynamic SOCKS5 (`-D`).
//!
//! Each tunnel owns one authenticated SSH connection (`ssh::TunnelClient`) and
//! opens `direct-tcpip` channels through it. A stop signal closes the listener
//! and the SSH connection.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::config::Profile;
use crate::ssh;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TunnelKind {
    /// `ssh -L listen:remote_host:remote_port`
    Local {
        remote_host: String,
        remote_port: u16,
    },
    /// `ssh -R bind_host:bind_port:local_host:local_port` — remote forwarding:
    /// connections accepted on the SSH server at `bind_host:bind_port` are
    /// forwarded back to `local_host:local_port` on this machine.
    Remote {
        target_host: String,
        target_port: u16,
    },
    /// `ssh -D listen` — SOCKS5 proxy on the local port.
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelConfig {
    pub name: String,
    /// SSH profile used to reach the remote side.
    pub profile: String,
    #[serde(default = "default_listen_host")]
    pub listen_host: String,
    pub listen_port: u16,
    #[serde(flatten)]
    pub kind: TunnelKind,
}

fn default_listen_host() -> String {
    "127.0.0.1".into()
}

impl TunnelConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("tunnel name is required".into());
        }
        if self.listen_port == 0 {
            return Err("listen port must be 1-65535".into());
        }
        if self.listen_host.trim().is_empty() {
            return Err("listen host is required".into());
        }
        match &self.kind {
            TunnelKind::Local {
                remote_host,
                remote_port,
            } => {
                if remote_host.trim().is_empty() {
                    return Err("remote host is required".into());
                }
                if *remote_port == 0 {
                    return Err("remote port must be 1-65535".into());
                }
            }
            TunnelKind::Remote {
                target_host,
                target_port,
            } => {
                if target_host.trim().is_empty() {
                    return Err("local target host is required".into());
                }
                if *target_port == 0 {
                    return Err("local target port must be 1-65535".into());
                }
            }
            TunnelKind::Dynamic => {}
        }
        Ok(())
    }

    pub fn summary(&self) -> String {
        match &self.kind {
            TunnelKind::Local {
                remote_host,
                remote_port,
            } => format!(
                "{}:{} → {}:{} ({})",
                self.listen_host, self.listen_port, remote_host, remote_port, self.profile
            ),
            TunnelKind::Remote {
                target_host,
                target_port,
            } => format!(
                "remote {}:{} ↔ local {}:{} ({})",
                self.listen_host, self.listen_port, target_host, target_port, self.profile
            ),
            TunnelKind::Dynamic => format!(
                "SOCKS5 {}:{} ({})",
                self.listen_host, self.listen_port, self.profile
            ),
        }
    }
}

/// Start a tunnel on the current tokio runtime. Returns a stop sender; drop
/// it or send `()` to close the listener and SSH connection.
pub fn start(cfg: TunnelConfig, profile: Profile) -> Result<oneshot::Sender<()>, String> {
    cfg.validate()?;
    if profile.local {
        return Err("tunnels require an SSH profile".into());
    }
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| "no tokio runtime for tunnel".to_string())?;
    handle.spawn(async move {
        let result = tokio::select! {
            _ = &mut stop_rx => Ok(()),
            r = run_tunnel(&cfg, &profile) => r,
        };
        if let Err(e) = result {
            eprintln!("[deckterm] tunnel '{}' stopped: {e:#}", cfg.name);
        }
    });
    Ok(stop_tx)
}

async fn run_tunnel(cfg: &TunnelConfig, profile: &Profile) -> Result<()> {
    if let TunnelKind::Remote {
        target_host,
        target_port,
    } = &cfg.kind
    {
        return run_remote_tunnel(cfg, profile, target_host, *target_port).await;
    }
    let handle = Arc::new(
        ssh::connect_client(profile)
            .await
            .context("opening SSH connection for tunnel")?,
    );
    let listener = TcpListener::bind((cfg.listen_host.as_str(), cfg.listen_port))
        .await
        .with_context(|| {
            format!(
                "binding tunnel listener {}:{}",
                cfg.listen_host, cfg.listen_port
            )
        })?;
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("[deckterm] tunnel accept error: {e}");
                continue;
            }
        };
        let handle = handle.clone();
        let kind = cfg.kind.clone();
        tokio::spawn(async move {
            let result = match kind {
                TunnelKind::Local {
                    remote_host,
                    remote_port,
                } => forward_local(tcp, &handle, &remote_host, remote_port.into(), &peer).await,
                TunnelKind::Dynamic => socks5_session(tcp, &handle, &peer).await,
                TunnelKind::Remote { .. } => unreachable!("remote tunnels use run_remote_tunnel"),
            };
            if let Err(e) = result {
                eprintln!("[deckterm] tunnel connection from {peer} ended: {e:#}");
            }
        });
    }
}

async fn forward_local(
    mut tcp: TcpStream,
    handle: &Arc<ssh::TunnelHandle>,
    remote_host: &str,
    remote_port: u32,
    peer: &std::net::SocketAddr,
) -> Result<()> {
    let channel = handle
        .channel_open_direct_tcpip(
            remote_host.to_string(),
            remote_port,
            peer.ip().to_string(),
            peer.port() as u32,
        )
        .await
        .with_context(|| format!("opening direct-tcpip {remote_host}:{remote_port}"))?;
    let mut stream = channel.into_stream();
    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
    Ok(())
}

/// Remote forwarding (`ssh -R`): ask the SSH server to bind a port, then for
/// every forwarded connection delivered over SSH connect to the local target
/// and splice the two streams.
async fn run_remote_tunnel(
    cfg: &TunnelConfig,
    profile: &Profile,
    target_host: &str,
    target_port: u16,
) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = Arc::new(
        ssh::connect_client_with_forward(profile, tx)
            .await
            .context("opening SSH connection for reverse tunnel")?,
    );
    let bound = handle
        .tcpip_forward(cfg.listen_host.clone(), cfg.listen_port as u32)
        .await
        .with_context(|| {
            format!(
                "requesting remote forward {}:{}",
                cfg.listen_host, cfg.listen_port
            )
        })?;
    let bound_port = if bound == 0 {
        cfg.listen_port as u32
    } else {
        bound
    };
    eprintln!(
        "[deckterm] tunnel '{}' remote forward listening on {}:{} -> {}:{}",
        cfg.name, cfg.listen_host, bound_port, target_host, target_port
    );
    while let Some(channel) = rx.recv().await {
        let target_host = target_host.to_string();
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            match TcpStream::connect((target_host.as_str(), target_port)).await {
                Ok(mut tcp) => {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                }
                Err(e) => {
                    eprintln!(
                        "[deckterm] remote tunnel cannot reach local {target_host}:{target_port}: {e}"
                    );
                }
            }
        });
    }
    let _ = handle
        .cancel_tcpip_forward(cfg.listen_host.clone(), bound_port)
        .await;
    Ok(())
}

/// Read a SOCKS5 CONNECT request. Returns `(host, port)`.
pub async fn read_socks5_request<R: tokio::io::AsyncRead + Unpin>(
    r: &mut R,
) -> Result<(String, u16), String> {
    let mut req = [0u8; 4];
    r.read_exact(&mut req)
        .await
        .map_err(|e| format!("socks request: {e}"))?;
    if req[0] != 5 {
        return Err("bad SOCKS request version".into());
    }
    if req[1] != 1 {
        return Err(format!("unsupported SOCKS command {}", req[1]));
    }
    let host = match req[3] {
        1 => {
            let mut ip = [0u8; 4];
            r.read_exact(&mut ip)
                .await
                .map_err(|e| format!("socks ipv4: {e}"))?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            r.read_exact(&mut len)
                .await
                .map_err(|e| format!("socks domain len: {e}"))?;
            let mut name = vec![0u8; len[0] as usize];
            r.read_exact(&mut name)
                .await
                .map_err(|e| format!("socks domain: {e}"))?;
            String::from_utf8(name).map_err(|_| "SOCKS domain is not UTF-8".to_string())?
        }
        4 => {
            let mut ip = [0u8; 16];
            r.read_exact(&mut ip)
                .await
                .map_err(|e| format!("socks ipv6: {e}"))?;
            std::net::Ipv6Addr::from(ip).to_string()
        }
        other => return Err(format!("unsupported SOCKS address type {other}")),
    };
    let mut port = [0u8; 2];
    r.read_exact(&mut port)
        .await
        .map_err(|e| format!("socks port: {e}"))?;
    Ok((host, u16::from_be_bytes(port)))
}

async fn socks5_session(
    mut tcp: TcpStream,
    handle: &Arc<ssh::TunnelHandle>,
    peer: &std::net::SocketAddr,
) -> Result<()> {
    // Greeting: accept "no authentication" (0x00).
    let mut head = [0u8; 2];
    tcp.read_exact(&mut head).await?;
    if head[0] != 5 {
        anyhow::bail!("not a SOCKS5 client");
    }
    let mut methods = vec![0u8; head[1] as usize];
    tcp.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        tcp.write_all(&[5, 0xff]).await?;
        anyhow::bail!("no acceptable SOCKS auth method");
    }
    tcp.write_all(&[5, 0]).await?;
    let (host, port) = match read_socks5_request(&mut tcp).await {
        Ok(t) => t,
        Err(e) => {
            let _ = tcp.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            anyhow::bail!("{e}");
        }
    };
    let channel = match handle
        .channel_open_direct_tcpip(
            host.clone(),
            port as u32,
            peer.ip().to_string(),
            peer.port() as u32,
        )
        .await
    {
        Ok(c) => c,
        Err(e) => {
            let _ = tcp.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await; // host unreachable
            anyhow::bail!("opening {host}:{port} over SOCKS failed: {e}");
        }
    };
    tcp.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let mut stream = channel.into_stream();
    let _ = tokio::time::timeout(
        Duration::from_secs(3600),
        tokio::io::copy_bidirectional(&mut tcp, &mut stream),
    )
    .await;
    Ok(())
}

pub use ssh::TunnelHandle;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_tunnel_configs() {
        let ok = TunnelConfig {
            name: "db".into(),
            profile: "prod".into(),
            listen_host: "127.0.0.1".into(),
            listen_port: 15432,
            kind: TunnelKind::Local {
                remote_host: "127.0.0.1".into(),
                remote_port: 5432,
            },
        };
        assert!(ok.validate().is_ok());
        assert!(ok.summary().contains("15432"));
        let dynamic = TunnelConfig {
            name: "socks".into(),
            listen_host: "127.0.0.1".into(),
            listen_port: 1080,
            kind: TunnelKind::Dynamic,
            ..ok.clone()
        };
        assert!(dynamic.summary().starts_with("SOCKS5"));
        let mut bad = ok;
        bad.listen_port = 0;
        assert!(bad.validate().is_err());
    }

    #[tokio::test]
    async fn parses_socks5_connect_requests() {
        // greeting + CONNECT 1.2.3.4:443
        let req = [
            5u8, 1, 0, // greeting
            5, 1, 0, 1, 1, 2, 3, 4, 0x01, 0xbb, // request
        ];
        let mut r = &req[..];
        let mut b = [0u8; 2];
        r.read_exact(&mut b).await.unwrap();
        let mut m = [0u8; 1];
        r.read_exact(&mut m).await.unwrap();
        let (host, port) = read_socks5_request(&mut r).await.unwrap();
        assert_eq!((host.as_str(), port), ("1.2.3.4", 443));

        // domain form: example.com:80
        let mut req = vec![5u8, 1, 0, 5, 1, 0, 3, 11];
        req.extend_from_slice(b"example.com");
        req.extend_from_slice(&[0, 80]);
        let mut r = &req[..];
        r.read_exact(&mut b).await.unwrap();
        r.read_exact(&mut m).await.unwrap();
        let (host, port) = read_socks5_request(&mut r).await.unwrap();
        assert_eq!((host.as_str(), port), ("example.com", 80));
    }
}
