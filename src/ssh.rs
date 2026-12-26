//! SSH session: connect, authenticate, open a PTY, and pump bytes between the
//! remote channel and the UI. One tokio task per session.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use russh::client;
use russh::keys::PrivateKeyWithHashAlg;
use russh::{ChannelMsg, Disconnect};
use tokio::sync::mpsc;

use crate::app::SessionMsg;
use crate::config::Profile;

/// Host-key policy for one connection: trust-on-first-use, pin the key in
/// `~/.ssh/known_hosts`, and refuse if it ever changes.
struct Client {
    host: String,
    port: u16,
    id: usize,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
}

/// Result of checking/pinning a server host key.
enum HostKeyOutcome {
    Accepted,
    New { fingerprint: String },
    Certificate { fingerprint: String },
    Refused(String),
}

/// Verify (or trust-on-first-use learn) a server host key in known_hosts.
fn verify_host_key(
    host: &str,
    port: u16,
    key: &russh::keys::PublicKeyOrCertificate,
) -> HostKeyOutcome {
    use russh::keys::PublicKeyOrCertificate;
    match key {
        // Host certificates aren't pinned yet; accept and surface the
        // fingerprint rather than risk false lockouts.
        PublicKeyOrCertificate::Certificate(cert) => {
            let pk = russh::keys::PublicKey::from(cert.public_key().clone());
            HostKeyOutcome::Certificate {
                fingerprint: pk.fingerprint(russh::keys::HashAlg::Sha256).to_string(),
            }
        }
        PublicKeyOrCertificate::PublicKey { key, .. } => {
            let fp = key.fingerprint(russh::keys::HashAlg::Sha256);
            let path = known_hosts_path();
            match russh::keys::check_known_hosts_path(host, port, key, &path) {
                Ok(true) => HostKeyOutcome::Accepted,
                Ok(false) => {
                    // First sighting: record it and accept.
                    match russh::keys::known_hosts::learn_known_hosts_path(
                        host, port, key, &path,
                    ) {
                        Ok(()) => HostKeyOutcome::New {
                            fingerprint: fp.to_string(),
                        },
                        Err(e) => HostKeyOutcome::Refused(format!(
                            "cannot record host key ({e}); refusing"
                        )),
                    }
                }
                Err(russh::keys::Error::KeyChanged { .. }) => {
                    HostKeyOutcome::Refused(format!(
                        "HOST KEY CHANGED for {host}:{port} (SHA256:{fp}) — possible MITM; refusing"
                    ))
                }
                Err(e) => HostKeyOutcome::Refused(format!(
                    "host key check failed ({e}); refusing"
                )),
            }
        }
    }
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match verify_host_key(&self.host, self.port, key) {
            HostKeyOutcome::Accepted => Ok(true),
            HostKeyOutcome::Certificate { fingerprint } => {
                let _ = self.out_tx.send((
                    self.id,
                    SessionMsg::Status(format!(
                        "host certificate SHA256:{fingerprint} (not pinned)"
                    )),
                ));
                Ok(true)
            }
            HostKeyOutcome::New { fingerprint } => {
                let _ = self.out_tx.send((
                    self.id,
                    SessionMsg::Status(format!("new host key SHA256:{fingerprint} (recorded)")),
                ));
                Ok(true)
            }
            HostKeyOutcome::Refused(msg) => {
                let _ = self.out_tx.send((self.id, SessionMsg::Status(msg)));
                Ok(false)
            }
        }
    }
}

/// One-shot SSH client handler used by [`exec`]: same host-key pinning, no UI
/// status reporting.
struct ExecClient {
    host: String,
    port: u16,
}

impl client::Handler for ExecClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(!matches!(
            verify_host_key(&self.host, self.port, key),
            HostKeyOutcome::Refused(_)
        ))
    }
}

/// Authenticate with the profile's key or password.
async fn authenticate<H: client::Handler>(
    session: &mut client::Handle<H>,
    profile: &Profile,
) -> Result<()> {
    let auth = if let Some(key_path) = &profile.key {
        let key = russh::keys::load_secret_key(key_path, None)
            .with_context(|| format!("loading private key {}", key_path.display()))?;
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), None);
        session
            .authenticate_publickey(profile.user.as_str(), key)
            .await?
    } else {
        let pw = profile.password.clone().unwrap_or_default();
        session
            .authenticate_password(profile.user.as_str(), pw.as_str())
            .await?
    };
    if !auth.success() {
        bail!("authentication failed for {}@{}", profile.user, profile.host);
    }
    Ok(())
}

/// Output of a one-shot remote command.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub stdout: String,
    pub exit_code: Option<u32>,
}

/// Run a command over SSH and collect stdout+stderr plus its exit status.
/// Used by the remote tmux manager; reuses host-key pinning and auth.
pub async fn exec(profile: &Profile, command: &str) -> Result<ExecOutput> {
    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    });
    let handler = ExecClient {
        host: profile.host.clone(),
        port: profile.port,
    };
    let mut session = client::connect(config, (profile.host.as_str(), profile.port), handler)
        .await
        .with_context(|| format!("connecting to {}:{}", profile.host, profile.port))?;
    authenticate(&mut session, profile).await?;
    let mut channel = session.channel_open_session().await?;
    channel.exec(true, command.to_string()).await?;
    let mut data = Vec::new();
    let mut exit_code = None;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data: d } => data.extend_from_slice(&d),
            ChannelMsg::ExtendedData { data: d, .. } => data.extend_from_slice(&d),
            ChannelMsg::ExitStatus { exit_status } => exit_code = Some(exit_status),
            // Keep reading after EOF: exit-status is delivered before close.
            ChannelMsg::Eof => {}
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    let _ = channel.close().await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    Ok(ExecOutput {
        stdout: String::from_utf8_lossy(&data).into_owned(),
        exit_code,
    })
}

/// known_hosts location. `DECKTERM_KNOWN_HOSTS` overrides it (used by tests
/// and to keep deckterm's pins separate from OpenSSH's when desired).
fn known_hosts_path() -> PathBuf {
    if let Ok(p) = std::env::var("DECKTERM_KNOWN_HOSTS") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh")
        .join("known_hosts")
}

/// Run one session to completion. Owns the SSH connection; ends when the
/// remote channel closes, the UI drops its input/resize senders, or an error
/// occurs.
pub async fn run(
    profile: Profile,
    id: usize,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    mut in_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize_rx: mpsc::UnboundedReceiver<(u32, u32)>,
) {
    let result = run_inner(profile, id, &out_tx, &mut in_rx, &mut resize_rx).await;
    match &result {
        Ok(()) => {
            let _ = out_tx.send((id, SessionMsg::Status("closed".into())));
        }
        Err(e) => {
            // check_server_key already reported host-key rejections in detail;
            // don't overwrite that with the generic "unknown key" error.
            let key_rejection = e.chain().any(|c| {
                matches!(
                    c.downcast_ref::<russh::Error>(),
                    Some(russh::Error::UnknownKey)
                )
            });
            if !key_rejection {
                let _ = out_tx.send((id, SessionMsg::Status(format!("error: {e}"))));
            }
        }
    }
    let _ = out_tx.send((id, SessionMsg::Closed));
}

async fn run_inner(
    profile: Profile,
    id: usize,
    out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
    in_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    resize_rx: &mut mpsc::UnboundedReceiver<(u32, u32)>,
) -> Result<()> {
    let config = Arc::new(client::Config {
        inactivity_timeout: None, // keep long-lived sessions alive
        ..Default::default()
    });

    let _ = out_tx.send((id, SessionMsg::Status("connecting".into())));
    let handler = Client {
        host: profile.host.clone(),
        port: profile.port,
        id,
        out_tx: out_tx.clone(),
    };
    let mut session = client::connect(
        config,
        (profile.host.as_str(), profile.port),
        handler,
    )
    .await
    .with_context(|| format!("connecting to {}:{}", profile.host, profile.port))?;

    let _ = out_tx.send((id, SessionMsg::Status("authenticating".into())));
    authenticate(&mut session, &profile).await?;

    let _ = out_tx.send((id, SessionMsg::Status("opening shell".into())));
    let mut channel = session.channel_open_session().await?;

    // Initial size is corrected by the UI's first resize before any real work.
    channel
        .request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
        .await?;

    match &profile.command {
        Some(cmd) => channel.exec(true, cmd.clone()).await?,
        None => channel.request_shell(true).await?,
    }

    let _ = out_tx.send((id, SessionMsg::Status("running".into())));

    loop {
        tokio::select! {
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        if out_tx.send((id, SessionMsg::Output(data.to_vec()))).is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if out_tx.send((id, SessionMsg::Output(data.to_vec()))).is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
            bytes = in_rx.recv() => {
                match bytes {
                    Some(b) if !b.is_empty() => {
                        if channel.data_bytes(b).await.is_err() {
                            break;
                        }
                    }
                    Some(_) => {}
                    None => break, // UI dropped this session
                }
            }
            resize = resize_rx.recv() => {
                match resize {
                    Some((cols, rows)) => {
                        if channel.window_change(cols, rows, 0, 0).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    let _ = channel.close().await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    Ok(())
}
