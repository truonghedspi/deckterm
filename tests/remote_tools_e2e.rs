//! E2E for remote tools over real SSH connections (russh client ↔ russh
//! server stand-in): SFTP file explorer, local + SOCKS5 tunnels, remote
//! monitoring, and Claude/Codex agent manager (worktree + tmux + approvals).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckterm::config::Profile;
use deckterm::ec2;
use deckterm::agent;
use deckterm::monitor;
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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
struct FakeRemote {
    sessions: Arc<Mutex<HashSet<String>>>,
    sftp_root: PathBuf,
    echo_addr: SocketAddr,
}

impl server::Server for FakeRemote {
    type Handler = FakeConn;
    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self::Handler {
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
                "working on tests\nDo you want to allow this command?\n  npm test\n  1. Yes\n".into(),
                0,
            );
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
                    listed: HashSet::new(),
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
            if let Ok(mut tcp) = tokio::net::TcpStream::connect(echo).await {
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
            }
        });
        Ok(())
    }
}

struct FakeSftp {
    root: PathBuf,
    listed: HashSet<String>,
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
        a.set_type(if meta.is_dir() { FileMode::DIR } else { FileMode::REG });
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

    async fn close(&mut self, id: u32, _handle: SftpHandle) -> Result<Status, Self::Error> {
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
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let remote = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        if !self.listed.insert(remote.clone()) {
            return Err(StatusCode::Eof);
        }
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
        let mut f = std::fs::File::open(self.local(&path))
            .map_err(|_| StatusCode::NoSuchFile)?;
        f.seek(SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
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
        f.seek(SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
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
        std::fs::rename(self.local(oldpath.to_string()), self.local(newpath.to_string()))
            .map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let meta = std::fs::metadata(self.local(path.to_string())).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::attr(&meta),
        })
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
            let Ok((mut s, _)) = echo_listener.accept().await else { break };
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
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let mut state = FakeRemote {
        sessions: sessions.clone(),
        sftp_root: sftp_root.clone(),
        echo_addr,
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
    transfer::write(&p, "/new.txt", b"written over sftp").await.unwrap();
    assert_eq!(std::fs::read(sftp_root.join("new.txt")).unwrap(), b"written over sftp");
    transfer::create_dir(&p, "/created").await.unwrap();
    assert!(sftp_root.join("created").is_dir());
    let local_dl = sftp_root.join("downloaded.txt");
    transfer::download(&p, "/hello.txt", &local_dl).await.unwrap();
    assert_eq!(std::fs::read(&local_dl).unwrap(), b"remote hello\n");
    let local_up = sftp_root.join("upload-src.txt");
    std::fs::write(&local_up, b"uploaded body").unwrap();
    transfer::upload(&p, &local_up, "/up.txt").await.unwrap();
    assert_eq!(std::fs::read(sftp_root.join("up.txt")).unwrap(), b"uploaded body");
    transfer::rename(&p, "/up.txt", "/renamed.txt").await.unwrap();
    assert!(sftp_root.join("renamed.txt").is_file());
    transfer::remove_file(&p, "/renamed.txt").await.unwrap();
    transfer::remove_dir(&p, "/created").await.unwrap();
    assert!(!sftp_root.join("created").exists());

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
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", listen_port)).await.unwrap();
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
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", socks_port)).await.unwrap();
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

    // --- agent manager: start with git worktree + tmux, list, capture approval, stop ---
    let session = agent::start(&p, agent::AgentKind::Claude, "test", Some("/srv/app"), Some("feat-1"))
        .await
        .expect("agent start");
    assert_eq!(session, "agent-claude-test");
    let sessions_now = agent::list_sessions(&p).await.unwrap();
    assert!(sessions_now.iter().any(|s| s.name == "agent-claude-test"));
    let cap = agent::capture(&p, &session).await.unwrap();
    let pending = agent::pending_approval(&cap).expect("approval detected");
    assert!(pending.contains("npm test"));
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
}
