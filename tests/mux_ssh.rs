//! End-to-end: an SSH session spawned *inside* the mux daemon (the
//! detach/reattach use case) round-trips through the proxy — daemon →
//! `ssh::run` → key exchange + auth → echo.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::config::Profile;
use deckterm::mux;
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn mux_daemon_serves_ssh_session() {
    // Unique mux auth token for this test process.
    unsafe {
        std::env::set_var("DECKTERM_MUX_TOKEN", "test-token-muxssh");
    }

    let known_hosts =
        std::env::temp_dir().join(format!("deckterm_test_known_hosts_{}", std::process::id()));
    let _ = std::fs::remove_file(&known_hosts);
    // SAFETY: this test is the only reader/writer of DECKTERM_KNOWN_HOSTS.
    unsafe {
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known_hosts);
    }

    // A local russh echo server.
    let ssh_port = free_port();
    let ssh_config = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });
    let ssh_socket = tokio::net::TcpListener::bind(("127.0.0.1", ssh_port))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = EchoServer.run_on_socket(ssh_config, &ssh_socket).await;
    });

    // A mux daemon.
    let mux_addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    tokio::spawn(async move {
        let _ = mux::run_daemon(mux_addr).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Ask the daemon to spawn an SSH session.
    let profile = Profile {
        name: "srv".into(),
        host: "127.0.0.1".into(),
        user: "tester".into(),
        port: ssh_port,
        key: None,
        password: Some("secret".into()),
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
        environment: None,
        start_dir: None,
    };
    let addr_str = mux_addr.to_string();
    let (id, name) = mux::new_session(&addr_str, Some(profile)).await.unwrap();
    assert_eq!(name, "srv");
    assert_eq!(id, 0);

    // Proxy the session and drive a round-trip.
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (close_tx, close_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    tokio::spawn(mux::proxy_run(
        id, addr_str, out_tx, in_rx, resize_rx, close_rx,
    ));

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

    let _ = close_tx.send(());
    drop(in_tx);
    drop(resize_tx);
    let _ = std::fs::remove_file(&known_hosts);

    let text = result.expect("muxed SSH session did not become interactive within 15s");
    assert!(text.contains("ping"), "no echo; got: {:?}", text);
}
