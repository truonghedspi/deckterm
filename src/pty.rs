//! Local PTY session (Windows ConPTY) — a shell or program running on this
//! machine, rendered through the same vt100 + ratatui pipeline as SSH sessions.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::mpsc;

use crate::app::SessionMsg;

/// Run a local shell to completion. Owns the ConPTY; ends when the child
/// exits or the UI drops its input/resize senders.
pub async fn run(
    id: usize,
    shell: Option<String>,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    in_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    resize_rx: mpsc::UnboundedReceiver<(u32, u32)>,
) {
    run_with_env(id, shell, Vec::new(), None, out_tx, in_rx, resize_rx).await;
}

/// Run a local shell with extra environment variables and an optional start
/// directory (expanded `~`; ignored when the folder does not exist).
pub async fn run_with_env(
    id: usize,
    shell: Option<String>,
    env: Vec<(String, String)>,
    start_dir: Option<String>,
    out_tx: mpsc::UnboundedSender<(usize, SessionMsg)>,
    mut in_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize_rx: mpsc::UnboundedReceiver<(u32, u32)>,
) {
    let result = run_inner(
        id,
        shell.as_deref(),
        &env,
        start_dir.as_deref(),
        &out_tx,
        &mut in_rx,
        &mut resize_rx,
    )
    .await;
    match &result {
        Ok(()) => {
            let _ = out_tx.send((id, SessionMsg::Status("closed".into())));
        }
        Err(e) => {
            let _ = out_tx.send((id, SessionMsg::Status(format!("error: {e}"))));
        }
    }
    let _ = out_tx.send((id, SessionMsg::Closed));
}

async fn run_inner(
    id: usize,
    shell: Option<&str>,
    env: &[(String, String)],
    start_dir: Option<&str>,
    out_tx: &mpsc::UnboundedSender<(usize, SessionMsg)>,
    in_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    resize_rx: &mut mpsc::UnboundedReceiver<(u32, u32)>,
) -> Result<()> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize::default())
        .context("opening local pty")?;
    let portable_pty::PtyPair { slave, master } = pair;

    let cmd = command_builder(shell, env, start_dir)?;
    let mut child = slave.spawn_command(cmd).context("spawning local shell")?;
    drop(slave);

    let mut reader = master.try_clone_reader()?;
    let mut writer = master.take_writer()?;

    let _ = out_tx.send((id, SessionMsg::Status("running".into())));

    // Blocking read loop on its own thread.
    let out2 = out_tx.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out2
                        .send((id, SessionMsg::Output(buf[..n].to_vec())))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let mut poll = tokio::time::interval(Duration::from_millis(200));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            bytes = in_rx.recv() => {
                match bytes {
                    Some(b) if !b.is_empty() => {
                        if writer.write_all(&b).is_err() {
                            break;
                        }
                        let _ = writer.flush();
                    }
                    Some(_) => {}
                    None => break, // UI dropped this session
                }
            }
            resize = resize_rx.recv() => {
                match resize {
                    Some((cols, rows)) => {
                        let _ = master.resize(PtySize {
                            rows: rows as u16,
                            cols: cols as u16,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                    None => break,
                }
            }
            _ = poll.tick() => {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        }
    }

    let _ = child.kill();
    Ok(())
}

/// Build the local shell command. `None` (and an empty string) runs the
/// platform default (cmd.exe on Windows); otherwise the value is a command
/// line whose first word is the program (path or name on PATH) and the rest
/// are arguments, e.g. `"wsl -d Ubuntu"` or `"pwsh"`.
fn command_builder(
    shell: Option<&str>,
    env: &[(String, String)],
    start_dir: Option<&str>,
) -> Result<CommandBuilder> {
    let mut cb = match shell.filter(|s| !s.trim().is_empty()) {
        None => CommandBuilder::new_default_prog(),
        Some(spec) => {
            let parts = split_command_line(spec);
            let prog = parts.first().context("empty `shell` value")?;
            let mut cb = CommandBuilder::new(resolve_program(prog));
            cb.args(&parts[1..]);
            cb
        }
    };
    for (k, v) in env {
        if !k.trim().is_empty() {
            cb.env(k.trim(), v);
        }
    }
    if let Some(dir) = start_dir.map(str::trim).filter(|d| !d.is_empty()) {
        if is_wsl_command(shell) && dir.starts_with('/') {
            // POSIX path inside WSL: let wsl.exe chdir itself (`wsl --cd /path`).
            cb.arg("--cd");
            cb.arg(dir);
        } else if let Some(path) = resolve_local_dir(dir) {
            cb.cwd(path);
        }
    }
    Ok(cb)
}

/// Whether the local shell command launches WSL (`wsl`, `wsl.exe`,
/// `C:\Windows\System32\wsl.exe`).
fn is_wsl_command(shell: Option<&str>) -> bool {
    let Some(spec) = shell.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let parts = split_command_line(spec);
    parts
        .first()
        .map(|p| {
            resolve_program(p)
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .starts_with("wsl")
        })
        .unwrap_or(false)
}

/// Expand a leading `~` (or `~/`, `~\`) to the current user's home folder.
pub fn expand_home(dir: &str) -> String {
    let trimmed = dir.trim();
    if trimmed == "~" {
        return home_dir().unwrap_or_else(|| trimmed.to_string());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir() {
            return Path::new(&home).join(rest).to_string_lossy().into_owned();
        }
    }
    trimmed.to_string()
}

fn home_dir() -> Option<String> {
    #[cfg(windows)]
    let var = std::env::var("USERPROFILE");
    #[cfg(not(windows))]
    let var = std::env::var("HOME");
    var.ok().filter(|v| !v.trim().is_empty())
}

/// Resolve the start directory for a local session: expand `~` and accept it
/// only when it exists and is a directory.
pub fn resolve_local_dir(dir: &str) -> Option<PathBuf> {
    let expanded = expand_home(dir);
    if expanded.is_empty() {
        return None;
    }
    let path = PathBuf::from(expanded);
    path.is_dir().then_some(path)
}

/// Split a shell command line into arguments, honouring single/double quotes
/// so paths with spaces work (`"C:/Program Files/Git/bin/bash.exe" -l`).
fn split_command_line(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in s.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() {
            if started || !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                started = false;
            }
        } else {
            cur.push(ch);
        }
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Resolve a program name to a concrete executable path where possible.
/// portable-pty resolves PATH from the registry (which usually lacks Git's
/// `bin`), so process PATH + well-known Git Bash locations are checked too.
fn resolve_program(prog: &str) -> String {
    let mapped = resolve_shell(prog);
    if mapped.contains('/') || mapped.contains('\\') || Path::new(&mapped).is_absolute() {
        return mapped;
    }
    if let Some(found) = find_on_path(&mapped) {
        return found;
    }
    let stem = Path::new(&mapped)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if stem.eq_ignore_ascii_case("bash") {
        for cand in known_bash_paths() {
            if Path::new(&cand).is_file() {
                return cand;
            }
        }
    }
    mapped
}

fn find_on_path(prog: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let has_ext = Path::new(prog).extension().is_some();
    for dir in std::env::split_paths(&path) {
        let direct = dir.join(prog);
        if direct.is_file() {
            return Some(direct.to_string_lossy().into_owned());
        }
        if !has_ext {
            for ext in exts.split(';') {
                let ext = ext.trim().trim_start_matches('.');
                if ext.is_empty() {
                    continue;
                }
                let cand = dir.join(format!("{prog}.{}", ext.to_ascii_lowercase()));
                if cand.is_file() {
                    return Some(cand.to_string_lossy().into_owned());
                }
                let cand = dir.join(format!("{prog}.{}", ext.to_ascii_uppercase()));
                if cand.is_file() {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn known_bash_paths() -> Vec<String> {
    let mut out = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Ok(base) = std::env::var(var) {
            out.push(format!("{base}\\Git\\bin\\bash.exe"));
            out.push(format!("{base}\\Git\\usr\\bin\\bash.exe"));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        out.push(format!("{local}\\Programs\\Git\\bin\\bash.exe"));
        out.push(format!("{local}\\Programs\\Git\\usr\\bin\\bash.exe"));
    }
    out
}

/// Map common shell shorthands to their Windows executable names.
fn resolve_shell(prog: &str) -> String {
    match prog.to_ascii_lowercase().as_str() {
        "powershell" => "powershell.exe".to_string(),
        "pwsh" => "pwsh.exe".to_string(),
        "cmd" => "cmd.exe".to_string(),
        "bash" => "bash.exe".to_string(),
        _ => prog.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_shell_shorthands() {
        assert_eq!(resolve_shell("powershell"), "powershell.exe");
        assert_eq!(resolve_shell("PowerShell"), "powershell.exe");
        assert_eq!(resolve_shell("pwsh"), "pwsh.exe");
        assert_eq!(resolve_shell("cmd"), "cmd.exe");
        assert_eq!(resolve_shell("bash"), "bash.exe");
        assert_eq!(resolve_shell("Bash"), "bash.exe");
        assert_eq!(resolve_shell("wsl"), "wsl");
        assert_eq!(
            resolve_shell("C:\\Program Files\\Git\\bin\\bash.exe"),
            "C:\\Program Files\\Git\\bin\\bash.exe"
        );
    }

    #[test]
    fn none_is_default_prog() {
        assert!(command_builder(None, &[], None).unwrap().is_default_prog());
    }

    #[test]
    fn splits_quoted_shell_command_lines() {
        assert_eq!(
            split_command_line("wsl -d Ubuntu"),
            vec!["wsl", "-d", "Ubuntu"]
        );
        assert_eq!(
            split_command_line("\"C:/Program Files/Git/bin/bash.exe\" -l"),
            vec!["C:/Program Files/Git/bin/bash.exe", "-l"]
        );
        assert_eq!(split_command_line("  pwsh  "), vec!["pwsh"]);
        assert!(split_command_line("   ").is_empty());
    }

    #[test]
    fn resolves_bash_and_registry_shorthands() {
        let resolved = resolve_program("cmd");
        assert!(
            resolved.eq_ignore_ascii_case("cmd.exe")
                || resolved.to_lowercase().ends_with("cmd.exe")
        );
        if Path::new(r"C:\Program Files\Git\bin\bash.exe").is_file() {
            let b = resolve_program("bash");
            assert!(
                b.to_lowercase().ends_with("bash.exe") && Path::new(&b).is_file(),
                "bash not resolved to an existing exe: {b}"
            );
        }
    }

    #[test]
    fn start_directory_expands_home_and_only_uses_existing_dirs() {
        let home = home_dir().expect("home directory env var");
        assert_eq!(expand_home("~"), home);
        assert!(expand_home("~/proj").starts_with(&home));
        assert_eq!(expand_home("  /tmp/x  "), "/tmp/x");

        let dir = std::env::temp_dir().join(format!("deckterm-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().into_owned();
        assert_eq!(resolve_local_dir(&dir_str), Some(dir.clone()));
        let missing = format!("{dir_str}-missing");
        assert!(resolve_local_dir(&missing).is_none());

        let expected = dir.clone().into_os_string();
        let cb = command_builder(None, &[], Some(&dir_str)).unwrap();
        assert_eq!(cb.get_cwd(), Some(&expected));
        let cb = command_builder(None, &[], Some(&missing)).unwrap();
        assert!(cb.get_cwd().is_none(), "missing folder is ignored");
        let cb = command_builder(Some("powershell"), &[], Some(&dir_str)).unwrap();
        assert_eq!(cb.get_cwd(), Some(&expected));
        assert!(is_wsl_command(Some("wsl -d Ubuntu")));
        assert!(!is_wsl_command(Some("cmd")));
        assert!(!is_wsl_command(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_pty_spawns_in_start_directory() {
        let dir = std::env::temp_dir().join(format!("deckterm-pty-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (_resize_tx, resize_rx) = mpsc::unbounded_channel();
        // ConPTY asks for the cursor position (DSR) before relaying output;
        // answer queries like the real terminal view does.
        let mut parser = vt100::Parser::new_with_callbacks(
            std::num::NonZeroU16::new(24).unwrap(),
            std::num::NonZeroU16::new(80).unwrap(),
            100,
            crate::term::QueryResponder::new(in_tx.clone()),
        );
        let spec = if cfg!(windows) {
            "cmd /c cd"
        } else {
            "sh -c pwd"
        };
        // Users type either `C:\work\app` or `C:/work/app`; both must work.
        let as_typed = if cfg!(windows) {
            dir.to_string_lossy().replace('\\', "/")
        } else {
            dir.to_string_lossy().into_owned()
        };
        tokio::spawn(run_with_env(
            1,
            Some(spec.to_string()),
            Vec::new(),
            Some(as_typed),
            tx,
            in_rx,
            resize_rx,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some((_, SessionMsg::Output(b)))) => parser.process(&b),
                Ok(Some((_, SessionMsg::Closed))) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        let out = parser.screen().contents();
        let expected = dir.to_string_lossy().to_lowercase();
        assert!(
            out.to_lowercase().contains(&expected),
            "shell did not start in {expected}; screen: {out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
