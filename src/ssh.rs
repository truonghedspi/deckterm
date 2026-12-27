//! SSH session: connect, authenticate, open a PTY, and pump bytes between the
//! remote channel and the UI. One tokio task per session.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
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
    /// Local X server endpoint for X11 forwarding when DISPLAY is set.
    x11: Option<(String, u16)>,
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
                    match russh::keys::known_hosts::learn_known_hosts_path(host, port, key, &path) {
                        Ok(()) => HostKeyOutcome::New {
                            fingerprint: fp.to_string(),
                        },
                        Err(e) => HostKeyOutcome::Refused(format!(
                            "cannot record host key ({e}); refusing"
                        )),
                    }
                }
                Err(russh::keys::Error::KeyChanged { .. }) => HostKeyOutcome::Refused(format!(
                    "HOST KEY CHANGED for {host}:{port} (SHA256:{fp}) — possible MITM; refusing"
                )),
                Err(e) => HostKeyOutcome::Refused(format!("host key check failed ({e}); refusing")),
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

    async fn server_channel_open_x11(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        let Some((host, port)) = self.x11.clone() else {
            drop(reply);
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            match tokio::net::TcpStream::connect((host.as_str(), port)).await {
                Ok(mut xserver) => {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut xserver).await;
                }
                Err(e) => {
                    eprintln!("[deckterm] X11 forwarding could not connect to {host}:{port}: {e}");
                }
            }
        });
        Ok(())
    }
}

/// Parse `$DISPLAY` into a local X server TCP endpoint:
/// `:0` → `127.0.0.1:6000`, `localhost:10.0` → `localhost:6010`,
/// `192.168.1.5:0` → `192.168.1.5:6000`. Returns None when unset/empty.
pub fn x11_endpoint(display: &str) -> Option<(String, u16)> {
    let display = display.trim();
    if display.is_empty() {
        return None;
    }
    let (host, rest) = match display.rsplit_once(':') {
        Some((h, r)) => (if h.is_empty() { "127.0.0.1" } else { h }, r),
        None => return None,
    };
    let num = rest.split('.').next().unwrap_or(rest).parse::<u16>().ok()?;
    Some((host.to_string(), 6000u16.checked_add(num)?))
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
            pat.trim_start_matches('[').split(']').next().unwrap_or(pat)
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
        let Some(_key_type) = parts.next() else {
            continue;
        };
        let Some(key_b64) = parts.next() else {
            continue;
        };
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
        return Err(format!(
            "no @cert-authority pinned for {host} in known_hosts"
        ));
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
    /// Reverse-forward (`-R`) channels opened by the server are delivered here.
    forwarded_tx: Option<mpsc::UnboundedSender<russh::Channel<russh::client::Msg>>>,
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

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        _connected_address: &str,
        _connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        if let Some(tx) = &self.forwarded_tx {
            let _ = tx.send(channel);
        }
        Ok(())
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
        bail!(
            "authentication failed for {}@{}",
            profile.user,
            profile.host
        );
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
/// Keeps any ProxyJump bastion connection alive while this handle exists and
/// aborts that guard task on drop.
pub struct TunnelHandle {
    inner: client::Handle<TunnelClient>,
    jump_guard: Option<tokio::task::JoinHandle<()>>,
}

impl std::ops::Deref for TunnelHandle {
    type Target = client::Handle<TunnelClient>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for TunnelHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl Drop for TunnelHandle {
    fn drop(&mut self) {
        if let Some(g) = self.jump_guard.take() {
            g.abort();
        }
    }
}

/// Connect and authenticate; used by remote file transfer and port tunnels.
pub async fn connect_client(profile: &Profile) -> Result<TunnelHandle> {
    connect_client_inner(profile, None).await
}

/// Like [`connect_client`], but remote `-R` channels accepted via
/// `tcpip_forward` are delivered through `forwarded_tx`.
pub async fn connect_client_with_forward(
    profile: &Profile,
    forwarded_tx: mpsc::UnboundedSender<russh::Channel<russh::client::Msg>>,
) -> Result<TunnelHandle> {
    connect_client_inner(profile, Some(forwarded_tx)).await
}

async fn connect_client_inner(
    profile: &Profile,
    forwarded_tx: Option<mpsc::UnboundedSender<russh::Channel<russh::client::Msg>>>,
) -> Result<TunnelHandle> {
    connect_client_depth(profile, forwarded_tx, 0).await
}

async fn connect_client_depth(
    profile: &Profile,
    forwarded_tx: Option<mpsc::UnboundedSender<russh::Channel<russh::client::Msg>>>,
    depth: usize,
) -> Result<TunnelHandle> {
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(std::time::Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    });
    let handler = TunnelClient {
        host: profile.host.clone(),
        port: profile.port,
        forwarded_tx,
    };
    let (mut session, jump_guard) = match proxy_jump_stream(profile, depth).await? {
        Some((stream, guard)) => (
            client::connect_stream(config, stream, handler)
                .await
                .with_context(|| {
                    format!(
                        "connecting to {}:{} via ProxyJump",
                        profile.host, profile.port
                    )
                })?,
            Some(guard),
        ),
        None => (
            client::connect(config, (profile.host.as_str(), profile.port), handler)
                .await
                .with_context(|| format!("connecting to {}:{}", profile.host, profile.port))?,
            None,
        ),
    };
    authenticate(&mut session, profile).await?;
    Ok(TunnelHandle {
        inner: session,
        jump_guard,
    })
}

/// Open a TCP channel through the configured ProxyJump bastion, returning an
/// SSH stream carrying the final connection. A background task keeps the
/// bastion connection alive while the stream exists.
async fn proxy_jump_stream(
    profile: &Profile,
    depth: usize,
) -> Result<
    Option<(
        russh::ChannelStream<russh::client::Msg>,
        tokio::task::JoinHandle<()>,
    )>,
> {
    if depth >= 4 {
        bail!("ProxyJump chain too deep (max 4 hops)");
    }
    let Some(jump) = crate::ssh_config::proxy_jump_for(profile) else {
        return Ok(None);
    };
    if jump.host == profile.host && jump.port == profile.port {
        bail!("ProxyJump cycle: {} points to itself", profile.host);
    }
    let jump_conn = Arc::new(Box::pin(connect_client_depth(&jump, None, depth + 1)).await?);
    let channel = jump_conn
        .channel_open_direct_tcpip(
            profile.host.clone(),
            profile.port as u32,
            "127.0.0.1".to_string(),
            0,
        )
        .await
        .with_context(|| {
            format!(
                "opening {}:{} through ProxyJump {}@{}",
                profile.host, profile.port, jump.user, jump.host
            )
        })?;
    // Keep the bastion handle alive; the stream closes when the final
    // connection ends and the process/tunnel teardown drops everything.
    let guard = jump_conn.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    Ok(Some((channel.into_stream(), task)))
}

/// known_hosts location. `DECKTERM_KNOWN_HOSTS` overrides it (used by tests
/// and to keep deckterm's pins separate from OpenSSH's when desired).
pub fn known_hosts_path() -> PathBuf {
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

/// One known_hosts entry listed in the UI (line number is 0-based).
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub line: usize,
    pub marker: Option<String>,
    pub hosts: String,
    pub key_type: String,
    pub fingerprint: String,
}

/// Parse known_hosts into entries, computing SHA256 fingerprints when the key
/// blob is a valid OpenSSH public key.
pub fn parse_known_hosts(text: &str) -> Vec<KnownHostEntry> {
    let mut out = Vec::new();
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let first = parts.next().unwrap_or("");
        let (marker, hosts) = if first.starts_with('@') {
            (
                Some(first.to_string()),
                parts.next().unwrap_or("").to_string(),
            )
        } else {
            (None, first.to_string())
        };
        let key_type = parts.next().unwrap_or("").to_string();
        let key_b64 = parts.next().unwrap_or("");
        if hosts.is_empty() || key_type.is_empty() || key_b64.is_empty() {
            continue;
        }
        let openssh = format!("{key_type} {key_b64}");
        let fingerprint = russh::keys::PublicKey::from_openssh(&openssh)
            .map(|k| k.fingerprint(russh::keys::HashAlg::Sha256).to_string())
            .unwrap_or_else(|_| {
                let short: String = key_b64.chars().take(12).collect();
                format!("{short}…")
            });
        out.push(KnownHostEntry {
            line: line_no,
            marker,
            hosts,
            key_type,
            fingerprint,
        });
    }
    out
}

/// List entries from the active known_hosts file.
pub fn read_known_hosts() -> Result<Vec<KnownHostEntry>, String> {
    let path = known_hosts_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(parse_known_hosts(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Remove one entry (by 0-based line number) from the known_hosts file,
/// keeping comments and other entries intact.
pub fn remove_known_host_line(line_no: usize) -> Result<(), String> {
    let path = known_hosts_path();
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let kept: Vec<&str> = text
        .lines()
        .enumerate()
        .filter(|(i, _)| *i != line_no)
        .map(|(_, l)| l)
        .collect();
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    crate::fsutil::write_atomic(&path, out.as_bytes())
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

fn auto_reconnect_enabled(profile: &Profile) -> bool {
    if let Ok(v) = std::env::var("DECKTERM_AUTO_RECONNECT") {
        if v == "0" {
            return false;
        }
        if v == "1" {
            return true;
        }
    }
    profile
        .command
        .as_deref()
        .is_some_and(|c| c.contains("tmux"))
}

fn retryable_ssh_error(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_lowercase();
    if text.contains("host key changed")
        || text.contains("refused")
        || text.contains("no authentication")
        || text.contains("auth")
        || text.contains("unknown profile")
    {
        return false;
    }
    true
}

/// How a remote session should start, including its configured start
/// directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLaunch {
    /// `Some(cmd)` = exec this command; `None` = request a login shell.
    pub exec: Option<String>,
    /// Input sent to the channel right after it opens (used for Windows
    /// paths, where `pushd` works in both cmd.exe and PowerShell).
    pub initial_input: Option<String>,
}

fn shell_quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// POSIX `cd` target: keep a leading `~` or `~/` unquoted so the remote shell
/// expands it, and quote the rest.
fn posix_cd_target(dir: &str) -> String {
    let dir = dir.trim();
    if dir == "~" {
        return "~".into();
    }
    if let Some(rest) = dir.strip_prefix("~/") {
        if rest.is_empty() {
            return "~".into();
        }
        return format!("~/{}", shell_quote_posix(rest));
    }
    shell_quote_posix(dir)
}

/// Windows drive path (`C:\...`, `C:/...`) or UNC (`\\server\share`).
fn is_windows_remote_path(dir: &str) -> bool {
    let b = dir.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || dir.starts_with("\\\\")
}

/// What to do with a tmux command when a start directory is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TmuxDirInjection {
    /// Not a `tmux new-session` / `tmux new` command.
    NotTmux,
    /// The command already specifies `-c`; leave it untouched.
    AlreadySet,
    /// The command with `-c <dir>` inserted after `new-session` / `new`.
    Inserted(String),
}

/// Insert `-c <dir>` into a `tmux new-session` / `tmux new` command when it
/// does not already carry `-c`.
fn inject_tmux_c_dir(cmd: &str, quoted_dir: &str) -> TmuxDirInjection {
    let mut toks: Vec<(usize, usize)> = Vec::new();
    let mut start = None;
    for (i, ch) in cmd.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                toks.push((s, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        toks.push((s, cmd.len()));
    }
    let Some(tmux_pos) = toks.iter().position(|&(a, b)| {
        let t = &cmd[a..b];
        t == "tmux" || t.ends_with("/tmux")
    }) else {
        return TmuxDirInjection::NotTmux;
    };
    let Some(&(a, b)) = toks.get(tmux_pos + 1) else {
        return TmuxDirInjection::NotTmux;
    };
    let sub = &cmd[a..b];
    if sub != "new-session" && sub != "new" {
        return TmuxDirInjection::NotTmux;
    }
    if toks
        .iter()
        .skip(tmux_pos + 2)
        .any(|&(x, y)| &cmd[x..y] == "-c")
    {
        return TmuxDirInjection::AlreadySet;
    }
    TmuxDirInjection::Inserted(format!("{} -c {quoted_dir}{}", &cmd[..b], &cmd[b..]))
}

/// Decide how to launch the remote channel for `profile`, honouring
/// `start_dir`:
/// - POSIX + plain shell: `cd <dir> && exec "${SHELL:-/bin/sh}" -l`
/// - POSIX + tmux new/new-session: add `-c <dir>`
/// - POSIX + other command: `cd <dir> && <command>`
/// - Windows path: request the login shell and `pushd "<dir>"` (works in
///   both cmd.exe and PowerShell); explicit commands follow the `pushd`.
pub fn remote_launch(profile: &Profile) -> RemoteLaunch {
    let command = profile
        .command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let Some(dir) = profile.start_directory() else {
        return RemoteLaunch {
            exec: command.map(str::to_string),
            initial_input: None,
        };
    };
    if is_windows_remote_path(dir) {
        let input = match command {
            Some(cmd) => format!("pushd \"{dir}\"\r{cmd}\r"),
            None => format!("pushd \"{dir}\"\r"),
        };
        return RemoteLaunch {
            exec: None,
            initial_input: Some(input),
        };
    }
    let target = posix_cd_target(dir);
    match command {
        Some(cmd) => match inject_tmux_c_dir(cmd, &target) {
            TmuxDirInjection::Inserted(with_c) => RemoteLaunch {
                exec: Some(with_c),
                initial_input: None,
            },
            TmuxDirInjection::AlreadySet => RemoteLaunch {
                exec: Some(cmd.to_string()),
                initial_input: None,
            },
            TmuxDirInjection::NotTmux => RemoteLaunch {
                exec: Some(format!("cd {target} && {cmd}")),
                initial_input: None,
            },
        },
        None => RemoteLaunch {
            exec: Some(format!("cd {target} && exec \"${{SHELL:-/bin/sh}}\" -l")),
            initial_input: None,
        },
    }
}

/// Run one session to completion. Owns the SSH connection; ends when the
/// remote channel closes, the UI drops its input/resize senders, or an error
/// occurs. Sessions running a tmux command auto-reconnect with backoff while
/// the tab is still open; other sessions show `disconnected` and can be
/// reconnected from the pane toolbar.
pub async fn run(
    profile: Profile,
    id: usize,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    mut in_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize_rx: mpsc::UnboundedReceiver<(u32, u32)>,
) {
    let auto = auto_reconnect_enabled(&profile);
    let mut attempt = 0u32;
    loop {
        let result = run_inner(profile.clone(), id, &out_tx, &mut in_rx, &mut resize_rx).await;
        if in_rx.is_closed() {
            break;
        }
        let retry = auto
            && match &result {
                Ok(()) => true,
                Err(e) => retryable_ssh_error(e),
            };
        match &result {
            Ok(()) => {
                if !retry {
                    let _ = out_tx.send((id, SessionMsg::Status("disconnected".into())));
                }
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
        if !retry {
            break;
        }
        attempt = attempt.saturating_add(1);
        let delay = std::cmp::min(30, 1u64 << std::cmp::min(attempt, 5));
        let _ = out_tx.send((
            id,
            SessionMsg::Status(format!(
                "disconnected — reconnecting in {delay}s (attempt {attempt})"
            )),
        ));
        let mut waited = 0u64;
        while waited < delay * 4 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            waited += 1;
            if in_rx.is_closed() {
                let _ = out_tx.send((id, SessionMsg::Closed));
                return;
            }
        }
        // Drop keystrokes typed while disconnected rather than sending them to
        // a fresh shell after reconnect.
        while in_rx.try_recv().is_ok() {}
        let _ = out_tx.send((id, SessionMsg::Status("reconnecting".into())));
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
        keepalive_interval: Some(std::time::Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    });

    let _ = out_tx.send((id, SessionMsg::Status("connecting".into())));
    let x11 = std::env::var("DISPLAY").ok().and_then(|d| x11_endpoint(&d));
    let handler = Client {
        host: profile.host.clone(),
        port: profile.port,
        id,
        out_tx: out_tx.clone(),
        x11: x11.clone(),
    };
    let (_jump_guard, mut session) = match proxy_jump_stream(&profile, 0).await? {
        Some((stream, guard)) => (
            Some(guard),
            client::connect_stream(config, stream, handler)
                .await
                .with_context(|| {
                    format!(
                        "connecting to {}:{} via ProxyJump",
                        profile.host, profile.port
                    )
                })?,
        ),
        None => (
            None,
            client::connect(config, (profile.host.as_str(), profile.port), handler)
                .await
                .with_context(|| format!("connecting to {}:{}", profile.host, profile.port))?,
        ),
    };

    let _ = out_tx.send((id, SessionMsg::Status("authenticating".into())));
    authenticate(&mut session, &profile).await?;

    let _ = out_tx.send((id, SessionMsg::Status("opening shell".into())));
    let mut channel = session.channel_open_session().await?;

    // Initial size is corrected by the UI's first resize before any real work.
    channel
        .request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
        .await?;
    if x11.is_some() {
        let cookie = std::env::var("DECKTERM_X11_COOKIE").unwrap_or_default();
        if let Err(e) = channel
            .request_x11(true, false, "MIT-MAGIC-COOKIE-1", &cookie, 0)
            .await
        {
            let _ = out_tx.send((
                id,
                SessionMsg::Status(format!("X11 forwarding request failed: {e}")),
            ));
        }
    }
    for (k, v) in &profile.env {
        if !k.trim().is_empty() {
            channel.set_env(false, k.clone(), v.clone()).await?;
        }
    }

    let launch = remote_launch(&profile);
    match &launch.exec {
        Some(cmd) => channel.exec(true, cmd.clone()).await?,
        None => channel.request_shell(true).await?,
    }
    if let Some(input) = &launch.initial_input {
        channel.data(input.as_bytes()).await?;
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
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::certificate::{Builder, CertType};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_x11_display_endpoints() {
        assert_eq!(x11_endpoint(":0"), Some(("127.0.0.1".into(), 6000)));
        assert_eq!(
            x11_endpoint("localhost:10.0"),
            Some(("localhost".into(), 6010))
        );
        assert_eq!(
            x11_endpoint("192.168.1.5:2"),
            Some(("192.168.1.5".into(), 6002))
        );
        assert_eq!(x11_endpoint(""), None);
        assert_eq!(x11_endpoint("not-a-display"), None);
        assert_eq!(x11_endpoint(":70000"), None);
    }

    #[test]
    fn known_hosts_entries_parse_and_expose_fingerprints() {
        let text = "\
# comment
example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGZha2U=
@cert-authority *.example.com ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ==
";
        let entries = parse_known_hosts(text);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].line, 1);
        assert_eq!(entries[0].hosts, "example.com");
        assert_eq!(entries[0].key_type, "ssh-ed25519");
        assert!(entries[0].marker.is_none());
        assert!(!entries[0].fingerprint.is_empty());
        assert_eq!(entries[1].line, 2);
        assert_eq!(entries[1].marker.as_deref(), Some("@cert-authority"));
        assert_eq!(entries[1].hosts, "*.example.com");
    }

    #[test]
    fn known_hosts_patterns_and_wildcards() {
        assert!(known_host_field_matches("host.example", "host.example", 22));
        assert!(known_host_field_matches(
            "*.example,other",
            "web.example",
            22
        ));
        assert!(known_host_field_matches("host.exampl?", "host.example", 22));
        assert!(!known_host_field_matches(
            "*.prod.example",
            "host.example",
            22
        ));
        assert!(known_host_field_matches(
            "[host.example]:2222",
            "host.example",
            2222
        ));
        assert!(!known_host_field_matches(
            "host.example",
            "other.example",
            22
        ));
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

        let ca_line = format!(
            "ssh-ed25519 {}",
            ca.public_key()
                .to_openssh()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
        );
        let known = format!("@cert-authority *.example {}\n", ca_line);
        let cas = cert_authorities_in(&known, "host.example", 22);
        assert_eq!(cas.len(), 1);
        assert!(validate_host_certificate("host.example", &cert, &cas).is_ok());
        // Wrong hostname principal is rejected even with the right CA.
        assert!(validate_host_certificate("other.example", &cert, &cas).is_err());
        // CA not pinned is rejected.
        assert!(validate_host_certificate("host.example", &cert, &[]).is_err());
        // A different CA fingerprint is rejected.
        let other_ca =
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let other_fp = other_ca
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256);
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

    fn launch_profile(command: Option<&str>, start_dir: Option<&str>) -> Profile {
        Profile {
            name: "p".into(),
            host: "h".into(),
            user: "u".into(),
            port: 22,
            key: None,
            password: None,
            command: command.map(str::to_string),
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: start_dir.map(str::to_string),
        }
    }

    #[test]
    fn remote_launch_honours_start_dir_posix_tmux_and_windows() {
        // Without start_dir the profile behaves as before.
        let base = launch_profile(None, None);
        assert_eq!(
            remote_launch(&base),
            RemoteLaunch {
                exec: None,
                initial_input: None
            }
        );
        assert_eq!(
            remote_launch(&launch_profile(Some("claude"), None))
                .exec
                .as_deref(),
            Some("claude")
        );

        // POSIX plain shell: cd then re-exec the login shell.
        let l = remote_launch(&launch_profile(None, Some("/srv/my app")));
        assert_eq!(
            l.exec.as_deref(),
            Some("cd '/srv/my app' && exec \"${SHELL:-/bin/sh}\" -l")
        );
        assert!(l.initial_input.is_none());

        // Quotes in the path and `~` expansion stay shell-safe.
        let l = remote_launch(&launch_profile(None, Some("~/it's here")));
        assert_eq!(
            l.exec.as_deref(),
            Some("cd ~/'it'\\''s here' && exec \"${SHELL:-/bin/sh}\" -l")
        );
        let l = remote_launch(&launch_profile(None, Some("~")));
        assert_eq!(
            l.exec.as_deref(),
            Some("cd ~ && exec \"${SHELL:-/bin/sh}\" -l")
        );

        // Generic remote command gets a `cd` prefix.
        let l = remote_launch(&launch_profile(Some("claude"), Some("/srv/app")));
        assert_eq!(l.exec.as_deref(), Some("cd '/srv/app' && claude"));

        // tmux new-session / new get `-c <dir>` instead of a cd prefix.
        let l = remote_launch(&launch_profile(
            Some("tmux new-session -A -s dev"),
            Some("/srv/app"),
        ));
        assert_eq!(
            l.exec.as_deref(),
            Some("tmux new-session -c '/srv/app' -A -s dev")
        );
        let l = remote_launch(&launch_profile(Some("tmux new -s dev"), Some("/w")));
        assert_eq!(l.exec.as_deref(), Some("tmux new -c '/w' -s dev"));
        // An explicit `-c` in the command is left untouched.
        let l = remote_launch(&launch_profile(
            Some("tmux new-session -c /already -s dev"),
            Some("/srv/app"),
        ));
        assert_eq!(
            l.exec.as_deref(),
            Some("tmux new-session -c /already -s dev")
        );
        // Non-new tmux commands still run after cd.
        let l = remote_launch(&launch_profile(Some("tmux attach -t x"), Some("/w")));
        assert_eq!(l.exec.as_deref(), Some("cd '/w' && tmux attach -t x"));

        // Windows remote paths: request the shell and type `pushd` (works in
        // cmd.exe and PowerShell alike).
        let l = remote_launch(&launch_profile(None, Some(r"C:\Users\dev\app")));
        assert!(l.exec.is_none());
        assert_eq!(
            l.initial_input.as_deref(),
            Some("pushd \"C:\\Users\\dev\\app\"\r")
        );
        let l = remote_launch(&launch_profile(Some("claude"), Some("D:/work")));
        assert!(l.exec.is_none());
        assert_eq!(
            l.initial_input.as_deref(),
            Some("pushd \"D:/work\"\rclaude\r")
        );
        assert!(is_windows_remote_path(r"C:\x"));
        assert!(is_windows_remote_path("C:/x"));
        assert!(!is_windows_remote_path("/srv/x"));
    }
}
