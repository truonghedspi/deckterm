//! Remote tmux session manager: list/create/kill tmux sessions on an SSH host
//! (an EC2 instance or any Linux stand-in with tmux) and build SSH profiles
//! that attach to a tmux session so Claude/Codex keep running when the laptop
//! disconnects.

use crate::config::Profile;
use crate::ssh;

/// Format asked from `tmux list-sessions -F`.
pub const LIST_FORMAT: &str =
    "#{session_name}\t#{session_windows}\t#{session_attached}\t#{session_created}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxSession {
    pub name: String,
    pub windows: u32,
    pub attached: bool,
    /// Unix timestamp when tmux created the session (0 if not reported).
    pub created: i64,
}

/// Parse `tmux list-sessions -F` output (tab separated).
pub fn parse_list(output: &str) -> Vec<TmuxSession> {
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            // `-F` always emits name, windows, attached (+ created): skip
            // stray lines such as an error message without tab separators.
            if fields.len() < 3 {
                return None;
            }
            let name = fields[0].trim();
            if name.is_empty() {
                return None;
            }
            let windows = fields[1].trim().parse::<u32>().unwrap_or(0);
            let attached = matches!(fields[2].trim(), "1" | "true");
            let created = fields
                .get(3)
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(0);
            Some(TmuxSession {
                name: name.to_string(),
                windows,
                attached,
                created,
            })
        })
        .collect()
}

/// Validate a tmux session name (letters, digits, `-`, `_`, `.`; max 64).
pub fn sanitize_name(name: &str) -> Option<String> {
    let n = name.trim();
    if n.is_empty() || n.len() > 64 {
        return None;
    }
    if n.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Some(n.to_string())
    } else {
        None
    }
}

fn ensure_remote(profile: &Profile) -> Result<(), String> {
    if profile.local {
        Err("the tmux manager needs an SSH profile (local shells have no tmux host)".into())
    } else {
        Ok(())
    }
}

/// Shell command that prints the tmux session list (empty when no server).
pub fn list_command() -> String {
    format!("tmux list-sessions -F '{LIST_FORMAT}' 2>/dev/null || true")
}

pub fn create_command(name: &str) -> Result<String, String> {
    let name = sanitize_name(name)
        .ok_or_else(|| "invalid tmux session name (use letters, digits, - _ .)".to_string())?;
    Ok(format!("tmux new-session -d -s {name}"))
}

pub fn kill_command(name: &str) -> Result<String, String> {
    let name = sanitize_name(name)
        .ok_or_else(|| "invalid tmux session name (use letters, digits, - _ .)".to_string())?;
    Ok(format!("tmux kill-session -t {name}"))
}

/// Command run in an SSH session to attach to `name` (creating it if absent).
pub fn attach_command(name: &str) -> Result<String, String> {
    let name = sanitize_name(name)
        .ok_or_else(|| "invalid tmux session name (use letters, digits, - _ .)".to_string())?;
    Ok(format!("tmux new-session -A -s {name}"))
}

/// List tmux sessions on the profile's host over SSH.
pub async fn list(profile: &Profile) -> Result<Vec<TmuxSession>, String> {
    ensure_remote(profile)?;
    let out = ssh::exec(profile, &list_command())
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(parse_list(&out.stdout))
}

/// Create a detached tmux session on the profile's host.
pub async fn create(profile: &Profile, name: &str) -> Result<(), String> {
    ensure_remote(profile)?;
    let cmd = create_command(name)?;
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let failed = out.exit_code.unwrap_or(0) != 0 || out.stdout.contains("duplicate session");
    if failed {
        let msg = out.stdout.trim();
        return Err(if msg.is_empty() {
            "tmux new-session failed".to_string()
        } else {
            format!("tmux new-session failed: {msg}")
        });
    }
    Ok(())
}

/// Kill a tmux session on the profile's host.
pub async fn kill(profile: &Profile, name: &str) -> Result<(), String> {
    ensure_remote(profile)?;
    let cmd = kill_command(name)?;
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if out.exit_code.unwrap_or(0) != 0 {
        let msg = out.stdout.trim();
        return Err(if msg.is_empty() {
            "tmux kill-session failed".to_string()
        } else {
            format!("tmux kill-session failed: {msg}")
        });
    }
    Ok(())
}

/// Clone an SSH profile so opening it attaches to (or creates) tmux session
/// `name` — the persistent remote session itself keeps running independently.
pub fn attach_profile(profile: &Profile, name: &str) -> Result<Profile, String> {
    ensure_remote(profile)?;
    let mut p = profile.clone();
    p.command = Some(attach_command(name)?);
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tmux_list_output() {
        let out = "work\t2\t0\t1700000000\nclaude\t1\t1\t1700000100\n\ngarbage\n";
        let list = parse_list(out);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "work");
        assert_eq!(list[0].windows, 2);
        assert!(!list[0].attached);
        assert_eq!(list[0].created, 1_700_000_000);
        assert_eq!(list[1].name, "claude");
        assert!(list[1].attached);
    }

    #[test]
    fn validates_session_names_and_builds_commands() {
        assert_eq!(
            sanitize_name("  my-app_1.2 ").as_deref(),
            Some("my-app_1.2")
        );
        assert!(sanitize_name("bad name; rm -rf /").is_none());
        assert!(sanitize_name("").is_none());
        assert_eq!(
            create_command("work").unwrap(),
            "tmux new-session -d -s work"
        );
        assert_eq!(kill_command("work").unwrap(), "tmux kill-session -t work");
        assert_eq!(
            attach_command("work").unwrap(),
            "tmux new-session -A -s work"
        );
        assert!(create_command("x; reboot").is_err());
    }

    #[test]
    fn attach_profile_overrides_command_and_rejects_local() {
        let mut p = Profile {
            name: "ec2".into(),
            host: "10.0.0.5".into(),
            user: "ubuntu".into(),
            port: 22,
            key: None,
            password: None,
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        };
        let a = attach_profile(&p, "claude").unwrap();
        assert_eq!(a.command.as_deref(), Some("tmux new-session -A -s claude"));
        assert_eq!(a.host, "10.0.0.5");
        assert_eq!(a.name, "ec2");
        p.local = true;
        assert!(attach_profile(&p, "claude").is_err());
    }
}
