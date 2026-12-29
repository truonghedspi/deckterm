//! Mux daemon scrollback retention: a reattaching UI receives the buffered
//! output of a session that kept running while detached. The daemon spawns a
//! local shell through ConPTY, so Windows-only.

use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::mux;
use tokio::sync::mpsc;

#[tokio::test]
#[cfg(windows)]
async fn mux_attach_replays_scrollback() {
    // Unique mux auth token for this test process.
    unsafe {
        std::env::set_var("DECKTERM_MUX_TOKEN", "test-token-replay");
    }

    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let addr = format!("127.0.0.1:{port}");
    let daemon_addr = addr.clone();
    tokio::spawn(async move {
        let _ = mux::run_daemon(daemon_addr.parse().unwrap()).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (id, _name) = mux::new_session(&addr, None).await.unwrap();

    // First attachment: run a command and see it echoed.
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (_close_tx, close_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    tokio::spawn(mux::proxy_run(
        id,
        addr.clone(),
        out_tx,
        in_rx,
        resize_rx,
        close_rx,
    ));
    let first = tokio::time::timeout(Duration::from_secs(10), async {
        let mut all = String::new();
        let mut sent = false;
        while let Some((_id, msg)) = out_rx.recv().await {
            if let SessionMsg::Output(data) = msg {
                let t = String::from_utf8_lossy(&data);
                all.push_str(&t);
                if all.contains("\x1b[6n") {
                    let _ = in_tx.send(b"\x1b[1;1R".to_vec());
                }
                if !sent && all.contains('>') {
                    let _ = in_tx.send(b"echo RETAIN_ME\r".to_vec());
                    sent = true;
                }
                if sent && all.contains("RETAIN_ME") && all.matches("RETAIN_ME").count() >= 2 {
                    break;
                }
            }
        }
        all
    })
    .await
    .expect("first attach did not echo");
    assert!(first.contains("RETAIN_ME"));
    // Detach by dropping input/resize senders (no Close is sent).
    drop(in_tx);
    drop(resize_tx);
    drop(out_rx);
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Second attachment: no input sent — buffered output must be replayed.
    let (_in2, in_rx2) = mpsc::unbounded_channel();
    let (_resize2, resize_rx2) = mpsc::unbounded_channel();
    let (_close2, close_rx2) = mpsc::unbounded_channel();
    let (out_tx2, mut out_rx2) = mpsc::unbounded_channel();
    tokio::spawn(mux::proxy_run(
        id,
        addr.clone(),
        out_tx2,
        in_rx2,
        resize_rx2,
        close_rx2,
    ));
    let replay = tokio::time::timeout(Duration::from_secs(10), async {
        let mut all = String::new();
        while let Some((_id, msg)) = out_rx2.recv().await {
            if let SessionMsg::Output(data) = msg {
                all.push_str(&String::from_utf8_lossy(&data));
                if all.contains("RETAIN_ME") {
                    break;
                }
            }
        }
        all
    })
    .await
    .expect("reattach did not replay scrollback");
    assert!(
        replay.contains("RETAIN_ME"),
        "replay missing command output: {replay:?}"
    );
}
