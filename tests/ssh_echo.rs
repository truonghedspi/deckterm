//! Regression: the SSH client round-trips against a real local russh server —
//! key exchange, host-key TOFU pinning, password auth, PTY + shell, and byte
//! echo — the one path that can't be exercised without a live EC2 instance.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::config::Profile;
use deckterm::ssh;
use russh::keys::PrivateKey;
use russh::server::{self, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::sync::mpsc;

#[derive(Clone)]
struct EchoServer;

impl server::Server for EchoServer {
    type Handler = Self;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self {
        EchoServer
    }
}

impl server::Handler for EchoServer {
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

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.data(channel, data.to_vec())?;
        Ok(())
    }
}

#[tokio::test]
async fn ssh_client_roundtrip_against_local_server() {
    // Isolate host-key pinning from the user's real known_hosts.
    let known_hosts =
        std::env::temp_dir().join(format!("deckterm_test_known_hosts_{}", std::process::id()));
    let _ = std::fs::remove_file(&known_hosts);
    // SAFETY: this test is the only reader/writer of DECKTERM_KNOWN_HOSTS and
    // runs in its own process, so no concurrent set_var/get_var race.
    unsafe {
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known_hosts);
    }

    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };

    let config = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    // Run the server for the lifetime of the test (the runtime aborts it on
    // shutdown, so no graceful-stop plumbing is needed here).
    tokio::spawn(async move {
        let _ = EchoServer.run_on_socket(config, &socket).await;
    });

    let profile = Profile {
        name: "test".into(),
        host: "127.0.0.1".into(),
        user: "tester".into(),
        port,
        key: None,
        password: Some("secret".into()),
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
        environment: None,
        start_dir: None,
    };

    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    tokio::spawn(ssh::run(profile, 0, out_tx, in_rx, resize_rx));

    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let mut all = Vec::<u8>::new();
        let mut sent = false;
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) => {
                    all.extend_from_slice(&data);
                    if String::from_utf8_lossy(&all).contains("ping") {
                        break;
                    }
                }
                SessionMsg::Status(s) => {
                    if s == "running" && !sent {
                        let _ = in_tx.send(b"ping\r".to_vec());
                        sent = true;
                    } else if s.starts_with("error") {
                        break;
                    }
                }
                SessionMsg::Closed => break,
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    })
    .await;

    drop(in_tx);
    drop(resize_tx);

    let text = result.expect("SSH session did not become interactive within 15s");
    assert!(text.contains("ping"), "no echo; got: {:?}", text);

    // Host-key TOFU must have recorded the server key.
    let recorded = std::fs::read_to_string(&known_hosts).unwrap_or_default();
    let _ = std::fs::remove_file(&known_hosts);
    assert!(
        recorded.contains("[127.0.0.1]:"),
        "known_hosts not written: {recorded:?}"
    );
}
