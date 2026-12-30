//! E2E for remote tools over real SSH connections (russh client ↔ russh
//! server stand-in): SFTP file explorer, local + SOCKS5 tunnels, remote
//! monitoring, and Claude/Codex agent manager (worktree + tmux + approvals).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckterm::agent;
use deckterm::config::Profile;
use deckterm::ec2;
use deckterm::monitor;
use deckterm::ssh;
use deckterm::transfer;
use deckterm::tunnel::{self, TunnelConfig, TunnelKind};
use russh::keys::PrivateKey;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, FileMode, Handle, Name, OpenFlags, SftpHandle, SftpString,
    Status, StatusCode, Version,
};
use russh_sftp::server::Handler as SftpHandler;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
struct FakeRemote {
    sessions: Arc<Mutex<HashSet<String>>>,
    sftp_root: PathBuf,
    echo_addr: SocketAddr,
    /// Number of TCP/SSH connections accepted (pool reuse assertions).
    conns: Arc<AtomicUsize>,
}

impl server::Server for FakeRemote {
    type Handler = FakeConn;
    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self::Handler {
        self.conns.fetch_add(1, Ordering::SeqCst);
        FakeConn {
            sessions: self.sessions.clone(),
            sftp_root: self.sftp_root.clone(),
            echo_addr: self.echo_addr,
            channels: Arc::new(AsyncMutex::new(HashMap::new())),
        }
    }
}

struct FakeConn {
    sessions: Arc<Mutex<HashSet<String>>>,
    sftp_root: PathBuf,
    echo_addr: SocketAddr,
    channels: Arc<AsyncMutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl FakeConn {
    fn run_cmd(&self, cmd: &str) -> (String, u32) {
        if !cmd.contains("@@")
            && let Some(rest) = cmd.strip_prefix("echo ")
        {
            return (format!("{rest}\n"), 0);
        }
        if cmd.contains("@@CPU") {
            return (
                "@@CPU\ncpu  100 0 50 850 0 0 0 0 0 0\n@@MEM\nMemTotal: 1000 kB\nMemAvailable: 500 kB\n@@DISK\n/dev/root 10000 4000 6000 40% /\n@@LOAD\n0.50 0.25 0.10 1/100 123\n@@PS\n  42 node 12.5 3.0\n".into(),
                0,
            );
        }
        if cmd.contains("tmux list-sessions") {
            let mut names: Vec<String> = self.sessions.lock().unwrap().iter().cloned().collect();
            names.sort();
            let out = names
                .iter()
                .enumerate()
                .map(|(i, n)| format!("{n}\t1\t0\t{}\n", 1_700_000_000 + i))
                .collect::<String>();
            return (out, 0);
        }
        if cmd.contains("tmux capture-pane") {
            return (
                "working on tests\nDo you want to allow this command?\n  npm test\n  1. Yes\nTotal tokens: 1,250 input, 340 output\nTotal cost: $0.0142\n".into(),
                0,
            );
        }
        if cmd.contains("worktree list --porcelain") {
            return (
                "worktree /srv/app\nHEAD aaaa\nbranch refs/heads/main\n\nworktree /srv/app-worktrees/feat-1\nHEAD bbbb\nbranch refs/heads/agent-claude-feat-1\n\n".into(),
                0,
            );
        }
        if cmd.contains("worktree remove") {
            if cmd.contains("/srv/app-worktrees/feat-1") {
                return (String::new(), 0);
            }
            return ("fatal: not a worktree".into(), 128);
        }
        if cmd.contains("tmux new-session") {
            if let Some(start) = cmd.find("agent-") {
                let name: String = cmd[start..]
                    .split(|c: char| c == '\'' || c == ' ' || c == '"')
                    .next()
                    .unwrap_or("")
                    .to_string();
                if name.starts_with("agent-") {
                    self.sessions.lock().unwrap().insert(name);
                    return (String::new(), 0);
                }
            }
            return ("bad agent command".into(), 2);
        }
        if cmd.starts_with("tmux kill-session -t ") {
            let name = cmd.split(" -t ").nth(1).unwrap_or("").trim_matches('\'');
            if self.sessions.lock().unwrap().remove(name) {
                return (String::new(), 0);
            }
            return ("no session".into(), 1);
        }
        (format!("unexpected command: {cmd}\n"), 127)
    }
}

impl server::Handler for FakeConn {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, _u: &str, p: &str) -> Result<Auth, Self::Error> {
        Ok(if p == "secret" {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            let _ = session.channel_failure(channel_id);
            return Ok(());
        }
        let channel = self
            .channels
            .lock()
            .await
            .remove(&channel_id)
            .expect("channel for sftp");
        session.channel_success(channel_id)?;
        let root = self.sftp_root.clone();
        let stream = channel.into_stream();
        tokio::spawn(async move {
            russh_sftp::server::run(
                stream,
                FakeSftp {
                    root,
                    dirs: HashMap::new(),
                    listed: HashSet::new(),
                    next_handle: 1,
                },
            )
            .await;
        });
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).trim().to_string();
        let (out, code) = self.run_cmd(&cmd);
        session.channel_success(channel)?;
        if !out.is_empty() {
            session.data(channel, out.into_bytes())?;
        }
        let _ = session.eof(channel);
        session.exit_status_request(channel, code)?;
        let _ = session.close(channel);
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        let bind_host = address.to_string();
        let requested = *port as u16;
        let listener = tokio::net::TcpListener::bind((bind_host.as_str(), requested))
            .await
            .map_err(|e| anyhow::anyhow!("bind remote forward: {e}"))?;
        let actual = listener.local_addr()?.port();
        *port = actual as u32;
        let handle = session.handle();
        let host_for_child = bind_host.clone();
        tokio::spawn(async move {
            while let Ok((mut tcp, peer)) = listener.accept().await {
                let handle = handle.clone();
                let host = host_for_child.clone();
                tokio::spawn(async move {
                    if let Ok(channel) = handle
                        .channel_open_forwarded_tcpip(
                            host.as_str(),
                            actual as u32,
                            &peer.ip().to_string(),
                            peer.port() as u32,
                        )
                        .await
                    {
                        let mut stream = channel.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
                    }
                });
            }
        });
        Ok(true)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _host: &str,
        _port: u32,
        _orig_addr: &str,
        _orig_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        let echo = self.echo_addr;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            match tokio::net::TcpStream::connect(echo).await {
                Ok(mut tcp) => {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                }
                Err(e) => eprintln!("[fake] direct_tcpip connect {echo} failed: {e}"),
            }
        });
        Ok(())
    }
}

struct FakeSftp {
    root: PathBuf,
    /// Open directory handles: handle id → remote path.
    dirs: HashMap<u64, String>,
    /// Directory handles that already returned their listing (EOF on re-read).
    listed: HashSet<u64>,
    next_handle: u64,
}

impl FakeSftp {
    fn local(&self, p: impl AsRef<str>) -> PathBuf {
        let rel = p.as_ref().trim_start_matches('/');
        let mut out = self.root.clone();
        for seg in rel.split('/') {
            if !seg.is_empty() && seg != "." && seg != ".." {
                out.push(seg);
            }
        }
        out
    }

    fn attr(meta: &std::fs::Metadata) -> FileAttributes {
        let mut a = FileAttributes::empty();
        a.size = Some(meta.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            a.permissions = Some(meta.permissions().mode());
        }
        a.set_type(if meta.is_dir() {
            FileMode::DIR
        } else {
            FileMode::REG
        });
        a
    }
    fn ok(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        }
    }
}

impl SftpHandler for FakeSftp {
    type Error = StatusCode;
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _ext: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        if let Ok(n) = String::from_utf8_lossy(handle.as_bytes()).parse::<u64>() {
            self.dirs.remove(&n);
            self.listed.remove(&n);
        }
        Ok(Self::ok(id))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        Ok(Name {
            id,
            files: vec![File::new(path.to_string(), FileAttributes::dummy())],
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        if !self.local(path.to_string()).is_dir() {
            return Err(StatusCode::NoSuchFile);
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        self.dirs.insert(handle, path.to_string());
        Ok(Handle {
            id,
            handle: handle.to_string().into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let handle_id = String::from_utf8_lossy(handle.as_bytes())
            .parse::<u64>()
            .map_err(|_| StatusCode::Failure)?;
        if !self.listed.insert(handle_id) {
            return Err(StatusCode::Eof);
        }
        let remote = self
            .dirs
            .get(&handle_id)
            .cloned()
            .ok_or(StatusCode::Failure)?;
        let dir = self.local(&remote);
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|_| StatusCode::NoSuchFile)? {
            let entry = entry.map_err(|_| StatusCode::Failure)?;
            let meta = entry.metadata().map_err(|_| StatusCode::Failure)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            files.push(File::new(name, Self::attr(&meta)));
        }
        if files.is_empty() {
            return Err(StatusCode::Eof);
        }
        Ok(Name { id, files })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.local(filename.to_string());
        let opts: std::fs::OpenOptions = pflags.into();
        if opts.open(&path).is_err() && !pflags.contains(OpenFlags::CREATE) {
            return Err(StatusCode::NoSuchFile);
        }
        if pflags.contains(OpenFlags::CREATE) {
            let mut create = std::fs::OpenOptions::new();
            create.create(true).write(true);
            if pflags.contains(OpenFlags::TRUNCATE) {
                create.truncate(true);
            }
            create.open(&path).map_err(|_| StatusCode::Failure)?;
        }
        Ok(Handle {
            id,
            handle: filename.into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        use std::io::{Read, Seek, SeekFrom};
        let path = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let mut f = std::fs::File::open(self.local(&path)).map_err(|_| StatusCode::NoSuchFile)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = f.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        use std::io::{Seek, SeekFrom, Write};
        let remote = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let path = self.local(&remote);
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
            .map_err(|_| StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        f.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        std::fs::remove_file(self.local(filename.to_string())).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        std::fs::create_dir(self.local(path.to_string())).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        std::fs::remove_dir(self.local(path.to_string())).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        std::fs::rename(
            self.local(oldpath.to_string()),
            self.local(newpath.to_string()),
        )
        .map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let meta =
            std::fs::metadata(self.local(path.to_string())).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::attr(&meta),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: SftpString,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        #[cfg(unix)]
        if let Some(mode) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let local = self.local(path.to_string());
            std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode & 0o7777))
                .map_err(|_| StatusCode::Failure)?;
        }
        #[cfg(not(unix))]
        let _ = (path, attrs);
        Ok(Self::ok(id))
    }

    async fn symlink(
        &mut self,
        id: u32,
        linkpath: SftpString,
        targetpath: SftpString,
    ) -> Result<Status, Self::Error> {
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            self.local(targetpath.to_string()),
            self.local(linkpath.to_string()),
        )
        .map_err(|_| StatusCode::Failure)?;
        #[cfg(not(unix))]
        let _ = (linkpath, targetpath);
        Ok(Self::ok(id))
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn profile(port: u16) -> Profile {
    Profile {
        name: "fake".into(),
        host: "127.0.0.1".into(),
        user: "ubuntu".into(),
        port,
        key: None,
        password: Some("secret".into()),
        command: None,
        shell: None,
        local: false,
        env: Default::default(),
        environment: None,
        start_dir: None,
    }
}

#[tokio::test]
async fn remote_tools_over_real_ssh() {
    let known = std::env::temp_dir().join(format!(
        "deckterm_remote_tools_known_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&known);
    unsafe {
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known);
    }

    // Local echo server the fake SSH server forwards direct-tcpip channels to.
    let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = echo_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                if let Ok(n) = s.read(&mut buf).await {
                    if n > 0 {
                        let _ = s.write_all(b"echo:").await;
                        let _ = s.write_all(&buf[..n]).await;
                    }
                }
            });
        }
    });

    // Temp SFTP root with a sample file.
    let sftp_root = std::env::temp_dir().join(format!("deckterm-sftp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sftp_root);
    std::fs::create_dir_all(sftp_root.join("sub")).unwrap();
    std::fs::write(sftp_root.join("hello.txt"), b"remote hello\n").unwrap();

    let sessions: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let port = free_port();
    let cfg = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let mut state = FakeRemote {
        sessions: sessions.clone(),
        sftp_root: sftp_root.clone(),
        echo_addr,
        conns: Arc::new(AtomicUsize::new(0)),
    };
    tokio::spawn(async move {
        let _ = state.run_on_socket(cfg, &socket).await;
    });

    let p = profile(port);

    // --- SFTP: list, read, write, mkdir, download/upload, rename, remove ---
    let entries = transfer::list(&p, "/").await.expect("sftp list root");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"hello.txt"), "entries: {names:?}");
    assert!(names.contains(&"sub"), "entries: {names:?}");
    let root_entry = entries.iter().find(|e| e.name == "sub").unwrap();
    assert!(root_entry.is_dir);
    let data = transfer::read(&p, "/hello.txt").await.expect("read remote");
    assert_eq!(data, b"remote hello\n");
    transfer::write(&p, "/new.txt", b"written over sftp")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(sftp_root.join("new.txt")).unwrap(),
        b"written over sftp"
    );
    transfer::create_dir(&p, "/created").await.unwrap();
    assert!(sftp_root.join("created").is_dir());
    let local_dl = sftp_root.join("downloaded.txt");
    transfer::download(&p, "/hello.txt", &local_dl)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&local_dl).unwrap(), b"remote hello\n");
    let local_up = sftp_root.join("upload-src.txt");
    std::fs::write(&local_up, b"uploaded body").unwrap();
    transfer::upload(&p, &local_up, "/up.txt").await.unwrap();
    assert_eq!(
        std::fs::read(sftp_root.join("up.txt")).unwrap(),
        b"uploaded body"
    );
    transfer::rename(&p, "/up.txt", "/renamed.txt")
        .await
        .unwrap();
    assert!(sftp_root.join("renamed.txt").is_file());
    transfer::remove_file(&p, "/renamed.txt").await.unwrap();
    transfer::remove_dir(&p, "/created").await.unwrap();
    assert!(!sftp_root.join("created").exists());

    // Recursive directory upload/download.
    let local_src = sftp_root.join("local_src_tree");
    std::fs::create_dir_all(local_src.join("nested")).unwrap();
    std::fs::write(local_src.join("a.txt"), b"alpha-dir").unwrap();
    std::fs::write(local_src.join("nested/b.txt"), b"beta-dir").unwrap();
    let up_bytes = transfer::upload_dir(&p, &local_src, "/uploaded_tree")
        .await
        .unwrap();
    assert_eq!(up_bytes, (b"alpha-dir".len() + b"beta-dir".len()) as u64);
    assert_eq!(
        std::fs::read(sftp_root.join("uploaded_tree/a.txt")).unwrap(),
        b"alpha-dir"
    );
    assert_eq!(
        std::fs::read(sftp_root.join("uploaded_tree/nested/b.txt")).unwrap(),
        b"beta-dir"
    );
    let local_dst = sftp_root.join("local_dst_tree");
    let _ = std::fs::remove_dir_all(&local_dst);
    let down_bytes = transfer::download_dir(&p, "/uploaded_tree", &local_dst)
        .await
        .unwrap();
    assert_eq!(down_bytes, up_bytes);
    assert_eq!(
        std::fs::read(local_dst.join("nested/b.txt")).unwrap(),
        b"beta-dir"
    );

    // --- monitoring ---
    let metrics = monitor::collect(&p).await.expect("monitor collect");
    assert!((metrics.cpu_percent - 15.0).abs() < 1e-6);
    assert_eq!(metrics.mem_total_kb, 1000);
    assert_eq!(metrics.processes.len(), 1);

    // --- tunnels: local forward + dynamic SOCKS5 ---
    let listen_port = free_port();
    let tcfg = TunnelConfig {
        name: "echo-tunnel".into(),
        profile: p.name.clone(),
        listen_host: "127.0.0.1".into(),
        listen_port,
        kind: TunnelKind::Local {
            remote_host: "example.test".into(),
            remote_port: 9999,
        },
    };
    let stop = tunnel::start(tcfg, p.clone()).expect("start local tunnel");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"echo:ping");
    drop(client);
    drop(stop);

    // Dynamic SOCKS5 on a second port.
    let socks_port = free_port();
    let socks_cfg = TunnelConfig {
        name: "socks".into(),
        profile: p.name.clone(),
        listen_host: "127.0.0.1".into(),
        listen_port: socks_port,
        kind: TunnelKind::Dynamic,
    };
    let stop = tunnel::start(socks_cfg, p.clone()).expect("start socks tunnel");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", socks_port))
        .await
        .unwrap();
    // greeting: ver 5, 1 method, no auth
    s.write_all(&[5, 1, 0]).await.unwrap();
    let mut reply = [0u8; 2];
    s.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [5, 0]);
    // CONNECT domain "echo.test":1234
    let mut req = vec![5u8, 1, 0, 3, 9];
    req.extend_from_slice(b"echo.test");
    req.extend_from_slice(&1234u16.to_be_bytes());
    s.write_all(&req).await.unwrap();
    let mut resp = [0u8; 10];
    s.read_exact(&mut resp).await.unwrap();
    assert_eq!(resp[1], 0, "SOCKS connect failed: {resp:?}");
    s.write_all(b"via-socks").await.unwrap();
    let mut sbuf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut sbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&sbuf[..n], b"echo:via-socks");
    drop(s);
    drop(stop);

    // Remote forwarding (`-R`): connect to the server-side listener and verify
    // bytes arrive at the local echo target.
    let remote_port = free_port();
    let rcfg = TunnelConfig {
        name: "reverse-echo".into(),
        profile: p.name.clone(),
        listen_host: "127.0.0.1".into(),
        listen_port: remote_port,
        kind: TunnelKind::Remote {
            target_host: "127.0.0.1".into(),
            target_port: echo_addr.port(),
        },
    };
    let stop = tunnel::start(rcfg, p.clone()).expect("start reverse tunnel");
    let mut reverse_client = None;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(c) = tokio::net::TcpStream::connect(("127.0.0.1", remote_port)).await {
            reverse_client = Some(c);
            break;
        }
    }
    let mut rc = reverse_client.expect("connect to reverse forwarded port");
    rc.write_all(b"reverse").await.unwrap();
    let mut rbuf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), rc.read(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&rbuf[..n], b"echo:reverse");
    drop(rc);
    drop(stop);

    // --- agent manager: start with git worktree + tmux, list, capture approval, stop ---
    let session = agent::start(
        &p,
        agent::AgentKind::Claude,
        "test",
        Some("/srv/app"),
        Some("feat-1"),
    )
    .await
    .expect("agent start");
    assert_eq!(session, "agent-claude-test");
    let sessions_now = agent::list_sessions(&p).await.unwrap();
    assert!(sessions_now.iter().any(|s| s.name == "agent-claude-test"));
    let cap = agent::capture(&p, &session).await.unwrap();
    let pending = agent::pending_approval(&cap).expect("approval detected");
    assert!(pending.contains("npm test"));
    let usage = agent::parse_usage(&cap);
    assert_eq!(usage.input_tokens, 1250);
    assert_eq!(usage.total_tokens, 1590);
    let wts = agent::list_worktrees(&p, "/srv/app").await.unwrap();
    assert_eq!(wts.len(), 2);
    assert_eq!(wts[1].path, "/srv/app-worktrees/feat-1");
    assert!(
        agent::remove_worktree(&p, "/srv/app", "/srv/app", false)
            .await
            .is_err()
    );
    agent::remove_worktree(&p, "/srv/app", "/srv/app-worktrees/feat-1", false)
        .await
        .unwrap();
    agent::stop(&p, &session).await.unwrap();
    assert!(agent::list_sessions(&p).await.unwrap().is_empty());

    // --- EC2 profile helpers (no AWS here; covered by ec2 unit tests) ---
    let inst = deckterm::ec2::Ec2Instance {
        id: "i-1".into(),
        name: "n".into(),
        state: "running".into(),
        instance_type: "t3.micro".into(),
        public_ip: Some("1.2.3.4".into()),
        private_ip: None,
        availability_zone: None,
    };
    assert_eq!(ec2::ssh_profile(&inst, "ubuntu").unwrap().host, "1.2.3.4");

    echo_task.abort();
    let _ = std::fs::remove_dir_all(&sftp_root);
    let _ = std::fs::remove_file(&known);
    // --- ProxyJump through ~/.ssh/config: jump SSH forwards TCP to final ---
    let jump_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jump_addr = jump_socket.local_addr().unwrap();
    let final_addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut jump_state = FakeRemote {
        sessions: Arc::new(Mutex::new(HashSet::new())),
        sftp_root: sftp_root.clone(),
        echo_addr: final_addr,
        conns: Arc::new(AtomicUsize::new(0)),
    };
    let jump_cfg = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        auth_rejection_time: Duration::from_millis(1),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });
    let jump_task = tokio::spawn(async move {
        let _ = jump_state.run_on_socket(jump_cfg, &jump_socket).await;
    });
    let cfg_file =
        std::env::temp_dir().join(format!("deckterm-sshcfg-e2e-{}.conf", std::process::id()));
    std::fs::write(
        &cfg_file,
        format!(
            "Host 127.0.0.1\n  ProxyJump ubuntu@127.0.0.1:{}\n",
            jump_addr.port()
        ),
    )
    .unwrap();
    let known = std::env::temp_dir().join(format!("deckterm-kh-e2e-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&known);
    let old_cfg = std::env::var("DECKTERM_SSH_CONFIG").ok();
    let old_kh = std::env::var("DECKTERM_KNOWN_HOSTS").ok();
    unsafe {
        std::env::set_var("DECKTERM_SSH_CONFIG", &cfg_file);
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known);
    }
    let jumped = ssh::exec(&p, "echo via-jump")
        .await
        .expect("exec via ProxyJump");
    if let Some(v) = &old_cfg {
        unsafe {
            std::env::set_var("DECKTERM_SSH_CONFIG", v);
        }
    } else {
        unsafe {
            std::env::remove_var("DECKTERM_SSH_CONFIG");
        }
    }
    if let Some(v) = &old_kh {
        unsafe {
            std::env::set_var("DECKTERM_KNOWN_HOSTS", v);
        }
    } else {
        unsafe {
            std::env::remove_var("DECKTERM_KNOWN_HOSTS");
        }
    }
    let _ = std::fs::remove_file(&cfg_file);
    let _ = std::fs::remove_file(&known);
    assert!(
        jumped.stdout.contains("via-jump"),
        "ProxyJump output: {:?}",
        jumped.stdout
    );
    assert_eq!(jumped.exit_code, Some(0));
    jump_task.abort();
}

/// Persistent SFTP pool: one SSH connection serves every operation, listings
/// are cached and invalidated by mutations, and `write_atomic` swaps content
/// via `.deckterm.tmp` + rename while preserving permissions.
#[tokio::test]
async fn sftp_pool_reuses_connection_caches_and_saves_atomically() {
    let known =
        std::env::temp_dir().join(format!("deckterm_sftp_pool_known_{}", std::process::id()));
    let _ = std::fs::remove_file(&known);
    let old_kh = std::env::var("DECKTERM_KNOWN_HOSTS").ok();
    unsafe {
        std::env::set_var("DECKTERM_KNOWN_HOSTS", &known);
    }

    let sftp_root = std::env::temp_dir().join(format!("deckterm-sftp-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sftp_root);
    std::fs::create_dir_all(sftp_root.join("sub")).unwrap();
    std::fs::write(sftp_root.join("hello.txt"), b"remote hello\n").unwrap();

    let conns = Arc::new(AtomicUsize::new(0));
    let port = free_port();
    let cfg = Arc::new(server::Config {
        keys: vec![PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let mut state = FakeRemote {
        sessions: Arc::new(Mutex::new(HashSet::new())),
        sftp_root: sftp_root.clone(),
        echo_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        conns: conns.clone(),
    };
    let server_task = tokio::spawn(async move {
        let _ = state.run_on_socket(cfg, &socket).await;
    });

    let p = profile(port);
    transfer::reset_connection(&p);

    // 1. Two fresh listings of the same directory share one connection.
    let first = transfer::list(&p, ".").await.expect("list home");
    assert!(first.iter().any(|e| e.name == "hello.txt"));
    let second = transfer::list(&p, ".")
        .await
        .expect("re-list on same session");
    assert_eq!(first, second);
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "pool must reuse one connection"
    );

    // 2. Cached listing is served without touching the network.
    let cached = transfer::list_cached(&p, ".").await.expect("cached list");
    assert!(cached.cache_hit);
    assert_eq!(cached.entries, first);
    assert_eq!(conns.load(Ordering::SeqCst), 1);

    // 3. Invalidation forces a cache miss, still on the same connection.
    transfer::invalidate_dir(&p, ".");
    let miss = transfer::list_cached(&p, ".").await.expect("cache miss");
    assert!(!miss.cache_hit);
    assert_eq!(miss.entries, first);
    assert_eq!(conns.load(Ordering::SeqCst), 1);

    // 4. Round-trip measurement uses the pooled connection.
    let rtt = transfer::rtt_ms(&p).await.expect("rtt");
    assert!(rtt < 5_000, "rtt should be small on loopback: {rtt} ms");
    assert_eq!(conns.load(Ordering::SeqCst), 1);

    // 5. Atomic save: content swapped, tmp file gone, permissions preserved,
    //    parent directory cache invalidated.
    let target = sftp_root.join("hello.txt");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = transfer::list(&p, ".").await.unwrap();
    assert!(transfer::cached_dir_count(&p) >= 1);
    transfer::write_atomic(&p, "hello.txt", b"updated body\n")
        .await
        .expect("atomic write");
    assert_eq!(std::fs::read(&target).unwrap(), b"updated body\n");
    assert!(
        !sftp_root.join("hello.txt.deckterm.tmp").exists(),
        "temporary file must be renamed away"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755, "permissions preserved by atomic write");
    }
    assert_eq!(
        transfer::cached_dir_count(&p),
        0,
        "write invalidates the parent directory cache"
    );
    let after = transfer::list_cached(&p, ".")
        .await
        .expect("list after save");
    assert!(!after.cache_hit);
    assert_eq!(
        transfer::read(&p, "hello.txt").await.expect("read back"),
        b"updated body\n"
    );

    // 5b. Range reads (large / hex viewer pages) seek to the offset and
    //     return only the requested window.
    assert_eq!(
        transfer::read_range(&p, "hello.txt", 8, 4)
            .await
            .expect("range"),
        b"body"
    );
    assert_eq!(
        transfer::read_range(&p, "hello.txt", 100, 16)
            .await
            .expect("past eof"),
        b""
    );

    // 6. Nested directory operations reuse the same connection as well.
    transfer::create_dir(&p, "/created").await.unwrap();
    transfer::rename(&p, "/created", "/renamed").await.unwrap();
    transfer::remove_dir(&p, "/renamed").await.unwrap();
    assert_eq!(
        conns.load(Ordering::SeqCst),
        1,
        "every op above ran on the single pooled connection"
    );

    // 7. Resetting the pool forces exactly one fresh dial on the next op.
    transfer::reset_connection(&p);
    let _ = transfer::list(&p, ".").await.expect("list after reset");
    assert_eq!(
        conns.load(Ordering::SeqCst),
        2,
        "reset_connection closes the pooled session; next op reconnects once"
    );

    server_task.abort();
    match &old_kh {
        Some(v) => unsafe {
            std::env::set_var("DECKTERM_KNOWN_HOSTS", v);
        },
        None => unsafe {
            std::env::remove_var("DECKTERM_KNOWN_HOSTS");
        },
    }
    let _ = std::fs::remove_file(&known);
    let _ = std::fs::remove_dir_all(&sftp_root);
}
