//! Real EC2-stand-in E2E: OpenSSH + real tmux inside a Docker container.
//!
//! Ignored by default because it needs Docker. Run via `scripts/e2e-docker.sh`
//! (or set DECKTERM_E2E_HOST / PORT / USER / PASSWORD yourself and run
//! `cargo test --test tmux_e2e_docker -- --ignored --nocapture`).
//!
//! Always-runnable E2E coverage for the same tmux manager over real SSH lives
//! in `tests/tmux_e2e.rs` (in-process russh server simulating the EC2 host).

use std::time::Duration;

use deckterm::app::SessionMsg;
use deckterm::config::Profile;
use deckterm::{ssh, tmux};
use tokio::sync::mpsc;

#[tokio::test]
#[ignore = "needs Docker EC2 stand-in (scripts/e2e-docker.sh)"]
async fn real_tmux_over_real_sshd_in_docker() {
    let host = std::env::var("DECKTERM_E2E_HOST").expect("DECKTERM_E2E_HOST not set");
    let port: u16 = std::env::var("DECKTERM_E2E_PORT")
        .unwrap_or_else(|_| "2222".into())
        .parse()
        .expect("DECKTERM_E2E_PORT must be a port number");
    let user = std::env::var("DECKTERM_E2E_USER").unwrap_or_else(|_| "ubuntu".into());
    let password = std::env::var("DECKTERM_E2E_PASSWORD").unwrap_or_else(|_| "secret".into());
    let profile = Profile {
        name: "docker-ec2".into(),
        host,
        user,
        port,
        key: None,
        password: Some(password),
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
        environment: None,
        start_dir: None,
    };

    // List works against the real sshd + tmux (may be empty or have leftovers).
    let _ = tmux::list(&profile).await.expect("list tmux sessions");

    let name = format!("dt-e2e-{}", std::process::id());
    tmux::create(&profile, &name)
        .await
        .expect("create tmux session");
    let list = tmux::list(&profile).await.expect("list after create");
    assert!(
        list.iter().any(|s| s.name == name),
        "created session not listed: {list:?}"
    );

    // Attach: real SSH PTY session running `tmux new-session -A -s <name>`.
    let attach = tmux::attach_profile(&profile, &name).unwrap();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (rs_tx, rs_rx) = mpsc::unbounded_channel::<(u32, u32)>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(usize, SessionMsg)>();
    tokio::spawn(ssh::run(attach, 1, out_tx, in_rx, rs_rx));
    let got_output = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some((_id, msg)) = out_rx.recv().await {
            match msg {
                SessionMsg::Output(data) if !data.is_empty() => return true,
                SessionMsg::Status(st) if st.starts_with("error") => {
                    panic!("attach SSH session error: {st}");
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(got_output, "tmux attach produced no output");
    drop(in_tx);
    drop(rs_tx);

    tmux::kill(&profile, &name)
        .await
        .expect("kill tmux session");
    let list = tmux::list(&profile).await.expect("list after kill");
    assert!(
        !list.iter().any(|s| s.name == name),
        "killed session still listed: {list:?}"
    );
}
