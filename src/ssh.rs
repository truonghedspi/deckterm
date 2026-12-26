//! SSH session: connect, authenticate, open a PTY, and pump bytes between the
//! remote channel and the UI. One tokio task per session.

use std::path::PathBuf;
use std::sync::Arc;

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
        // Host certificates are trusted only when signed by a CA pinned with
        // `@cert-authority` in known_hosts, valid for this hostname and time.
        PublicKeyOrCertificate::Certificate(cert) => {
            let pk = russh::keys::PublicKey::from(cert.public_key().clone());
            let fingerprint = pk.fingerprint(russh::keys::HashAlg::Sha256).to_string();
            match verify_host_certificate(host, port, cert) {
                Ok(()) => HostKeyOutcome::Certificate { fingerprint },
                Err(why) => HostKeyOutcome::Refused(format!(
                    "host certificate for {host}:{port} refused: {why}"
                )),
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

/// Shell-style glob (`*`, `?`) used for known_hosts host patterns.
fn host_pattern_matches(pattern: &str, host: &str) -> bool {
    fn go(p: &[char], h: &[char]) -> bool {
        match (p.first(), h.first()) {
            (None, None) => true,
            (Some('*'), _) => go(&p[1..], h) || (!h.is_empty() && go(p, &h[1..])),
            (Some('?'), Some(_)) => go(&p[1..], &h[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &h[1..]),
            _ => false,
        }
    }
    go(
        &pattern.to_lowercase().chars().collect::<Vec<_>>(),
        &host.to_lowercase().chars().collect::<Vec<_>>(),
    )
}

/// Host field of a known_hosts entry matches `host` (or `[host]:port`).
fn known_host_field_matches(field: &str, host: &str, port: u16) -> bool {
    let bracketed = format!("[{host}]:{port}");
    field.split(',').any(|raw| {
        let pat = raw.trim();
        let pat = if port != 22 && pat.starts_with('[') {
            // Strip the bracketed ``[host]:port`` for matching either full
            // `[host]:port` or the inner host pattern.
            if host_pattern_matches(pat, &bracketed) {
                return true;
            }
            pat.trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or(pat)
        } else {
            pat
        };
        host_pattern_matches(pat, host)
    })
}

/// Parse `@cert-authority` fingerprints for host/port from known_hosts text.
fn cert_authorities_in(
    text: &str,
    host: &str,
    port: u16,
) -> Vec<russh::keys::ssh_key::Fingerprint> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("@cert-authority") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(hosts) = parts.next() else { continue };
        let Some(_key_type) = parts.next() else { continue };
        let Some(key_b64) = parts.next() else { continue };
        if !known_host_field_matches(hosts, host, port) {
            continue;
        }
        if let Ok(key) = russh::keys::parse_public_key_base64(key_b64) {
            out.push(key.fingerprint(russh::keys::HashAlg::Sha256));
        }
    }
    out
}

fn cert_authorities(host: &str, port: u16) -> Vec<russh::keys::ssh_key::Fingerprint> {
    std::fs::read_to_string(known_hosts_path())
        .map(|text| cert_authorities_in(&text, host, port))
        .unwrap_or_default()
}

fn validate_host_certificate(
    host: &str,
    cert: &russh::keys::Certificate,
    cas: &[russh::keys::ssh_key::Fingerprint],
) -> Result<(), String> {
    if !cert.cert_type().is_host() {
        return Err("not a host certificate".into());
    }
    if !cert.critical_options().is_empty() {
        return Err("unsupported critical options".into());
    }
    let principals = cert.valid_principals();
    if !principals.is_empty() && !principals.iter().any(|p| p.eq_ignore_ascii_case(host)) {
        return Err("certificate is not valid for this hostname".into());
    }
    if cas.is_empty() {
        return Err(format!("no @cert-authority pinned for {host} in known_hosts"));
    }
    cert.validate(cas.iter())
        .map_err(|_| "certificate signature/validity/CA check failed".to_string())
}

/// Validate a host certificate against pinned `@cert-authority` entries.
fn verify_host_certificate(
    host: &str,
    port: u16,
    cert: &russh::keys::Certificate,
) -> Result<(), String> {
    let cas = cert_authorities(host, port);
    validate_host_certificate(host, cert, &cas)
}

/// Public one-shot SSH client handler used by remote tools (exec, SFTP,
/// tunnels). Host-key pinning matches interactive sessions.
pub struct TunnelClient {
    host: String,
    port: u16,
}

impl client::Handler for TunnelClient {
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
    let session = connect_client(profile).await?;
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

/// Handle to an authenticated one-shot SSH connection (SFTP, tunnels, exec).
pub type TunnelHandle = client::Handle<TunnelClient>;

/// Connect and authenticate; used by remote file transfer and port tunnels.
pub async fn connect_client(profile: &Profile) -> Result<TunnelHandle> {
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        ..Default::default()
    });
    let handler = TunnelClient {
        host: profile.host.clone(),
        port: profile.port,
    };
    let mut session = client::connect(config, (profile.host.as_str(), profile.port), handler)
        .await
        .with_context(|| format!("connecting to {}:{}", profile.host, profile.port))?;
    authenticate(&mut session, profile).await?;
    Ok(session)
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
    for (k, v) in &profile.env {
        if !k.trim().is_empty() {
            channel.set_env(false, k.clone(), v.clone()).await?;
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::ssh_key::certificate::{Builder, CertType};
    use russh::keys::PrivateKey;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn known_hosts_patterns_and_wildcards() {
        assert!(known_host_field_matches("host.example", "host.example", 22));
        assert!(known_host_field_matches("*.example,other", "web.example", 22));
        assert!(known_host_field_matches("host.exampl?", "host.example", 22));
        assert!(!known_host_field_matches("*.prod.example", "host.example", 22));
        assert!(known_host_field_matches("[host.example]:2222", "host.example", 2222));
        assert!(!known_host_field_matches("host.example", "other.example", 22));
    }

    #[test]
    fn host_certificate_validates_against_pinned_ca_only() {
        let ca = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let host_key =
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut b = Builder::new_with_random_nonce(
            &mut rand::rng(),
            host_key.public_key(),
            now - 60,
            now + 3600,
        )
        .unwrap();
        b.serial(1).unwrap();
        b.key_id("host-test").unwrap();
        b.cert_type(CertType::Host).unwrap();
        b.valid_principal("host.example").unwrap();
        let cert = b.sign(&ca).unwrap();

        let ca_line = format!("ssh-ed25519 {}", ca.public_key().to_openssh().unwrap().split_whitespace().nth(1).unwrap());
        let known = format!(
            "@cert-authority *.example {}\n",
            ca_line
        );
        let cas = cert_authorities_in(&known, "host.example", 22);
        assert_eq!(cas.len(), 1);
        assert!(validate_host_certificate("host.example", &cert, &cas).is_ok());
        // Wrong hostname principal is rejected even with the right CA.
        assert!(validate_host_certificate("other.example", &cert, &cas).is_err());
        // CA not pinned is rejected.
        assert!(validate_host_certificate("host.example", &cert, &[]).is_err());
        // A different CA fingerprint is rejected.
        let other_ca = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let other_fp = other_ca.public_key().fingerprint(russh::keys::HashAlg::Sha256);
        assert!(validate_host_certificate("host.example", &cert, &[other_fp]).is_err());
        // A user certificate is not accepted as a host certificate.
        let mut ub = Builder::new_with_random_nonce(
            &mut rand::rng(),
            host_key.public_key(),
            now - 60,
            now + 3600,
        )
        .unwrap();
        ub.serial(2).unwrap();
        ub.key_id("user-test").unwrap();
        ub.cert_type(CertType::User).unwrap();
        ub.valid_principal("host.example").unwrap();
        let user_cert = ub.sign(&ca).unwrap();
        assert!(validate_host_certificate("host.example", &user_cert, &cas).is_err());
        // Non-matching host pattern contributes no CA.
        let none = cert_authorities_in(&known, "example.org", 22);
        assert!(none.is_empty());
    }
}
