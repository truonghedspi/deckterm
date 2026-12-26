//! Remote file explorer backend over SSH SFTP (russh-sftp).
//!
//! Every operation opens one authenticated SSH connection and SFTP subsystem;
//! callers invoke these from background tasks to keep the UI responsive.

use std::path::Path;

use anyhow::{Context, Result};
use russh_sftp::client::SftpSession;

use crate::config::Profile;
use crate::ssh;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
}

/// An SFTP session plus the SSH connection handle that keeps it alive.
pub struct SftpConn {
    pub sftp: SftpSession,
    _ssh: ssh::TunnelHandle,
}

/// Open an SFTP session over a fresh authenticated SSH connection.
pub async fn connect(profile: &Profile) -> Result<SftpConn> {
    if profile.local {
        anyhow::bail!("SFTP requires an SSH profile");
    }
    let session = ssh::connect_client(profile)
        .await
        .context("opening SSH connection for SFTP")?;
    let channel = session.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let stream = channel.into_stream();
    let sftp = SftpSession::new(stream)
        .await
        .map_err(|e| anyhow::anyhow!("starting SFTP subsystem: {e}"))?;
    Ok(SftpConn {
        sftp,
        _ssh: session,
    })
}

fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else if dir.is_empty() {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Normalize a POSIX-style remote path (`.`/`..` collapsed).
pub fn normalize_path(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    if abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// List one remote directory, sorted directories-first then by name.
pub async fn list(profile: &Profile, path: &str) -> Result<Vec<RemoteEntry>> {
    let conn = connect(profile).await?;
    let mut out = Vec::new();
    let dir = conn
        .sftp
        .read_dir(path.to_string())
        .await
        .with_context(|| format!("reading remote directory {path}"))?;
    for entry in dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let meta = entry.metadata();
        let ft = meta.file_type();
        out.push(RemoteEntry {
            path: join_remote(&normalize_path(path), &name),
            name,
            is_dir: ft.is_dir(),
            is_symlink: ft.is_symlink(),
            size: meta.len(),
        });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

/// Download a remote file into memory.
pub async fn read(profile: &Profile, path: &str) -> Result<Vec<u8>> {
    let conn = connect(profile).await?;
    conn.sftp.read(path.to_string())
        .await
        .map_err(|e| anyhow::anyhow!("reading remote {path}: {e}"))
}

/// Download a remote file to a local path.
pub async fn download(profile: &Profile, remote: &str, local: &Path) -> Result<u64> {
    let data = read(profile, remote).await?;
    std::fs::write(local, &data)
        .with_context(|| format!("writing local {}", local.display()))?;
    Ok(data.len() as u64)
}

/// Upload in-memory bytes to a remote file (creates or truncates).
pub async fn write(profile: &Profile, path: &str, data: &[u8]) -> Result<()> {
    let conn = connect(profile).await?;
    conn.sftp.write(path.to_string(), data)
        .await
        .map_err(|e| anyhow::anyhow!("writing remote {path}: {e}"))
}

/// Upload a local file to a remote path.
pub async fn upload(profile: &Profile, local: &Path, remote: &str) -> Result<u64> {
    let data = std::fs::read(local)
        .with_context(|| format!("reading local {}", local.display()))?;
    write(profile, remote, &data).await?;
    Ok(data.len() as u64)
}

pub async fn create_dir(profile: &Profile, path: &str) -> Result<()> {
    let conn = connect(profile).await?;
    conn.sftp.create_dir(path.to_string())
        .await
        .map_err(|e| anyhow::anyhow!("creating remote dir {path}: {e}"))
}

pub async fn remove_file(profile: &Profile, path: &str) -> Result<()> {
    let conn = connect(profile).await?;
    conn.sftp.remove_file(path.to_string())
        .await
        .map_err(|e| anyhow::anyhow!("removing remote file {path}: {e}"))
}

pub async fn remove_dir(profile: &Profile, path: &str) -> Result<()> {
    let conn = connect(profile).await?;
    conn.sftp.remove_dir(path.to_string())
        .await
        .map_err(|e| anyhow::anyhow!("removing remote dir {path}: {e}"))
}

pub async fn rename(profile: &Profile, old: &str, new: &str) -> Result<()> {
    let conn = connect(profile).await?;
    conn.sftp.rename(old.to_string(), new.to_string())
        .await
        .map_err(|e| anyhow::anyhow!("renaming remote {old} → {new}: {e}"))
}

/// Probe that a profile exposes an SFTP subsystem.
pub async fn probe(profile: &Profile) -> Result<String> {
    let conn = connect(profile).await?;
    conn.sftp.read_dir(".".to_string())
        .await
        .map(|_| "SFTP ready".to_string())
        .map_err(|e| anyhow::anyhow!("SFTP probe failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_and_normalizes_posix_paths() {
        assert_eq!(normalize_path("/a/b/../c/./d"), "/a/c/d");
        assert_eq!(normalize_path("a//b/"), "a/b");
        assert_eq!(normalize_path(".."), ".");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(join_remote("/", "etc"), "/etc");
        assert_eq!(join_remote("/home/u", "x"), "/home/u/x");
        assert_eq!(join_remote("/home/u/", "x"), "/home/u/x");
    }
}
