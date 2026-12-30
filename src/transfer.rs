//! Remote file explorer backend over SSH SFTP (russh-sftp).
//!
//! Every profile shares one persistent authenticated SSH connection (and its
//! SFTP subsystem) through a process-wide [`SftpPool`]. Opening a connection
//! costs a full handshake + auth, so the pool keeps it alive with the client's
//! keepalive, reconnects transparently when an operation hits a dead session,
//! and caches directory listings that are invalidated by any write through
//! this module.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use tokio::sync::Mutex as AsyncMutex;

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

// ─────────────────────────── Connection pool ───────────────────────────

/// Pool key: one persistent connection per user@host:port (plus key path so
/// profiles with different credentials never share a session).
fn profile_key(profile: &Profile) -> String {
    format!(
        "{}@{}:{}:{}",
        profile.user,
        profile.host,
        profile.port,
        profile
            .key
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    )
}

/// A pooled connection slot: the live session (replaced on reconnect) plus the
/// directory cache for that connection.
struct PooledConn {
    conn: AsyncMutex<Option<Arc<SftpConn>>>,
    /// Serialises reconnect attempts so concurrent callers share one dial.
    connect_lock: AsyncMutex<()>,
    cache: StdMutex<HashMap<String, Vec<RemoteEntry>>>,
    last_rtt_ms: StdMutex<Option<u64>>,
    /// Absolute remote home directory resolved once per connection
    /// (`realpath(".")`), used to canonicalise cache keys so `"."` and
    /// `"/home/user"` invalidate each other.
    home: StdMutex<Option<String>>,
}

impl PooledConn {
    fn new() -> Self {
        Self {
            conn: AsyncMutex::new(None),
            connect_lock: AsyncMutex::new(()),
            cache: StdMutex::new(HashMap::new()),
            last_rtt_ms: StdMutex::new(None),
            home: StdMutex::new(None),
        }
    }

    async fn get(&self, profile: &Profile) -> Result<Arc<SftpConn>> {
        {
            let guard = self.conn.lock().await;
            if let Some(conn) = guard.as_ref() {
                return Ok(conn.clone());
            }
        }
        let _dial = self.connect_lock.lock().await;
        {
            let guard = self.conn.lock().await;
            if let Some(conn) = guard.as_ref() {
                return Ok(conn.clone());
            }
        }
        let fresh = Arc::new(connect(profile).await?);
        if let Ok(abs) = fresh.sftp.canonicalize(".").await {
            let abs = abs.to_string();
            if abs.starts_with('/') {
                if let Ok(mut home) = self.home.lock() {
                    *home = Some(abs.trim_end_matches('/').to_string());
                }
            }
        }
        *self.conn.lock().await = Some(fresh.clone());
        Ok(fresh)
    }

    /// Drop `stale` if it is still the live connection (another caller may have
    /// reconnected first).
    async fn drop_if_current(&self, stale: &Arc<SftpConn>) {
        let mut guard = self.conn.lock().await;
        if guard.as_ref().is_some_and(|c| Arc::ptr_eq(c, stale)) {
            *guard = None;
        }
    }

    /// Canonical cache key: relative paths are resolved against the connection's
    /// absolute home so `"."`, `"src"` and `"/home/u"`, `"/home/u/src"` share
    /// one cache entry. Falls back to the normalized path when the server did
    /// not report an absolute home.
    fn canonical_key(&self, path: &str) -> String {
        let norm = normalize_path(path);
        if norm.starts_with('/') {
            return norm;
        }
        let home = self.home.lock().ok().and_then(|h| h.clone());
        match home {
            Some(h) if h.starts_with('/') => {
                if norm == "." {
                    h
                } else {
                    format!("{h}/{norm}")
                }
            }
            _ => norm,
        }
    }

    fn cache_get(&self, path: &str) -> Option<Vec<RemoteEntry>> {
        let key = self.canonical_key(path);
        self.cache.lock().ok()?.get(&key).cloned()
    }

    fn cache_put(&self, path: &str, entries: Vec<RemoteEntry>) {
        let key = self.canonical_key(path);
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, entries);
        }
    }

    fn cache_invalidate(&self, path: &str) {
        let key = self.canonical_key(path);
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(&key);
        }
    }

    fn cache_clear(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    fn cache_len(&self) -> usize {
        self.cache.lock().map(|c| c.len()).unwrap_or(0)
    }
}

/// Process-wide pool of persistent SFTP connections, keyed by profile.
struct SftpPool {
    conns: StdMutex<HashMap<String, Arc<PooledConn>>>,
}

fn pool() -> &'static SftpPool {
    static POOL: OnceLock<SftpPool> = OnceLock::new();
    POOL.get_or_init(|| SftpPool {
        conns: StdMutex::new(HashMap::new()),
    })
}

impl SftpPool {
    fn slot(&self, profile: &Profile) -> Arc<PooledConn> {
        let key = profile_key(profile);
        if let Ok(mut conns) = self.conns.lock() {
            if let Some(slot) = conns.get(&key) {
                return slot.clone();
            }
            let slot = Arc::new(PooledConn::new());
            conns.insert(key, slot.clone());
            return slot;
        }
        Arc::new(PooledConn::new())
    }

    fn get(&self, profile: &Profile) -> Option<Arc<PooledConn>> {
        let key = profile_key(profile);
        self.conns.lock().ok()?.get(&key).cloned()
    }
}

/// True when the error means the session/transport died and a reconnect can
/// fix it (as opposed to a protocol status like "permission denied").
fn is_disconnect(err: &SftpError) -> bool {
    match err {
        SftpError::IO(_) | SftpError::Timeout | SftpError::UnexpectedPacket => true,
        SftpError::UnexpectedBehavior(msg) => {
            // russh-sftp reports a closed channel/stream as an unexpected-behaviour
            // or send error; treat transport-level messages as disconnects.
            let lower = msg.to_lowercase();
            lower.contains("send") || lower.contains("closed") || lower.contains("eof")
        }
        SftpError::Limited(_) => false,
        SftpError::Status(status) => matches!(
            status.status_code,
            StatusCode::NoConnection | StatusCode::ConnectionLost
        ),
    }
}

/// Run `op` on the pooled connection; if it fails because the connection died,
/// drop the stale session, reconnect once and retry.
async fn with_retry<T, F, Fut>(profile: &Profile, op: F) -> Result<T>
where
    F: Fn(Arc<SftpConn>) -> Fut,
    Fut: Future<Output = std::result::Result<T, SftpError>>,
{
    let slot = pool().slot(profile);
    let conn = slot.get(profile).await?;
    match op(conn.clone()).await {
        Ok(value) => Ok(value),
        Err(err) if is_disconnect(&err) => {
            slot.drop_if_current(&conn).await;
            let fresh = slot.get(profile).await?;
            op(fresh).await.map_err(anyhow::Error::new)
        }
        Err(err) => Err(anyhow::Error::new(err)),
    }
}

fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else if dir.is_empty() {
        format!("/{name}")
    } else if dir == "." {
        name.to_string()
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

/// Parent directory of a normalized remote path (`"."` stays `"."`, `"/"` stays).
pub fn parent_path(path: &str) -> String {
    let norm = normalize_path(path);
    if norm == "/" || norm == "." {
        return norm;
    }
    match norm.rsplit_once('/') {
        Some(("", _)) => "/".into(),
        Some((parent, _)) if parent.is_empty() => "/".into(),
        Some((parent, _)) => parent.to_string(),
        None => ".".into(),
    }
}

async fn list_dir_raw(
    sftp: &SftpSession,
    path: &str,
) -> std::result::Result<Vec<RemoteEntry>, SftpError> {
    let dir = sftp.read_dir(path.to_string()).await?;
    let base = normalize_path(path);
    let mut out = Vec::new();
    for entry in dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let meta = entry.metadata();
        let ft = meta.file_type();
        out.push(RemoteEntry {
            path: join_remote(&base, &name),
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

/// List one remote directory, sorted directories-first then by name. The
/// result is stored in the connection's directory cache.
pub async fn list(profile: &Profile, path: &str) -> Result<Vec<RemoteEntry>> {
    let key = normalize_path(path);
    let lookup = path.to_string();
    let entries = with_retry(profile, move |conn| {
        let lookup = lookup.clone();
        async move { list_dir_raw(&conn.sftp, &lookup).await }
    })
    .await
    .with_context(|| format!("reading remote directory {path}"))?;
    pool().slot(profile).cache_put(&key, entries.clone());
    Ok(entries)
}

/// Result of [`list_cached`]: the entries plus whether they came from cache.
#[derive(Debug, Clone)]
pub struct CachedList {
    pub entries: Vec<RemoteEntry>,
    pub cache_hit: bool,
}

/// List a directory, returning the cached listing when available. Only a
/// cache miss touches the network.
pub async fn list_cached(profile: &Profile, path: &str) -> Result<CachedList> {
    let key = normalize_path(path);
    if let Some(entries) = pool().slot(profile).cache_get(&key) {
        return Ok(CachedList {
            entries,
            cache_hit: true,
        });
    }
    let entries = list(profile, path).await?;
    Ok(CachedList {
        entries,
        cache_hit: false,
    })
}

/// Drop the cached listing for one directory (after a mutation inside it).
pub fn invalidate_dir(profile: &Profile, dir: &str) {
    if let Some(slot) = pool().get(profile) {
        slot.cache_invalidate(&normalize_path(dir));
    }
}

/// Drop every cached listing for this profile (manual refresh).
pub fn invalidate_all(profile: &Profile) {
    if let Some(slot) = pool().get(profile) {
        slot.cache_clear();
    }
}

/// Number of directories currently cached for this profile.
pub fn cached_dir_count(profile: &Profile) -> usize {
    pool().get(profile).map(|s| s.cache_len()).unwrap_or(0)
}

/// Drop the cached connection (closing it) and listings for one profile.
/// The next operation dials a fresh connection.
pub fn reset_connection(profile: &Profile) {
    let key = profile_key(profile);
    let slot = pool()
        .conns
        .lock()
        .ok()
        .and_then(|mut conns| conns.remove(&key));
    if let Some(slot) = slot {
        slot.cache_clear();
        if let Ok(mut conn) = slot.conn.try_lock() {
            *conn = None;
        }
    }
}

/// Drop every pooled connection and cache (tests, config reload).
pub fn reset_pool() {
    if let Ok(mut conns) = pool().conns.lock() {
        for (_, slot) in conns.drain() {
            slot.cache_clear();
        }
    }
}

/// Round-trip time of a `stat` on the pooled connection, in milliseconds.
/// Also updates the last measured value.
pub async fn rtt_ms(profile: &Profile) -> Result<u64> {
    let started = Instant::now();
    with_retry(profile, |conn| async move {
        conn.sftp.metadata(".".to_string()).await.map(|_| ())
    })
    .await
    .context("measuring SFTP round-trip time")?;
    let ms = started.elapsed().as_millis() as u64;
    if let Some(slot) = pool().get(profile) {
        if let Ok(mut last) = slot.last_rtt_ms.lock() {
            *last = Some(ms);
        }
    }
    Ok(ms)
}

/// Permission + mtime + size snapshot of a remote file (used by the editor's
/// preserve-on-save flow and by tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteStat {
    pub permissions: Option<u32>,
    pub mtime: Option<u32>,
    pub size: u64,
}

/// Stat a remote path on the pooled connection.
pub async fn metadata_snapshot(profile: &Profile, path: &str) -> Result<RemoteStat> {
    let lookup = path.to_string();
    let meta = with_retry(profile, move |conn| {
        let lookup = lookup.clone();
        async move { conn.sftp.metadata(lookup).await }
    })
    .await
    .with_context(|| format!("stat remote {path}"))?;
    Ok(RemoteStat {
        permissions: meta.permissions,
        mtime: meta.mtime,
        size: meta.len(),
    })
}

/// Last measured round-trip time for this profile, if any.
pub fn last_rtt_ms(profile: &Profile) -> Option<u64> {
    pool()
        .get(profile)?
        .last_rtt_ms
        .lock()
        .ok()
        .and_then(|v| *v)
}

/// Download a remote file into memory.
pub async fn read(profile: &Profile, path: &str) -> Result<Vec<u8>> {
    let lookup = path.to_string();
    with_retry(profile, move |conn| {
        let lookup = lookup.clone();
        async move { conn.sftp.read(lookup).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("reading remote {path}: {e}"))
}

/// Read up to `len` bytes starting at `offset` without loading the whole file
/// (used by the read-only viewers for large and binary files).
pub async fn read_range(profile: &Profile, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let lookup = path.to_string();
    let data = with_retry(profile, move |conn| {
        let lookup = lookup.clone();
        async move {
            let mut file = conn.sftp.open(lookup).await?;
            if offset > 0 {
                file.seek(std::io::SeekFrom::Start(offset)).await?;
            }
            let mut buf = vec![0u8; len as usize];
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = file.read(&mut buf[filled..]).await?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            let _ = file.close().await;
            buf.truncate(filled);
            Ok(buf)
        }
    })
    .await
    .with_context(|| format!("reading {len} bytes at {offset} of {path}"))?;
    Ok(data)
}

/// Download a remote file to a local path.
pub async fn download(profile: &Profile, remote: &str, local: &Path) -> Result<u64> {
    let data = read(profile, remote).await?;
    std::fs::write(local, &data).with_context(|| format!("writing local {}", local.display()))?;
    Ok(data.len() as u64)
}

/// Upload in-memory bytes to a remote file (creates or truncates).
pub async fn write(profile: &Profile, path: &str, data: &[u8]) -> Result<()> {
    let target = path.to_string();
    let body = data.to_vec();
    with_retry(profile, move |conn| {
        let target = target.clone();
        let body = body.clone();
        async move { conn.sftp.write(target, &body).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("writing remote {path}: {e}"))?;
    invalidate_dir(profile, &parent_path(path));
    Ok(())
}

/// Write a remote file atomically: write a sibling `.deckterm.tmp` file, then
/// rename it over the target. Existing permissions and mtime are preserved.
pub async fn write_atomic(profile: &Profile, path: &str, data: &[u8]) -> Result<()> {
    let target = normalize_path(path);
    let tmp = format!("{target}.deckterm.tmp");

    // Capture the previous attributes so permissions + mtime survive the swap.
    let prior = {
        let lookup = target.clone();
        with_retry(profile, move |conn| {
            let lookup = lookup.clone();
            async move { conn.sftp.metadata(lookup).await }
        })
        .await
        .ok()
    };

    {
        let tmp_path = tmp.clone();
        let body = data.to_vec();
        with_retry(profile, move |conn| {
            let tmp_path = tmp_path.clone();
            let body = body.clone();
            async move { conn.sftp.write(tmp_path, &body).await }
        })
        .await
        .with_context(|| format!("writing temporary file {tmp}"))?;
    }

    {
        let from = tmp.clone();
        let to = target.clone();
        with_retry(profile, move |conn| {
            let from = from.clone();
            let to = to.clone();
            async move {
                // posix-rename atomically replaces an existing destination;
                // plain rename is the fallback for servers without the extension.
                match conn.sftp.posix_rename(from.clone(), to.clone()).await {
                    Ok(true) => Ok(()),
                    Ok(false) => conn.sftp.rename(from, to).await,
                    Err(err) => Err(err),
                }
            }
        })
        .await
        .with_context(|| format!("renaming {tmp} → {target}"))?;
    }

    if let Some(prior) = prior {
        // Only permissions + mtime: copying `size` would truncate the new body.
        let mut attrs = FileAttributes::empty();
        attrs.permissions = prior.permissions;
        attrs.mtime = prior.mtime;
        if attrs.permissions.is_some() || attrs.mtime.is_some() {
            let to = target.clone();
            let _ = with_retry(profile, move |conn| {
                let to = to.clone();
                let attrs = attrs.clone();
                async move { conn.sftp.set_metadata(to, attrs).await }
            })
            .await;
        }
    }

    invalidate_dir(profile, &parent_path(&target));
    Ok(())
}

/// Upload a local file to a remote path.
pub async fn upload(profile: &Profile, local: &Path, remote: &str) -> Result<u64> {
    let data =
        std::fs::read(local).with_context(|| format!("reading local {}", local.display()))?;
    write(profile, remote, &data).await?;
    Ok(data.len() as u64)
}

pub async fn create_dir(profile: &Profile, path: &str) -> Result<()> {
    let target = path.to_string();
    with_retry(profile, move |conn| {
        let target = target.clone();
        async move { conn.sftp.create_dir(target).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("creating remote dir {path}: {e}"))?;
    invalidate_dir(profile, &parent_path(path));
    Ok(())
}

pub async fn remove_file(profile: &Profile, path: &str) -> Result<()> {
    let target = path.to_string();
    with_retry(profile, move |conn| {
        let target = target.clone();
        async move { conn.sftp.remove_file(target).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("removing remote file {path}: {e}"))?;
    invalidate_dir(profile, &parent_path(path));
    Ok(())
}

pub async fn remove_dir(profile: &Profile, path: &str) -> Result<()> {
    let target = path.to_string();
    with_retry(profile, move |conn| {
        let target = target.clone();
        async move { conn.sftp.remove_dir(target).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("removing remote dir {path}: {e}"))?;
    invalidate_dir(profile, &parent_path(path));
    invalidate_dir(profile, path);
    Ok(())
}

pub async fn rename(profile: &Profile, old: &str, new: &str) -> Result<()> {
    let from = old.to_string();
    let to = new.to_string();
    with_retry(profile, move |conn| {
        let from = from.clone();
        let to = to.clone();
        async move { conn.sftp.rename(from, to).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("renaming remote {old} → {new}: {e}"))?;
    invalidate_dir(profile, &parent_path(old));
    invalidate_dir(profile, &parent_path(new));
    if normalize_path(old) != normalize_path(new) {
        invalidate_dir(profile, old);
    }
    Ok(())
}

/// Recursively upload a local directory (or single file) to a remote path.
/// Existing directories are reused; files are overwritten. Returns bytes sent.
pub async fn upload_dir(profile: &Profile, local: &Path, remote: &str) -> Result<u64> {
    upload_dir_progress(profile, local, remote, |_, _| {}).await
}

pub async fn upload_dir_progress<F: FnMut(u64, u64)>(
    profile: &Profile,
    local: &Path,
    remote: &str,
    mut progress: F,
) -> Result<u64> {
    let conn = pool().slot(profile).get(profile).await?;
    let remote_root = normalize_path(remote);
    let mut dirs: Vec<(std::path::PathBuf, String)> =
        vec![(local.to_path_buf(), remote_root.clone())];
    let mut remote_dirs: Vec<String> = vec![remote_root];
    let mut files: Vec<(std::path::PathBuf, String, u64)> = Vec::new();
    while let Some((src, dst)) = dirs.pop() {
        let rd = std::fs::read_dir(&src)
            .with_context(|| format!("reading local directory {}", src.display()))?;
        for entry in rd {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = entry.path();
            let target = join_remote(&dst, &name);
            let meta = entry.metadata()?;
            if meta.is_dir() {
                remote_dirs.push(target.clone());
                dirs.push((child, target));
            } else if meta.is_file() {
                files.push((child, target, meta.len()));
            }
        }
    }
    remote_dirs.sort_by_key(|p| p.matches('/').count());
    for d in remote_dirs {
        let _ = conn.sftp.create_dir(d.clone()).await;
    }
    let total: u64 = files.iter().map(|(_, _, n)| *n).sum();
    let mut done = 0u64;
    progress(0, total);
    for (src, target, len) in files {
        let data =
            std::fs::read(&src).with_context(|| format!("reading local {}", src.display()))?;
        conn.sftp
            .write(target.clone(), &data)
            .await
            .map_err(|e| anyhow::anyhow!("writing remote {target}: {e}"))?;
        done += len;
        progress(done, total);
    }
    invalidate_all(profile);
    Ok(total)
}

/// Recursively download a remote directory into a local directory.
pub async fn download_dir(profile: &Profile, remote: &str, local: &Path) -> Result<u64> {
    download_dir_progress(profile, remote, local, |_, _| {}).await
}

pub async fn download_dir_progress<F: FnMut(u64, u64)>(
    profile: &Profile,
    remote: &str,
    local: &Path,
    mut progress: F,
) -> Result<u64> {
    let conn = pool().slot(profile).get(profile).await?;
    let root = normalize_path(remote);
    std::fs::create_dir_all(local)
        .with_context(|| format!("creating local directory {}", local.display()))?;
    let mut dirs: Vec<(String, std::path::PathBuf)> = vec![(root, local.to_path_buf())];
    let mut files: Vec<(String, std::path::PathBuf, u64)> = Vec::new();
    while let Some((rdir, ldir)) = dirs.pop() {
        std::fs::create_dir_all(&ldir)
            .with_context(|| format!("creating local directory {}", ldir.display()))?;
        let dir = conn
            .sftp
            .read_dir(rdir.clone())
            .await
            .with_context(|| format!("reading remote directory {rdir}"))?;
        for entry in dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let rpath = join_remote(&rdir, &name);
            let lpath = ldir.join(&name);
            let meta = entry.metadata();
            let ft = meta.file_type();
            if ft.is_dir() {
                dirs.push((rpath, lpath));
            } else {
                files.push((rpath, lpath, meta.len()));
            }
        }
    }
    let total: u64 = files.iter().map(|(_, _, n)| *n).sum();
    let mut done = 0u64;
    progress(0, total);
    for (rpath, lpath, len) in files {
        let data = conn
            .sftp
            .read(rpath.clone())
            .await
            .map_err(|e| anyhow::anyhow!("reading remote {rpath}: {e}"))?;
        std::fs::write(&lpath, &data)
            .with_context(|| format!("writing local {}", lpath.display()))?;
        done += len;
        progress(done, total);
    }
    Ok(total)
}

/// Change POSIX permissions (e.g. `0o755`) of a remote file or directory.
pub async fn chmod(profile: &Profile, path: &str, mode: u32) -> Result<()> {
    if mode > 0o7777 {
        anyhow::bail!("permissions must be octal 0000-7777");
    }
    let lookup = path.to_string();
    with_retry(profile, move |conn| {
        let lookup = lookup.clone();
        async move { conn.sftp.metadata(lookup).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("stat remote {path}: {e}"))?;
    // Only permissions: never send back the file's current size.
    let mut attrs = FileAttributes::empty();
    attrs.permissions = Some(mode);
    let target = path.to_string();
    with_retry(profile, move |conn| {
        let target = target.clone();
        let attrs = attrs.clone();
        async move { conn.sftp.set_metadata(target, attrs).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("chmod remote {path}: {e}"))?;
    invalidate_dir(profile, &parent_path(path));
    Ok(())
}

/// Create a remote symlink at `link_path` pointing to `target`.
pub async fn create_symlink(profile: &Profile, link_path: &str, target: &str) -> Result<()> {
    let link = link_path.to_string();
    let dest = target.to_string();
    with_retry(profile, move |conn| {
        let link = link.clone();
        let dest = dest.clone();
        async move { conn.sftp.symlink(link, dest).await }
    })
    .await
    .map_err(|e| anyhow::anyhow!("symlink {link_path} -> {target}: {e}"))?;
    invalidate_dir(profile, &parent_path(link_path));
    Ok(())
}

/// Parse an octal chmod mode like `755` or `0644`.
pub fn parse_mode(text: &str) -> Result<u32, String> {
    let t = text.trim();
    if t.is_empty() || t.len() > 4 || !t.chars().all(|c| ('0'..='7').contains(&c)) {
        return Err("use an octal mode like 755 or 0644".into());
    }
    u32::from_str_radix(t, 8).map_err(|_| "invalid octal mode".to_string())
}

/// Local recursive copy used to prepare upload fixtures/tests.
pub fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Probe that a profile exposes an SFTP subsystem.
pub async fn probe(profile: &Profile) -> Result<String> {
    let conn = pool().slot(profile).get(profile).await?;
    conn.sftp
        .read_dir(".".to_string())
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
        assert_eq!(join_remote(".", "src"), "src");
        assert_eq!(parse_mode("755").unwrap(), 0o755);
        assert_eq!(parse_mode("0644").unwrap(), 0o644);
        assert!(parse_mode("888").is_err());
        assert!(parse_mode("").is_err());
        assert!(parse_mode("75555").is_err());
    }

    #[test]
    fn parent_paths_cover_home_and_absolute_roots() {
        assert_eq!(parent_path("src/main.rs"), "src");
        assert_eq!(parent_path("src"), ".");
        assert_eq!(parent_path("."), ".");
        assert_eq!(parent_path("/"), "/");
        assert_eq!(parent_path("/etc/hosts"), "/etc");
        assert_eq!(parent_path("/etc"), "/");
        assert_eq!(parent_path("./a/../b/c.txt"), "b");
    }
}
