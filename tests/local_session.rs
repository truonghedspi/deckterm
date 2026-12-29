//! Regression: a local ConPTY session must answer the cursor-position query
//! (`ESC[6n`) or the shell stalls before printing its prompt — the reported
//! "can't type anything" bug. Drives the real `pty::run` + `QueryResponder`
//! + parser pipeline end-to-end.

use std::num::NonZeroU16;
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::term::QueryResponder;
use tokio::sync::mpsc;

#[tokio::test]
#[cfg(windows)]
async fn local_session_echoes_after_cursor_query() {
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();

    let mut parser = vt100::Parser::new_with_callbacks(
        NonZeroU16::new(24).unwrap(),
        NonZeroU16::new(80).unwrap(),
        1000,
        QueryResponder::new(in_tx.clone()),
    );

    tokio::spawn(deckterm::pty::run(0, None, out_tx, in_rx, resize_rx));

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut all = Vec::<u8>::new();
        let mut sent = false;
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) => {
                    // The UI path: feed output to the parser, which triggers
                    // QueryResponder to answer ESC[6n back through in_tx.
                    parser.process(&data);
                    all.extend_from_slice(&data);

                    let text = String::from_utf8_lossy(&all);
                    if !sent && text.contains('>') {
                        let _ = in_tx.send(b"echo DECKTERM_OK\r".to_vec());
                        sent = true;
                    }
                    if text.contains("DECKTERM_OK") {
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

    drop(in_tx);
    drop(resize_tx);

    let text = result.expect("session did not become interactive within 10s");
    assert!(
        text.contains("DECKTERM_OK"),
        "shell never echoed the command; got: {:?}",
        text
    );
}
