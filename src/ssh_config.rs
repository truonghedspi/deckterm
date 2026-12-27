//! OpenSSH `~/.ssh/config` parser: import host aliases as deckterm profiles
//! and honour `ProxyJump` for outgoing SSH connections.

use std::path::{Path, PathBuf};

use crate::config::Profile;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshHost {
    pub alias: String,
    pub host_name: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<String>,
    pub proxy_jump: Option<String>,
}

impl SshHost {
    pub fn effective_host(&self) -> String {
        self.host_name.clone().unwrap_or_else(|| self.alias.clone())
    }
}

/// Parse an OpenSSH client config. Wildcard-only `Host *` blocks act as
/// defaults; concrete aliases become hosts. First value wins per OpenSSH.
pub fn parse(text: &str) -> Vec<SshHost> {
    let mut hosts: Vec<SshHost> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut defaults = SshHost::default();
    let mut have_defaults = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c == '=' || c.is_whitespace()) {
            Some((k, rest)) => (
                k.trim().to_ascii_lowercase(),
                rest.trim().trim_start_matches('=').trim(),
            ),
            None => continue,
        };
        // Strip surrounding quotes on simple values.
        let value = value.trim_matches('"');
        if key == "host" {
            current.clear();
            for pat in value.split_whitespace() {
                if pat == "*" || pat.contains('?') || pat.contains('!') {
                    continue;
                }
                hosts.push(SshHost {
                    alias: pat.to_string(),
                    ..Default::default()
                });
                current.push(hosts.len() - 1);
            }
            if value.split_whitespace().any(|p| p == "*") {
                have_defaults = true;
            }
            continue;
        }
        if key == "match" {
            current.clear();
            continue;
        }
        let apply = |h: &mut SshHost| match key.as_str() {
            "hostname" if h.host_name.is_none() => h.host_name = Some(value.to_string()),
            "user" if h.user.is_none() => h.user = Some(value.to_string()),
            "port" if h.port.is_none() => h.port = value.parse::<u16>().ok(),
            "identityfile" => h
                .identity_files
                .push(expand_tilde(value).to_string_lossy().into_owned()),
            "proxyjump" if h.proxy_jump.is_none() => h.proxy_jump = Some(value.to_string()),
            _ => {}
        };
        if current.is_empty() {
            if have_defaults {
                apply(&mut defaults);
            }
        } else {
            for &i in &current {
                apply(&mut hosts[i]);
            }
        }
    }
    // Apply global defaults to fields not set per host.
    if have_defaults {
        for h in &mut hosts {
            if h.host_name.is_none() {
                h.host_name = defaults.host_name.clone();
            }
            if h.user.is_none() {
                h.user = defaults.user.clone();
            }
            if h.port.is_none() {
                h.port = defaults.port;
            }
            if h.identity_files.is_empty() {
                h.identity_files = defaults.identity_files.clone();
            }
            if h.proxy_jump.is_none() {
                h.proxy_jump = defaults.proxy_jump.clone();
            }
        }
    }
    hosts
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(p)
}

fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("DECKTERM_SSH_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ssh")
        .join("config")
}

pub fn load_default() -> Vec<SshHost> {
    std::fs::read_to_string(default_config_path())
        .map(|t| parse(&t))
        .unwrap_or_default()
}

/// Look up a concrete alias in the user's SSH config (last matching rule's
/// first-set fields; exact alias preferred).
pub fn resolve_alias(alias: &str) -> Option<SshHost> {
    load_default().into_iter().find(|h| h.alias == alias)
}

/// Resolve a ProxyJump target spec (`user@host:port`, `alias`, `none`).
fn jump_target(spec: &str, base: &Profile) -> Option<Profile> {
    let spec = spec.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("none") {
        return None;
    }
    let spec = spec.split(',').next().unwrap_or(spec).trim();
    if spec.starts_with("ssh://") {
        // Supported minimal form ssh://user@host:port
        let rest = &spec[6..];
        let (user, hostport) = match rest.split_once('@') {
            Some((u, h)) => (Some(u.to_string()), h),
            None => (None, rest),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()),
            None => (hostport.to_string(), None),
        };
        return Some(Profile {
            name: format!("jump-{host}"),
            host,
            user: user
                .or_else(|| Some(base.user.clone()))
                .unwrap_or_else(|| "ubuntu".into()),
            port: port.unwrap_or(22),
            key: base.key.clone(),
            password: base.password.clone(),
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        });
    }
    if let Some(h) = resolve_alias(spec) {
        let mut p = base.clone();
        p.name = format!("jump-{}", h.alias);
        p.host = h.effective_host();
        p.user = h.user.unwrap_or_else(|| base.user.clone());
        p.port = h.port.unwrap_or(22);
        if let Some(key) = h.identity_files.first() {
            p.key = Some(expand_tilde(key));
        }
        return Some(p);
    }
    let (user, rest) = match spec.split_once('@') {
        Some((u, r)) => (Some(u.to_string()), r),
        None => (None, spec),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse::<u16>().ok()),
        _ => (rest.to_string(), None),
    };
    if host.is_empty() {
        return None;
    }
    let mut p = base.clone();
    p.name = format!("jump-{host}");
    p.host = host;
    p.user = user.unwrap_or_else(|| base.user.clone());
    p.port = port.unwrap_or(22);
    Some(p)
}

/// ProxyJump target for an outgoing profile host (from `~/.ssh/config`),
/// looking up the profile host as an alias or by matching HostName.
pub fn proxy_jump_for(profile: &Profile) -> Option<Profile> {
    if profile.local || profile.name.starts_with("jump-") {
        return None;
    }
    let hosts = load_default();
    let h = hosts
        .iter()
        .find(|h| h.alias == profile.host && h.proxy_jump.is_some())
        .or_else(|| {
            hosts.iter().find(|h| {
                h.host_name.as_deref() == Some(profile.host.as_str()) && h.proxy_jump.is_some()
            })
        })?;
    let jump = h.proxy_jump.as_deref()?;
    jump_target(jump, profile)
}

/// Import concrete hosts from a config file as profiles, skipping names that
/// already exist. Returns the newly added profiles.
pub fn import_from_path(path: &Path, existing: &[Profile]) -> Result<Vec<Profile>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for h in parse(&text) {
        if existing.iter().any(|p| p.name == h.alias)
            || out.iter().any(|p: &Profile| p.name == h.alias)
        {
            continue;
        }
        let key = h.identity_files.first().map(|p| expand_tilde(p));
        if let Some(k) = &key {
            if !k.exists() {
                // Keep the configured path; connection errors will explain.
            }
        }
        out.push(Profile {
            name: h.alias.clone(),
            host: h.effective_host(),
            user: h.user.unwrap_or_else(|| "ubuntu".into()),
            port: h.port.unwrap_or(22),
            key,
            password: None,
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        });
    }
    Ok(out)
}

pub fn import_default(existing: &[Profile]) -> Result<Vec<Profile>, String> {
    import_from_path(&default_config_path(), existing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hosts_defaults_and_proxyjump() {
        let text = r#"
Host web1 web2
  HostName 10.0.0.10
  User ubuntu
  Port 2222
  IdentityFile ~/.ssh/id_web
  ProxyJump bastion

Host bastion
  HostName 203.0.113.5
  User ec2-user
  IdentityFile ~/.ssh/id_bastion
  ProxyJump none

Host *
  User defaultuser
  ServerAliveInterval 30
"#;
        let hosts = parse(text);
        assert_eq!(hosts.len(), 3);
        let web = &hosts[0];
        assert_eq!(web.alias, "web1");
        assert_eq!(web.effective_host(), "10.0.0.10");
        assert_eq!(web.user.as_deref(), Some("ubuntu"));
        assert_eq!(web.port, Some(2222));
        assert_eq!(web.proxy_jump.as_deref(), Some("bastion"));
        assert!(web.identity_files[0].ends_with(".ssh/id_web"));
        assert_eq!(hosts[1].alias, "web2");
        assert_eq!(hosts[2].alias, "bastion");
        let bast = &hosts[2];
        assert_eq!(bast.proxy_jump.as_deref(), Some("none"));
        assert_eq!(bast.port, None);
    }

    #[test]
    fn jump_target_parses_specs_and_import_skips_existing() {
        let base = Profile {
            name: "web1".into(),
            host: "web1".into(),
            user: "ubuntu".into(),
            port: 22,
            key: Some(PathBuf::from("/keys/id")),
            password: None,
            command: None,
            shell: None,
            local: false,
            env: Default::default(),
            environment: None,
            start_dir: None,
        };
        let j = jump_target("ec2-user@203.0.113.5:2200", &base).unwrap();
        assert_eq!(j.host, "203.0.113.5");
        assert_eq!(j.user, "ec2-user");
        assert_eq!(j.port, 2200);
        assert_eq!(j.key.as_deref(), Some(Path::new("/keys/id")));
        let u = jump_target("ssh://admin@jump.example:2222", &base).unwrap();
        assert_eq!(u.user, "admin");
        assert_eq!(u.host, "jump.example");
        assert_eq!(u.port, 2222);
        assert!(jump_target("none", &base).is_none());

        let path = std::env::temp_dir().join(format!("deckterm-sshcfg-{}", std::process::id()));
        std::fs::write(
            &path,
            "Host alpha\n HostName 1.2.3.4\n User me\n Port 2200\n IdentityFile /tmp/k\nHost web1\n HostName 5.6.7.8\n",
        )
        .unwrap();
        let existing = vec![base.clone()];
        let added = import_from_path(&path, &existing).unwrap();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].name, "alpha");
        assert_eq!(added[0].host, "1.2.3.4");
        assert_eq!(added[0].user, "me");
        assert_eq!(added[0].port, 2200);
        assert_eq!(added[0].key.as_deref(), Some(Path::new("/tmp/k")));
        let _ = std::fs::remove_file(&path);
    }
}
