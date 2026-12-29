//! Regression: a session proxied through the mux daemon round-trips, i.e. the
//! ConPTY cursor-position query (`ESC[6n`) flows pty → daemon → proxy → parser
//! → QueryResponder → back, so the shell becomes interactive end-to-end.
//! The daemon spawns a local shell through ConPTY, so Windows-only.

use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::mux;
use deckterm::term::QueryResponder;
use tokio::sync::mpsc;

#[tokio::test]
#[cfg(windows)]
async fn mux_daemon_roundtrip() {
    // Unique mux auth token for this test process.
    unsafe {
        std::env::set_var("DECKTERM_MUX_TOKEN", "test-token-mux");
    }

    // Grab a likely-free port.
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    tokio::spawn(async move {
        let _ = mux::run_daemon(addr).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Unauthenticated commands are rejected by the daemon.
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (read, mut write) = stream.into_split();
        let line = serde_json::to_string(&mux::ClientMsg::List).unwrap();
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let reply = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .expect("daemon must answer unauthenticated client")
            .unwrap()
            .unwrap_or_default();
        assert!(
            reply.contains("auth required") || reply.is_empty(),
            "unexpected unauth reply: {reply}"
        );
        assert!(
            !reply.contains("\"t\":\"session\""),
            "unauth leaked session: {reply}"
        );
    }
    // Wrong token is rejected too.
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (read, mut write) = stream.into_split();
        let line = serde_json::to_string(&mux::ClientMsg::Auth {
            token: "wrong".into(),
        })
        .unwrap();
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let reply = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .expect("daemon must answer bad auth")
            .unwrap()
            .unwrap_or_default();
        assert!(
            reply.contains("auth failed") || reply.is_empty(),
            "unexpected auth reply: {reply}"
        );
    }

    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (close_tx, close_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();

    let mut parser = vt100::Parser::new_with_callbacks(
        NonZeroU16::new(24).unwrap(),
        NonZeroU16::new(80).unwrap(),
        1000,
        QueryResponder::new(in_tx.clone()),
    );

    tokio::spawn(mux::proxy_run(
        0,
        addr.to_string(),
        out_tx,
        in_rx,
        resize_rx,
        close_rx,
    ));

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut all = Vec::<u8>::new();
        let mut sent = false;
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) => {
                    parser.process(&data);
                    all.extend_from_slice(&data);
                    let text = String::from_utf8_lossy(&all);
                    if !sent && text.contains('>') {
                        let _ = in_tx.send(b"echo MUX_OK\r".to_vec());
                        sent = true;
                    }
                    if text.contains("MUX_OK") {
                        break;
                    }
                }
                SessionMsg::Closed => break,
                SessionMsg::Status(_) => {}
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    })
    .await;

    let _ = close_tx.send(());
    drop(in_tx);
    drop(resize_tx);

    let text = result.expect("mux session did not echo within 10s");
    assert!(text.contains("MUX_OK"), "no echo; got: {:?}", text);
}
