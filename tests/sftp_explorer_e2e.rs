//! Real E2E for the remote file explorer backend: real OpenSSH `sshd` with
//! `internal-sftp` inside a container (podman or docker).
//!
//! Ignored by default because it needs a container runtime. Run via
//! `scripts/e2e-sftp.sh`, or point it at any SSH host yourself:
//!
//! ```text
//! DECKTERM_E2E_HOST=127.0.0.1 DECKTERM_E2E_PORT=2223 \
//! DECKTERM_E2E_USER=ubuntu DECKTERM_E2E_PASSWORD=secret \
//! DECKTERM_KNOWN_HOSTS=target/e2e-known_hosts \
//!   cargo test --test sftp_explorer_e2e -- --ignored --nocapture
//! ```
//!
//! The always-runnable in-process variant is
//! `sftp_pool_reuses_connection_caches_and_saves_atomically` in
//! `tests/remote_tools_e2e.rs`.

use std::time::Duration;

use deckterm::config::Profile;
use deckterm::transfer;

fn e2e_profile() -> Profile {
    let host = std::env::var("DECKTERM_E2E_HOST").expect("DECKTERM_E2E_HOST not set");
    let port: u16 = std::env::var("DECKTERM_E2E_PORT")
        .unwrap_or_else(|_| "2223".into())
        .parse()
        .expect("DECKTERM_E2E_PORT must be a port number");
    let user = std::env::var("DECKTERM_E2E_USER").unwrap_or_else(|_| "ubuntu".into());
    let password = std::env::var("DECKTERM_E2E_PASSWORD").unwrap_or_else(|_| "secret".into());
    Profile {
        name: "e2e-sftp".into(),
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
    }
}

/// Full explorer flow over a real sshd: browse (cached), open, edit, atomic
/// save with permissions + mtime preserved, rename, upload/download, delete.
#[tokio::test]
#[ignore = "needs OpenSSH stand-in container (scripts/e2e-sftp.sh)"]
async fn sftp_explorer_full_flow_over_real_sshd() {
    let p = e2e_profile();
    transfer::reset_connection(&p);

    let tag = format!("dt-e2e-{}", std::process::id());
    let root = format!("/home/{}/{tag}", p.user);

    // ── 1. Browse: home listing, create a project tree, cache hit on re-list.
    let home = transfer::list_cached(&p, ".")
        .await
        .expect("list home over real sshd");
    assert!(
        !home.cache_hit,
        "first listing must come from the network, not the cache"
    );
    transfer::create_dir(&p, &root)
        .await
        .expect("create project dir");
    transfer::create_dir(&p, &format!("{root}/src"))
        .await
        .expect("create nested dir");

    let cached = transfer::list_cached(&p, ".").await.expect("re-list home");
    // create_dir invalidated the parent listing, so this is a fresh network list…
    assert!(!cached.cache_hit);
    assert!(
        cached.entries.iter().any(|e| e.name == tag && e.is_dir),
        "new dir visible: {:?}",
        cached.entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    // …and listing again is a cache hit (0 round trips).
    let hit = transfer::list_cached(&p, ".")
        .await
        .expect("cache hit list");
    assert!(hit.cache_hit, "second listing must be served from cache");
    assert_eq!(hit.entries, cached.entries);

    // ── 2. Open + edit + atomic save (the editor flow).
    let script = format!("{root}/run.sh");
    transfer::write(&p, &script, b"#!/bin/sh\necho v1\n")
        .await
        .expect("seed file");
    transfer::chmod(&p, &script, 0o755)
        .await
        .expect("chmod 755");
    let before = transfer::read(&p, &script).await.expect("read seed");
    assert_eq!(before, b"#!/bin/sh\necho v1\n");

    // Capture permission + mtime as the editor would see them before saving.
    let meta_before = transfer::metadata_snapshot(&p, &script)
        .await
        .expect("stat before save");
    assert_eq!(
        meta_before.permissions.map(|m| m & 0o7777),
        Some(0o755),
        "seed permissions must be 0755"
    );
    // Let the clock tick so a changed mtime would be observable.
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let edited = b"#!/bin/sh\necho v2 -- edited over sftp\n";
    transfer::write_atomic(&p, &script, edited)
        .await
        .expect("atomic save");
    assert_eq!(
        transfer::read(&p, &script).await.expect("read after save"),
        edited
    );
    let meta_after = transfer::metadata_snapshot(&p, &script)
        .await
        .expect("stat after save");
    assert_eq!(
        meta_after.permissions.map(|m| m & 0o7777),
        Some(0o755),
        "atomic save must preserve permissions"
    );
    if let (Some(a), Some(b)) = (meta_before.mtime, meta_after.mtime) {
        assert_eq!(a, b, "atomic save must preserve mtime");
    }
    // The temp file must be gone and the parent cache invalidated.
    let src_listing = transfer::list_cached(&p, &root)
        .await
        .expect("list project dir");
    assert!(
        !src_listing
            .entries
            .iter()
            .any(|e| e.name.contains("deckterm.tmp")),
        "no temp file left behind: {:?}",
        src_listing
            .entries
            .iter()
            .map(|e| &e.name)
            .collect::<Vec<_>>()
    );

    // ── 3. Rename + cache invalidation.
    let renamed = format!("{root}/run-v2.sh");
    transfer::rename(&p, &script, &renamed)
        .await
        .expect("rename");
    assert!(transfer::read(&p, &script).await.is_err(), "old path gone");
    let listing = transfer::list_cached(&p, &root)
        .await
        .expect("list after rename");
    let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"run-v2.sh"), "listing: {names:?}");
    assert!(!names.contains(&"run.sh"), "listing: {names:?}");

    // ── 4. Larger file round-trip (pipeline correctness over real SFTP).
    let big: Vec<u8> = (0..512 * 1024).map(|i| (i % 251) as u8).collect();
    let big_path = format!("{root}/src/blob.bin");
    transfer::write_atomic(&p, &big_path, &big)
        .await
        .expect("write 512 KB");
    let back = transfer::read(&p, &big_path).await.expect("read 512 KB");
    assert_eq!(back.len(), big.len());
    assert_eq!(back, big, "large file bytes must round-trip exactly");
    // Range read (what the read-only large-text / hex viewers use).
    let window = transfer::read_range(&p, &big_path, 100_000, 4096)
        .await
        .expect("range read over real sshd");
    assert_eq!(window.len(), 4096);
    assert_eq!(window, big[100_000..104_096], "range window must match");
    let tail = transfer::read_range(&p, &big_path, big.len() as u64 - 10, 4096)
        .await
        .expect("range read at eof");
    assert_eq!(tail, big[big.len() - 10..], "short read at end of file");

    // ── 5. Download / upload round-trip through local disk.
    let local_dir = std::env::temp_dir().join(format!("deckterm-e2e-{tag}"));
    let _ = std::fs::remove_dir_all(&local_dir);
    std::fs::create_dir_all(&local_dir).unwrap();
    let local_dl = local_dir.join("downloaded.sh");
    let n = transfer::download(&p, &renamed, &local_dl)
        .await
        .expect("download");
    assert_eq!(n, edited.len() as u64);
    assert_eq!(std::fs::read(&local_dl).unwrap(), edited);
    let local_up = local_dir.join("upload.txt");
    std::fs::write(&local_up, b"uploaded from local").unwrap();
    transfer::upload(&p, &local_up, &format!("{root}/upload.txt"))
        .await
        .expect("upload");
    assert_eq!(
        transfer::read(&p, &format!("{root}/upload.txt"))
            .await
            .expect("read uploaded"),
        b"uploaded from local"
    );

    // ── 6. Round-trip time probe works on the pooled connection.
    let rtt = transfer::rtt_ms(&p).await.expect("rtt");
    assert!(
        rtt < 2000,
        "loopback/container rtt should be small: {rtt} ms"
    );
    println!("rtt_ms = {rtt}");

    // ── 7. Delete the whole tree, verify it is gone.
    transfer::remove_file(&p, &renamed)
        .await
        .expect("rm script");
    transfer::remove_file(&p, &big_path).await.expect("rm big");
    transfer::remove_file(&p, &format!("{root}/upload.txt"))
        .await
        .expect("rm upload");
    transfer::remove_dir(&p, &format!("{root}/src"))
        .await
        .expect("rmdir src");
    transfer::remove_dir(&p, &root).await.expect("rmdir root");
    let final_listing = transfer::list_cached(&p, ".")
        .await
        .expect("list home after cleanup");
    assert!(
        !final_listing.entries.iter().any(|e| e.name == tag),
        "project dir must be gone after cleanup"
    );

    let _ = std::fs::remove_dir_all(&local_dir);
    println!("sftp explorer E2E OK (project tree {root})");
}
