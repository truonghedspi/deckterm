//! Remote resource monitoring over SSH (`/proc`, `df`, `ps`) with threshold
//! alerts (CPU / memory / disk). Runs on Linux hosts (EC2, containers).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::Profile;
use crate::settings::AppSettings;
use crate::ssh;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub command: String,
    pub cpu_percent: f64,
    pub mem_percent: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub cpu_percent: f64,
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub mem_used_percent: f64,
    pub disk_total_kb: u64,
    pub disk_used_kb: u64,
    pub disk_used_percent: f64,
    pub load: [f64; 3],
    pub processes: Vec<ProcessInfo>,
}

impl Metrics {
    pub fn mem_used_kb(&self) -> u64 {
        self.mem_total_kb.saturating_sub(self.mem_available_kb)
    }

    pub fn alerts(&self, s: &AppSettings) -> Vec<String> {
        let mut out = Vec::new();
        if self.cpu_percent >= s.cpu_alert_percent {
            out.push(format!(
                "CPU {:.0}% ≥ {:.0}%",
                self.cpu_percent, s.cpu_alert_percent
            ));
        }
        if self.mem_used_percent >= s.mem_alert_percent {
            out.push(format!(
                "Memory {:.0}% ≥ {:.0}%",
                self.mem_used_percent, s.mem_alert_percent
            ));
        }
        if self.disk_used_percent >= s.disk_alert_percent {
            out.push(format!(
                "Disk {:.0}% ≥ {:.0}%",
                self.disk_used_percent, s.disk_alert_percent
            ));
        }
        out
    }
}

pub fn command() -> &'static str {
    "echo @@CPU; head -1 /proc/stat 2>/dev/null; \
     echo @@MEM; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>/dev/null; \
     echo @@DISK; df -Pk / 2>/dev/null | tail -1; \
     echo @@LOAD; cat /proc/loadavg 2>/dev/null; \
     echo @@PS; ps -eo pid=,comm=,pcpu=,pmem= --sort=-pcpu 2>/dev/null | head -5"
}

fn parse_cpu_line(line: &str) -> Option<f64> {
    let vals: Vec<f64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse::<f64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals.get(3).copied().unwrap_or(0.0) + vals.get(4).copied().unwrap_or(0.0);
    let total: f64 = vals.iter().sum();
    if total <= 0.0 {
        return None;
    }
    Some(((total - idle) / total * 100.0).clamp(0.0, 100.0))
}

fn parse_process(line: &str) -> Option<ProcessInfo> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let pid = parts[0].parse::<u32>().ok()?;
    let cpu = parts[parts.len() - 2].parse::<f64>().ok()?;
    let mem = parts[parts.len() - 1].parse::<f64>().ok()?;
    let command = parts[1..parts.len() - 2].join(" ");
    Some(ProcessInfo {
        pid,
        command,
        cpu_percent: cpu,
        mem_percent: mem,
    })
}

/// Parse the combined remote probe output.
pub fn parse_metrics(output: &str) -> Metrics {
    let mut m = Metrics::default();
    let mut section = "";
    for raw in output.lines() {
        let line = raw.trim();
        match line {
            "@@CPU" => {
                section = "cpu";
                continue;
            }
            "@@MEM" => {
                section = "mem";
                continue;
            }
            "@@DISK" => {
                section = "disk";
                continue;
            }
            "@@LOAD" => {
                section = "load";
                continue;
            }
            "@@PS" => {
                section = "ps";
                continue;
            }
            _ => {}
        }
        if line.is_empty() {
            continue;
        }
        match section {
            "cpu" => {
                if let Some(p) = parse_cpu_line(line) {
                    m.cpu_percent = p;
                }
            }
            "mem" => {
                if let Some((k, v)) = line.split_once(':') {
                    let kb = v
                        .trim()
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .unwrap_or(0);
                    match k.trim() {
                        "MemTotal" => m.mem_total_kb = kb,
                        "MemAvailable" => m.mem_available_kb = kb,
                        _ => {}
                    }
                }
            }
            "disk" => {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 5 {
                    let n = parts.len();
                    m.disk_total_kb = parts[n - 5].parse().unwrap_or(0);
                    m.disk_used_kb = parts[n - 4].parse().unwrap_or(0);
                    let cap = parts[n - 2].trim_end_matches('%');
                    m.disk_used_percent = cap.parse().unwrap_or(0.0);
                }
            }
            "load" => {
                let vals: Vec<f64> = line
                    .split_whitespace()
                    .take(3)
                    .filter_map(|x| x.parse().ok())
                    .collect();
                if vals.len() == 3 {
                    m.load = [vals[0], vals[1], vals[2]];
                }
            }
            "ps" => {
                if let Some(p) = parse_process(line) {
                    m.processes.push(p);
                }
            }
            _ => {}
        }
    }
    if m.mem_total_kb > 0 {
        m.mem_used_percent = ((m.mem_total_kb.saturating_sub(m.mem_available_kb)) as f64
            / m.mem_total_kb as f64)
            * 100.0;
    }
    m
}

/// Fetch current metrics from an SSH host.
pub async fn collect(profile: &Profile) -> Result<Metrics, String> {
    if profile.local {
        return Err("monitoring requires an SSH profile".into());
    }
    let out = ssh::exec(profile, command())
        .await
        .map_err(|e| format!("monitor SSH exec failed: {e:#}"))?;
    if out.exit_code.unwrap_or(0) != 0 && out.stdout.trim().is_empty() {
        return Err(format!(
            "monitor command failed (exit {:?}): {}",
            out.exit_code, out.stdout
        ));
    }
    Ok(parse_metrics(&out.stdout))
}

/// Persist per-profile monitoring histories (up to 60 samples each) as JSON.
pub fn save_histories(
    path: &Path,
    histories: &HashMap<String, Vec<Metrics>>,
) -> Result<(), String> {
    let text = serde_json::to_string_pretty(histories).map_err(|e| e.to_string())?;
    crate::fsutil::write_atomic_backup(path, text.as_bytes())
        .map_err(|e| format!("saving monitor history: {e}"))
}

pub fn load_histories(path: &Path) -> HashMap<String, Vec<Metrics>> {
    crate::fsutil::read_with_backup(path, |t| {
        serde_json::from_str::<HashMap<String, Vec<Metrics>>>(t).map_err(|e| e.to_string())
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histories_roundtrip_json() {
        let path =
            std::env::temp_dir().join(format!("deckterm-mon-hist-{}.json", std::process::id()));
        let mut map: HashMap<String, Vec<Metrics>> = HashMap::new();
        map.insert(
            "prod".into(),
            vec![Metrics {
                cpu_percent: 42.5,
                ..Default::default()
            }],
        );
        save_histories(&path, &map).unwrap();
        let loaded = load_histories(&path);
        assert_eq!(loaded["prod"][0].cpu_percent, 42.5);
        assert!(load_histories(&path.with_extension("missing")).is_empty());
        let _ = std::fs::remove_file(&path);
    }

    const SAMPLE: &str = "@@CPU\ncpu  100 0 50 850 0 0 0 0 0 0\n@@MEM\nMemTotal: 1000 kB\nMemAvailable: 250 kB\n@@DISK\n/dev/root 10000 4000 6000 40% /\n@@LOAD\n0.50 0.25 0.10 1/100 123\n@@PS\n  42 node 12.5 3.0\n  7 systemd 1.0 2.0\n";

    #[test]
    fn parses_linux_probe_output() {
        let m = parse_metrics(SAMPLE);
        assert!((m.cpu_percent - 15.0).abs() < 1e-6);
        assert_eq!(m.mem_total_kb, 1000);
        assert_eq!(m.mem_available_kb, 250);
        assert!((m.mem_used_percent - 75.0).abs() < 1e-6);
        assert_eq!(m.disk_total_kb, 10000);
        assert_eq!(m.disk_used_kb, 4000);
        assert!((m.disk_used_percent - 40.0).abs() < 1e-6);
        assert_eq!(m.load, [0.5, 0.25, 0.1]);
        assert_eq!(m.processes.len(), 2);
        assert_eq!(m.processes[0].pid, 42);
        assert_eq!(m.processes[0].command, "node");
        assert_eq!(m.processes[0].cpu_percent, 12.5);
    }

    #[test]
    fn alerts_use_thresholds() {
        let m = parse_metrics(SAMPLE);
        let mut s = AppSettings::default();
        assert!(m.alerts(&s).is_empty());
        s.cpu_alert_percent = 10.0;
        s.mem_alert_percent = 70.0;
        s.disk_alert_percent = 40.0;
        let alerts = m.alerts(&s);
        assert_eq!(alerts.len(), 3);
        assert!(alerts[0].contains("CPU"));
        assert!(alerts[1].contains("Memory"));
        assert!(alerts[2].contains("Disk"));
    }
}
