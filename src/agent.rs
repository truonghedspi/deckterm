//! Coding-agent manager: start Claude Code / Codex inside persistent remote
//! tmux sessions backed by git worktrees, and detect pending approval prompts
//! in agent output.

use std::path::Path;

use crate::config::Profile;
use crate::ssh;
use crate::tmux;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
}

impl AgentKind {
    pub fn command(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
        }
    }
    pub fn all() -> [AgentKind; 2] {
        [AgentKind::Claude, AgentKind::Codex]
    }
}

/// Validate a branch / worktree / session label: letters, digits, `-_.` only.
pub fn sanitize_label(name: &str) -> Option<String> {
    let n = name.trim();
    if n.is_empty() || n.len() > 48 {
        return None;
    }
    if !n
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    if n.starts_with('-') || n.ends_with('/') || n.contains("..") {
        return None;
    }
    Some(n.to_string())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Session name assigned to an agent (`agent-claude-<label>`).
pub fn session_name(kind: AgentKind, label: &str) -> Result<String, String> {
    let l = sanitize_label(label).ok_or_else(|| "invalid agent label (use [A-Za-z0-9._-])".to_string())?;
    Ok(format!("agent-{}-{}", kind.key(), l))
}

/// Deterministic worktree path next to the repository, e.g.
/// `/srv/app` + branch `feat-x` → `/srv/app-worktrees/feat-x`.
pub fn worktree_path(repo: &str, branch: &str) -> Result<String, String> {
    let b = sanitize_label(branch).ok_or_else(|| "invalid branch name".to_string())?;
    let repo = repo.trim().trim_end_matches('/');
    if repo.is_empty() {
        return Err("repository path is required for a worktree".into());
    }
    let parent = Path::new(repo)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("");
    let base = Path::new(repo)
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or_else(|| "invalid repository path".to_string())?;
    if parent.is_empty() || parent == "/" {
        Ok(format!("/{base}-worktrees/{b}"))
    } else {
        Ok(format!("{parent}/{base}-worktrees/{b}"))
    }
}

/// Shell command that starts an agent in tmux, optionally creating a git
/// worktree for `branch` first. The worktree is reused when it already exists.
pub fn start_command(
    kind: AgentKind,
    label: &str,
    repo: Option<&str>,
    branch: Option<&str>,
) -> Result<String, String> {
    let session = session_name(kind, label)?;
    let agent = kind.command();
    let Some(repo) = repo.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(format!(
            "tmux new-session -d -s {} -c \"$HOME\" {}",
            shell_quote(&session),
            shell_quote(agent)
        ));
    };
    let branch = branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or(label);
    let b = sanitize_label(branch).ok_or_else(|| "invalid branch name".to_string())?;
    let wt = worktree_path(repo, &b)?;
    let rq = shell_quote(repo);
    let wq = shell_quote(&wt);
    let bq = shell_quote(&b);
    Ok(format!(
        "r={rq}; w={wq}; b={bq}; \
         if ! git -C \"$r\" rev-parse --git-dir >/dev/null 2>&1; then echo 'not a git repository' >&2; exit 2; fi; \
         if [ ! -d \"$w\" ]; then mkdir -p \"$(dirname \"$w\")\"; \
         git -C \"$r\" worktree add \"$w\" -b \"$b\" >/dev/null 2>&1 \
         || git -C \"$r\" worktree add \"$w\" \"$b\" >/dev/null 2>&1 \
         || {{ echo 'git worktree add failed' >&2; exit 3; }}; fi; \
         tmux new-session -d -s {s} -c \"$w\" {a}",
        s = shell_quote(&session),
        a = shell_quote(agent)
    ))
}

/// Start an agent session on the profile's host over SSH.
pub async fn start(
    profile: &Profile,
    kind: AgentKind,
    label: &str,
    repo: Option<&str>,
    branch: Option<&str>,
) -> Result<String, String> {
    if profile.local {
        return Err("agent manager requires an SSH profile".into());
    }
    let cmd = start_command(kind, label, repo, branch)?;
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("SSH exec failed: {e:#}"))?;
    if out.exit_code.unwrap_or(255) != 0 {
        return Err(format!(
            "start agent failed (exit {:?}): {}",
            out.exit_code,
            out.stdout.trim()
        ));
    }
    session_name(kind, label)
}

/// Kill an agent's tmux session.
pub async fn stop(profile: &Profile, session: &str) -> Result<(), String> {
    tmux::kill(profile, session).await
}

/// Capture recent output of a tmux session.
pub async fn capture(profile: &Profile, session: &str) -> Result<String, String> {
    let name = tmux::sanitize_name(session).ok_or_else(|| "invalid tmux session name".to_string())?;
    let cmd = format!("tmux capture-pane -p -t {} -S -40", shell_quote(&name));
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("SSH exec failed: {e:#}"))?;
    Ok(out.stdout)
}

/// Detect a pending approval/confirmation prompt in captured agent output.
/// Returns a short excerpt with the prompt context when detected.
pub fn pending_approval(capture: &str) -> Option<String> {
    let lines: Vec<&str> = capture
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let markers = [
        "do you want to",
        "would you like",
        "allow this",
        "approve this",
        "requires approval",
        "permission required",
        "proceed?",
        "continue?",
        "(y/n)",
        "[y/n]",
        "(yes/no)",
        "[yes/no]",
        "❯ 1. yes",
    ];
    let low_lines: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    let idx = low_lines
        .iter()
        .rposition(|l| markers.iter().any(|m| l.contains(m)))?;
    // If the matching prompt is very old (more than 8 lines before the end),
    // it was likely answered already; treat as no pending approval.
    if lines.len() - 1 - idx > 8 {
        return None;
    }
    let start = idx.saturating_sub(2);
    let excerpt = lines[start..lines.len().min(idx + 3)].join("\n");
    Some(excerpt)
}

/// List `agent-*` tmux sessions (reuses tmux listing).
pub async fn list_sessions(profile: &Profile) -> Result<Vec<tmux::TmuxSession>, String> {
    let all = tmux::list(profile).await?;
    Ok(all
        .into_iter()
        .filter(|s| s.name.starts_with("agent-"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_labels_and_paths() {
        assert!(sanitize_label("feat-x").is_some());
        assert!(sanitize_label("-bad").is_none());
        assert!(sanitize_label("a b").is_none());
        assert!(sanitize_label("a..b").is_none());
        assert_eq!(session_name(AgentKind::Claude, "fix1").unwrap(), "agent-claude-fix1");
        assert_eq!(
            worktree_path("/srv/app", "feat-x").unwrap(),
            "/srv/app-worktrees/feat-x"
        );
    }

    #[test]
    fn start_command_creates_worktree_and_tmux_session() {
        let cmd = start_command(AgentKind::Claude, "fix1", Some("/srv/app"), Some("feat-1"))
            .unwrap();
        assert!(cmd.contains("git -C"), "cmd: {cmd}");
        assert!(cmd.contains("worktree add"), "cmd: {cmd}");
        assert!(cmd.contains("/srv/app-worktrees/feat-1"), "cmd: {cmd}");
        assert!(cmd.contains("tmux new-session -d -s"), "cmd: {cmd}");
        assert!(cmd.contains("agent-claude-fix1"), "cmd: {cmd}");
        assert!(cmd.contains("'claude'"), "cmd: {cmd}");
        let plain = start_command(AgentKind::Codex, "ask", None, None).unwrap();
        assert!(plain.contains("'codex'"));
        assert!(!plain.contains("worktree"));
    }

    #[test]
    fn detects_pending_approval_prompt_only_when_recent() {
        let capture = "reading src/lib.rs\n\nDo you want to allow this command?\n  npm test\n  1. Yes\n  2. No\n";
        let hit = pending_approval(capture).unwrap();
        assert!(hit.contains("Do you want to allow"));
        assert!(hit.contains("npm test"));

        // Old prompt answered, followed by lots of output → no approval.
        let old = format!(
            "Do you want to proceed? (y/n)\n{}",
            (0..12).map(|i| format!("line {i}\n")).collect::<String>()
        );
        assert!(pending_approval(&old).is_none());
        assert!(pending_approval("just building...\n").is_none());
    }
}
