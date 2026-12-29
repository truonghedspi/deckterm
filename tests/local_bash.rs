//! E2E: local session with the `bash` shell preset (Git Bash on Windows)
//! starts through ConPTY, answers the cursor query and echoes a command.
//! ConPTY is Windows-only, so skip on other platforms.

use std::num::NonZeroU16;
use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::term::QueryResponder;
use tokio::sync::mpsc;

#[tokio::test]
#[cfg(windows)]
async fn local_bash_session_echoes() {
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();

    let mut parser = vt100::Parser::new_with_callbacks(
        NonZeroU16::new(24).unwrap(),
        NonZeroU16::new(80).unwrap(),
        1000,
        QueryResponder::new(in_tx.clone()),
    );

    tokio::spawn(deckterm::pty::run(
        0,
        Some("bash".to_string()),
        out_tx,
        in_rx,
        resize_rx,
    ));

    let result = tokio::time::timeout(Duration::from_secs(12), async {
        let mut all = Vec::<u8>::new();
        let mut statuses = Vec::<String>::new();
        let mut sent = false;
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) => {
                    parser.process(&data);
                    all.extend_from_slice(&data);
                    let text = String::from_utf8_lossy(&all);
                    if !sent && !text.trim().is_empty() {
                        let _ = in_tx.send(b"echo BASH_OK\r".to_vec());
                        sent = true;
                    }
                    if text.contains("BASH_OK") && text.matches("BASH_OK").count() >= 2 {
                        // Prompt line + command echo + output; at least one
                        // occurrence after the command response is enough.
                        break;
                    }
                }
                SessionMsg::Closed => break,
                SessionMsg::Status(s) => statuses.push(s),
            }
        }
        let mut out = String::from_utf8_lossy(&all).into_owned();
        if !statuses.is_empty() {
            out.push_str(&format!(" [statuses: {}]", statuses.join(", ")));
        }
        out
    })
    .await;

    drop(in_tx);
    drop(resize_tx);

    let text = result.unwrap_or_else(|_| panic!("bash session test timed out"));
    assert!(
        text.contains("BASH_OK"),
        "bash never echoed the command; got: {text:?}"
    );
}
