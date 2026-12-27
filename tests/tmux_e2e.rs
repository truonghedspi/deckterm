//! End-to-end: remote tmux session manager over a real SSH connection
//! (russh client ↔ russh server acting as an EC2/tmux host stand-in).
//!
//! Exercises: host-key TOFU pinning on every exec connection, password auth,
//! `tmux list-sessions` parsing, create (incl. duplicate error), kill (incl.
//! missing error), and attaching via an SSH PTY session whose command is
//! `tmux new-session -A -s <name>`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::config::Profile;
use deckterm::{ssh, tmux};
use russh::keys::PrivateKey;
use russh::server::{self, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::sync::mpsc;

#[derive(Clone)]
struct FakeEc2 {
    sessions: Arc<Mutex<HashSet<String>>>,
}

impl server::Server for FakeEc2 {
    type Handler = FakeEc2Conn;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self::Handler {
        FakeEc2Conn {
            sessions: self.sessions.clone(),
        }
    }
}

struct FakeEc2Conn {
    sessions: Arc<Mutex<HashSet<String>>>,
}

impl FakeEc2Conn {
    fn run_fake(&self, cmd: &str) -> (String, u32) {
        if cmd.starts_with("tmux list-sessions") {
            let mut names: Vec<String> = self.sessions.lock().unwrap().iter().cloned().collect();
            names.sort();
            let lines: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, n)| format!("{n}\t{}\t0\t{}", i + 1, 1_700_000_000 + i))
                .collect();
            let mut out = lines.join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            (out, 0)
        } else if let Some(rest) = cmd.strip_prefix("tmux new-session -d -s ") {
            let name = rest.trim();
            let mut g = self.sessions.lock().unwrap();
            if g.contains(name) {
                (format!("duplicate session: {name}"), 1)
            } else {
                g.insert(name.to_string());
                (String::new(), 0)
            }
        } else if let Some(rest) = cmd.strip_prefix("tmux kill-session -t ") {
            let name = rest.trim();
            let mut g = self.sessions.lock().unwrap();
            if g.remove(name) {
                (String::new(), 0)
            } else {
                (format!("can't find session: {name}"), 1)
            }
        } else if let Some(rest) = cmd.strip_prefix("tmux new-session -A -s ") {
            let name = rest.trim();
            let mut g = self.sessions.lock().unwrap();
            g.insert(name.to_string());
            (format!("attached tmux session {name}\n"), 0)
        } else {
            (format!("unexpected remote command: {cmd}\n"), 127)
        }
    }
}

impl server::Handler for FakeEc2Conn {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        _user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        if password == "secret" {
            Ok(server::Auth::Accept)
        } else {
            Ok(server::Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = session.channel_success(channel);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data);
        let (stdout, code) = self.run_fake(cmd.trim());
        let _ = session.channel_success(channel);
        if !stdout.is_empty() {
            let _ = session.data(channel, stdout.into_bytes());
        }
        let _ = session.eof(channel);
        let _ = session.exit_status_request(channel, code);
        let _ = session.close(channel);
        Ok(())
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn profile(port: u16, password: &str) -> Profile {
    Profile {
        name: "ec2-sim".into(),
        host: "127.0.0.1".into(),
        user: "ubuntu".into(),
        port,
        key: None,
        password: Some(password.into()),
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
        environment: None,
        start_dir: None,
    }
}

#[tokio::test]
async fn remote_tmux_flow_over_real_ssh() {
    let known_hosts = std::env::temp_dir().join(format!(
        "deckterm_tmux_e2e_known_hosts_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&known_hosts);
    // SAFETY: separate test process with a single test touching this env var.
    unsafe {
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known_hosts);
    }

    let port = free_port();
    let sessions: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let config = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let mut server_state = FakeEc2 {
        sessions: sessions.clone(),
    };
    tokio::spawn(async move {
        let _ = server_state.run_on_socket(config, &socket).await;
    });

    let p = profile(port, "secret");

    // Empty list first (also pins the host key in known_hosts).
    let empty = tmux::list(&p).await.expect("list tmux sessions");
    assert!(empty.is_empty(), "unexpected tmux sessions: {empty:?}");
    assert!(
        known_hosts.exists(),
        "host key must be pinned in known_hosts on first connect"
    );

    // Validation happens before any SSH round-trip.
    assert!(tmux::create(&p, "bad name; rm -rf /").await.is_err());

    tmux::create(&p, "claude").await.expect("create claude");
    let dup = tmux::create(&p, "claude").await.unwrap_err();
    assert!(dup.contains("duplicate"), "unexpected error: {dup}");
    tmux::create(&p, "codex").await.expect("create codex");

    let list = tmux::list(&p).await.expect("list");
    let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["claude", "codex"]);
    assert_eq!(list[0].windows, 1);

    // Host-key pinning: pin a different key for another port, then connect to
    // a live server on that port — the changed key must be refused.
    {
        let other_port = free_port();
        let pinned = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        russh::keys::known_hosts::learn_known_hosts_path(
            "127.0.0.1",
            other_port,
            pinned.public_key(),
            &known_hosts,
        )
        .unwrap();
        let config2 = Arc::new(server::Config {
            keys: vec![
                PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap(),
            ],
            ..Default::default()
        });
        let socket2 = tokio::net::TcpListener::bind(("127.0.0.1", other_port))
            .await
            .unwrap();
        let mut state2 = FakeEc2 {
            sessions: sessions.clone(),
        };
        tokio::spawn(async move {
            let _ = state2.run_on_socket(config2, &socket2).await;
        });
        let err = tmux::list(&profile(other_port, "secret"))
            .await
            .expect_err("changed host key must be refused");
        // russh reports a refused known_hosts match as "Unknown server key".
        let low = err.to_lowercase();
        assert!(
            low.contains("host key") || low.contains("unknown server key"),
            "unexpected host-key error: {err}"
        );
    }

    // Attach opens a real SSH PTY session running `tmux new-session -A -s name`.
    let attach_profile = tmux::attach_profile(&p, "claude").expect("attach profile");
    assert_eq!(
        attach_profile.command.as_deref(),
        Some("tmux new-session -A -s claude")
    );
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    tokio::spawn(ssh::run(attach_profile, 7, out_tx, in_rx, resize_rx));

    let mut output = Vec::new();
    let mut got_output = false;
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) => {
                    output.extend_from_slice(&data);
                    if String::from_utf8_lossy(&output).contains("attached tmux session claude") {
                        got_output = true;
                        break;
                    }
                }
                SessionMsg::Status(st) if st.starts_with("error") => {
                    panic!("ssh session error: {st}");
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(result.is_ok(), "timed out waiting for attach output");
    assert!(
        got_output,
        "attach output missing: {:?}",
        String::from_utf8_lossy(&output)
    );
    drop(in_tx);
    drop(resize_tx);

    // Kill and verify the listing reflects it; missing kill is an error.
    tmux::kill(&p, "codex").await.expect("kill codex");
    let list = tmux::list(&p).await.expect("list after kill");
    let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["claude"]);
    let err = tmux::kill(&p, "missing").await.unwrap_err();
    assert!(err.contains("kill-session failed"), "unexpected: {err}");

    // Wrong password is rejected through the same exec path.
    let bad = profile(port, "wrong");
    assert!(tmux::list(&bad).await.is_err());

    // A local profile is rejected without touching SSH.
    let mut local = p.clone();
    local.local = true;
    assert!(tmux::list(&local).await.is_err());

    let _ = std::fs::remove_file(&known_hosts);
}
