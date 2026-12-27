//! Coding-agent manager: start Claude Code / Codex inside persistent remote
//! tmux sessions backed by git worktrees, and detect pending approval prompts
//! in agent output.

use std::path::Path;

use crate::attention::{self, AttentionSignal};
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
    let l = sanitize_label(label)
        .ok_or_else(|| "invalid agent label (use [A-Za-z0-9._-])".to_string())?;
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
    let name =
        tmux::sanitize_name(session).ok_or_else(|| "invalid tmux session name".to_string())?;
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
    let low_lines: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    let idx = low_lines
        .iter()
        .rposition(|l| attention::detect_input_needed(std::slice::from_ref(l), &[]).is_some())?;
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

/// Token/cost numbers detected in captured agent output (Claude Code `/cost`,
/// Codex token summary, etc.). Fields are optional because agents only print
/// them on demand or at exit; the manager shows them when present.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
}

impl AgentUsage {
    pub fn is_empty(&self) -> bool {
        self.total_tokens == 0
            && self.input_tokens == 0
            && self.output_tokens == 0
            && self.cost_usd.is_none()
    }
    pub fn display(&self) -> String {
        let mut parts = Vec::new();
        if self.input_tokens > 0 || self.output_tokens > 0 {
            parts.push(format!(
                "{} in / {} out",
                self.input_tokens, self.output_tokens
            ));
        }
        if self.total_tokens > 0 {
            parts.push(format!("{} tokens", self.total_tokens));
        }
        if let Some(c) = self.cost_usd {
            parts.push(format!("${c:.4}"));
        }
        parts.join(" · ")
    }
}

fn numbers_in(line: &str) -> Vec<(usize, f64)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b','
                    || bytes[i] == b'.'
                    || bytes[i] == b'_')
            {
                i += 1;
            }
            let raw = line[start..i].replace([',', '_'], "");
            if let Ok(v) = raw.parse::<f64>() {
                out.push((start, v));
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Parse token/cost usage lines from captured output (last values win).
pub fn parse_usage(capture: &str) -> AgentUsage {
    let mut u = AgentUsage::default();
    let mut pending_usage = false;
    for line in capture.lines() {
        let low = line.to_ascii_lowercase();
        if pending_usage {
            let nums = numbers_in(&low);
            if let Some((_, v)) = nums.into_iter().next() {
                u.total_tokens = u.total_tokens.max(v as u64);
                pending_usage = false;
                continue;
            } else if !low.trim().is_empty() {
                pending_usage = false;
            }
        }
        if let Some(pos) = low.find('$') {
            if let Some((_, v)) = numbers_in(&low[pos..]).into_iter().next() {
                if v < 10_000.0 {
                    u.cost_usd = Some(v);
                }
            }
        }
        if !low.contains("token") && !low.contains("usage") && !low.contains("cost") {
            continue;
        }
        let nums = numbers_in(&low);
        if nums.is_empty() {
            if low.contains("tokens used") || low.contains("usage") {
                pending_usage = true;
            }
            continue;
        }
        // Also handle the "1.2k" style used by some CLIs.
        let vals: Vec<f64> = nums.into_iter().map(|(_, v)| v).collect();
        if low.contains("input") && low.contains("output") {
            u.input_tokens = u.input_tokens.max(vals[0] as u64);
            if vals.len() > 1 {
                u.output_tokens = u.output_tokens.max(vals[1] as u64);
            }
        } else if low.contains("input") {
            u.input_tokens = u.input_tokens.max(vals[0] as u64);
        } else if low.contains("output") || low.contains("completion") {
            u.output_tokens = u.output_tokens.max(vals[0] as u64);
        } else {
            let max = vals.iter().cloned().fold(0.0_f64, f64::max) as u64;
            u.total_tokens = u.total_tokens.max(max);
        }
    }
    if u.total_tokens == 0 && (u.input_tokens > 0 || u.output_tokens > 0) {
        u.total_tokens = u.input_tokens + u.output_tokens;
    }
    u
}

/// One entry from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub bare: bool,
    pub detached: bool,
    /// True for a session created by the agent manager (`agent-*`).
    pub agent_branch_like: bool,
}

pub fn parse_worktrees(porcelain: &str) -> Vec<Worktree> {
    let mut out = Vec::new();
    let mut cur: Option<Worktree> = None;
    for line in porcelain.lines() {
        let line = line.trim();
        if line.is_empty() {
            if let Some(w) = cur.take() {
                out.push(w);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(w) = cur.take() {
                out.push(w);
            }
            cur = Some(Worktree {
                path: path.to_string(),
                branch: None,
                head: None,
                bare: false,
                detached: false,
                agent_branch_like: false,
            });
        } else if let Some(rest) = line.strip_prefix("HEAD ") {
            if let Some(w) = cur.as_mut() {
                w.head = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("branch ") {
            if let Some(w) = cur.as_mut() {
                let b = rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string();
                w.agent_branch_like = b.starts_with("agent-");
                w.branch = Some(b);
            }
        } else if line == "bare" {
            if let Some(w) = cur.as_mut() {
                w.bare = true;
            }
        } else if line == "detached" {
            if let Some(w) = cur.as_mut() {
                w.detached = true;
            }
        }
    }
    if let Some(w) = cur.take() {
        out.push(w);
    }
    out
}

/// List git worktrees for `repo` on the SSH host.
pub async fn list_worktrees(profile: &Profile, repo: &str) -> Result<Vec<Worktree>, String> {
    if repo.trim().is_empty() {
        return Err("repository path is required".into());
    }
    let cmd = format!(
        "git -C {} worktree list --porcelain",
        shell_quote(repo.trim())
    );
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("SSH exec failed: {e:#}"))?;
    if out.exit_code.unwrap_or(255) != 0 {
        return Err(format!("git worktree list failed: {}", out.stdout.trim()));
    }
    Ok(parse_worktrees(&out.stdout))
}

/// Remove a worktree on the SSH host (`git worktree remove [--force]`).
/// Refuses to remove the main worktree (the first listed path).
pub async fn remove_worktree(
    profile: &Profile,
    repo: &str,
    path: &str,
    force: bool,
) -> Result<(), String> {
    let all = list_worktrees(profile, repo).await?;
    let Some(main) = all.first() else {
        return Err("no worktrees found".into());
    };
    let norm = |p: &str| p.trim_end_matches('/').to_string();
    if norm(&main.path) == norm(path) {
        return Err("refusing to remove the main worktree".into());
    }
    if !all.iter().any(|w| norm(&w.path) == norm(path)) {
        return Err(format!("{path} is not a registered worktree of {repo}"));
    }
    let mut cmd = format!(
        "git -C {} worktree remove {}",
        shell_quote(repo.trim()),
        shell_quote(path.trim())
    );
    if force {
        cmd.push_str(" --force");
    }
    let out = ssh::exec(profile, &cmd)
        .await
        .map_err(|e| format!("SSH exec failed: {e:#}"))?;
    if out.exit_code.unwrap_or(255) != 0 {
        return Err(format!("git worktree remove failed: {}", out.stdout.trim()));
    }
    Ok(())
}

/// Parse Claude Code JSONL transcripts (assistant messages carry per-turn
/// `message.usage` tokens and optionally `total_cost_usd` on result lines).
pub fn parse_claude_jsonl(text: &str) -> AgentUsage {
    let mut u = AgentUsage::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(usage) = v.pointer("/message/usage") {
            u.input_tokens += usage
                .get("input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0)
                + usage
                    .get("cache_creation_input_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0)
                + usage
                    .get("cache_read_input_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
            u.output_tokens += usage
                .get("output_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
        }
        if let Some(cost) = v.get("total_cost_usd").and_then(|x| x.as_f64()) {
            u.cost_usd = Some(cost);
        }
    }
    if u.total_tokens == 0 {
        u.total_tokens = u.input_tokens + u.output_tokens;
    }
    u
}

/// Parse Codex rollout JSONL (`token_count` events with cumulative
/// `total_token_usage`). Last cumulative event wins.
pub fn parse_codex_jsonl(text: &str) -> AgentUsage {
    let mut u = AgentUsage::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let payload = v.get("payload").unwrap_or(&v);
        let total = payload
            .pointer("/info/total_token_usage")
            .or_else(|| payload.get("total_token_usage"));
        if let Some(t) = total {
            u.input_tokens = t
                .get("input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(u.input_tokens);
            u.output_tokens = t
                .get("output_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(u.output_tokens);
            u.total_tokens = t
                .get("total_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(u.total_tokens);
        }
    }
    if u.total_tokens == 0 {
        u.total_tokens = u.input_tokens + u.output_tokens;
    }
    u
}

/// Fetch the newest Claude/Codex transcript tail from the SSH host.
async fn fetch_log_transcript(profile: &Profile, kind: AgentKind) -> Result<String, String> {
    let cmd = match kind {
        AgentKind::Claude => {
            "f=$(ls -t \"$HOME\"/.claude/projects/*/*.jsonl 2>/dev/null | head -1); [ -n \"$f\" ] && tail -n 3000 \"$f\" || true"
        }
        AgentKind::Codex => {
            "f=$(ls -t \"$HOME\"/.codex/sessions/*/*/*/*.jsonl 2>/dev/null | head -1); [ -n \"$f\" ] && tail -n 3000 \"$f\" || true"
        }
    };
    let out = ssh::exec(profile, cmd)
        .await
        .map_err(|e| format!("SSH exec failed: {e:#}"))?;
    Ok(out.stdout)
}

/// Read the newest Claude/Codex transcript and return both token usage and
/// the latest explicit attention event (turn complete / approval request).
pub async fn log_state(
    profile: &Profile,
    kind: AgentKind,
) -> Result<(Option<AgentUsage>, Option<AttentionSignal>), String> {
    let text = fetch_log_transcript(profile, kind).await?;
    if text.trim().is_empty() {
        return Ok((None, None));
    }
    let usage = match kind {
        AgentKind::Claude => parse_claude_jsonl(&text),
        AgentKind::Codex => parse_codex_jsonl(&text),
    };
    let usage = if usage.is_empty() { None } else { Some(usage) };
    let attention = attention::parse_agent_jsonl_attention(&text);
    Ok((usage, attention))
}

/// Read the newest Claude/Codex session transcript from the SSH host and
/// parse token/cost usage. Returns None when no transcript is present.
pub async fn usage_from_logs(
    profile: &Profile,
    kind: AgentKind,
) -> Result<Option<AgentUsage>, String> {
    Ok(log_state(profile, kind).await?.0)
}

/// Infer the agent kind from a tmux session name (`agent-claude-*` / `agent-codex-*`).
pub fn kind_from_session(session: &str) -> Option<AgentKind> {
    if session.starts_with("agent-claude-") {
        Some(AgentKind::Claude)
    } else if session.starts_with("agent-codex-") {
        Some(AgentKind::Codex)
    } else {
        None
    }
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
        assert_eq!(
            session_name(AgentKind::Claude, "fix1").unwrap(),
            "agent-claude-fix1"
        );
        assert_eq!(
            worktree_path("/srv/app", "feat-x").unwrap(),
            "/srv/app-worktrees/feat-x"
        );
    }

    #[test]
    fn start_command_creates_worktree_and_tmux_session() {
        let cmd =
            start_command(AgentKind::Claude, "fix1", Some("/srv/app"), Some("feat-1")).unwrap();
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
    #[test]
    fn parses_agent_usage_and_worktree_listing() {
        let cap = "build done\nTotal tokens: 1,250 input, 340 output\nTotal cost: $0.0142\n";
        let u = parse_usage(cap);
        assert_eq!(u.input_tokens, 1250);
        assert_eq!(u.output_tokens, 340);
        assert_eq!(u.total_tokens, 1590);
        assert!((u.cost_usd.unwrap() - 0.0142).abs() < 1e-9);
        let codex = parse_usage("tokens used\n12,345\n");
        assert_eq!(codex.total_tokens, 12345);
        assert!(parse_usage("nothing here").is_empty());

        let porcelain = "worktree /srv/app\nHEAD aaaa\nbranch refs/heads/main\n\nworktree /srv/app-worktrees/feat-1\nHEAD bbbb\nbranch refs/heads/agent-claude-feat-1\n\nworktree /srv/app-detached\nHEAD cccc\ndetached\n";
        let wts = parse_worktrees(porcelain);
        assert_eq!(wts.len(), 3);
        assert_eq!(wts[0].branch.as_deref(), Some("main"));
        assert!(!wts[0].agent_branch_like);
        assert_eq!(wts[1].path, "/srv/app-worktrees/feat-1");
        assert!(wts[1].agent_branch_like);
        assert!(wts[2].detached);
    }
    #[test]
    fn parses_claude_and_codex_jsonl_usage() {
        let claude = concat!(
            "{\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_input_tokens\":50}}}\n",
            "{\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n",
            "{\"type\":\"result\",\"total_cost_usd\":0.0123}\n"
        );
        let u = parse_claude_jsonl(claude);
        assert_eq!(u.input_tokens, 160);
        assert_eq!(u.output_tokens, 25);
        assert_eq!(u.total_tokens, 185);
        assert!((u.cost_usd.unwrap() - 0.0123).abs() < 1e-9);

        let codex = concat!(
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"output_tokens\":5,\"total_tokens\":15}}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"output_tokens\":50,\"total_tokens\":150}}}}\n"
        );
        let u = parse_codex_jsonl(codex);
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.output_tokens, 50);
        assert_eq!(u.total_tokens, 150);
        assert_eq!(
            kind_from_session("agent-claude-fix1"),
            Some(AgentKind::Claude)
        );
        assert_eq!(kind_from_session("agent-codex-a"), Some(AgentKind::Codex));
        assert_eq!(kind_from_session("agent-other-x"), None);
    }
}
