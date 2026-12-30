//! Self-updater: checks the latest GitHub release, downloads the portable
//! Windows build, verifies its SHA-256 checksum, extracts the executable and
//! stages it to be installed + relaunched when the app exits.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flate2::read::DeflateDecoder;
use ring::digest;
use serde_json::Value;

pub const RELEASES_API: &str = "https://api.github.com/repos/truonghedspi/deckterm/releases/latest";

/// Progress/result messages sent from the background update worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEvent {
    Checking,
    UpToDate {
        version: String,
    },
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Ready(StagedUpdate),
    Failed(String),
}

/// Paths for a downloaded, verified update waiting for app exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    /// Verified replacement executable in the update working directory.
    pub source: PathBuf,
    /// Executable to replace once the current process has exited.
    pub target: PathBuf,
    /// Directory holding the staged files and helper script.
    pub work_dir: PathBuf,
}

/// Inputs for [`check_and_stage`]. Exposed so tests can point at a local
/// release server instead of GitHub.
pub struct UpdateSpec<'a> {
    pub api_url: &'a str,
    pub current_version: &'a str,
    pub exe_name: &'a str,
    pub asset_suffix: &'a str,
    pub target_exe: &'a Path,
    pub work_dir: &'a Path,
}

fn platform_asset_suffix() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("-windows-x64-portable.zip")
    }
    #[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
    {
        None
    }
}

/// Check GitHub for a newer release and stage it for install on exit. Returns
/// `Ok(None)` when the current version is already the latest release.
pub fn check_and_stage_latest(
    cfg_path: &Path,
    current_version: &str,
    progress: &mut dyn FnMut(UpdateEvent),
) -> Result<Option<StagedUpdate>, String> {
    let target =
        std::env::current_exe().map_err(|e| format!("cannot locate deckterm executable: {e}"))?;
    let exe_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "deckterm executable has no file name".to_string())?
        .to_string();
    let Some(asset_suffix) = platform_asset_suffix() else {
        return Err("automatic updates are only supported on Windows x64 portable builds".into());
    };
    let work_dir = cfg_path.with_extension("update");
    let spec = UpdateSpec {
        api_url: RELEASES_API,
        current_version,
        exe_name: &exe_name,
        asset_suffix,
        target_exe: &target,
        work_dir: &work_dir,
    };
    check_and_stage(&spec, progress)
}

/// Fetch the latest release, and if it is newer than `spec.current_version`,
/// download + verify the portable zip and extract `spec.exe_name` into
/// `spec.work_dir`, ready to be installed when the app exits.
pub fn check_and_stage(
    spec: &UpdateSpec<'_>,
    progress: &mut dyn FnMut(UpdateEvent),
) -> Result<Option<StagedUpdate>, String> {
    progress(UpdateEvent::Checking);
    let check_agent = http_agent(Duration::from_secs(20));
    let body = get_text(&check_agent, spec.api_url)?;
    let release: Value = serde_json::from_str(&body)
        .map_err(|e| format!("release check returned invalid JSON: {e}"))?;
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "release check response has no tag_name".to_string())?;
    let version = normalize_version(tag);
    if parse_version(&version).is_none() {
        return Err(format!("release tag '{tag}' is not a valid version"));
    }
    if release.get("prerelease").and_then(Value::as_bool) == Some(true) {
        progress(UpdateEvent::UpToDate {
            version: version.clone(),
        });
        return Ok(None);
    }
    if !is_newer(spec.current_version, &version) {
        progress(UpdateEvent::UpToDate {
            version: version.clone(),
        });
        return Ok(None);
    }

    let assets: Vec<(String, String)> = release
        .get("assets")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?;
                    let url = a.get("browser_download_url")?.as_str()?;
                    Some((name.to_string(), url.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let asset = select_asset(&assets, spec.asset_suffix)
        .ok_or_else(|| format!("release {tag} has no portable build for this platform"))?;
    let checksum_url = assets
        .iter()
        .find(|(name, _)| name == &format!("{}.sha256", asset.name))
        .map(|(_, url)| url.clone())
        .unwrap_or_else(|| format!("{}.sha256", asset.url));

    let checksum_body = get_text(&check_agent, &checksum_url)?;
    let expected = parse_sha256(&checksum_body)
        .ok_or_else(|| "release checksum file does not contain a SHA-256 hash".to_string())?;

    fs::create_dir_all(spec.work_dir)
        .map_err(|e| format!("cannot create update directory: {e}"))?;
    let zip_path = spec
        .work_dir
        .join(format!("{}.{}.part", asset.name, std::process::id()));
    let download_agent = http_agent(Duration::from_secs(300));
    let actual = download_with_sha256(&download_agent, &asset.url, &zip_path, &version, progress)?;
    if actual != expected {
        let _ = fs::remove_file(&zip_path);
        return Err(format!(
            "update checksum mismatch for {} (expected {expected}, got {actual})",
            asset.name
        ));
    }

    let source = spec
        .work_dir
        .join(format!("{}-{version}.new", spec.exe_name));
    let extract_result = extract_zip_entry(&zip_path, spec.exe_name, &source);
    let _ = fs::remove_file(&zip_path);
    extract_result?;

    let staged = StagedUpdate {
        version,
        source,
        target: spec.target_exe.to_path_buf(),
        work_dir: spec.work_dir.to_path_buf(),
    };
    progress(UpdateEvent::Ready(staged.clone()));
    Ok(Some(staged))
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    config.into()
}

fn get_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("update URL must start with http:// or https://".into());
    }
    let mut resp = agent
        .get(url)
        .header(
            "User-Agent",
            concat!("deckterm/", env!("CARGO_PKG_VERSION")),
        )
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("update request failed: {e}"))?;
    let status = resp.status().as_u16();
    let mut text = String::new();
    resp.body_mut()
        .as_reader()
        .take(2 * 1024 * 1024)
        .read_to_string(&mut text)
        .map_err(|e| format!("reading update response: {e}"))?;
    if !(200..300).contains(&status) {
        let snippet: String = text.chars().take(200).collect();
        return Err(format!(
            "update server returned HTTP {status}: {}",
            snippet.trim()
        ));
    }
    Ok(text)
}

fn download_with_sha256(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    version: &str,
    progress: &mut dyn FnMut(UpdateEvent),
) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("update download URL must start with http:// or https://".into());
    }
    let mut resp = agent
        .get(url)
        .header(
            "User-Agent",
            concat!("deckterm/", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| format!("update download failed: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("update download returned HTTP {status}"));
    }
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut file = File::create(dest).map_err(|e| format!("cannot create update file: {e}"))?;
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = digest::Context::new(&digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    progress(UpdateEvent::Downloading {
        version: version.to_string(),
        downloaded: 0,
        total,
    });
    let result = (|| -> Result<(), String> {
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("reading update download: {e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("writing update file: {e}"))?;
            hasher.update(&buf[..n]);
            downloaded += n as u64;
            if last_emit.elapsed() >= Duration::from_millis(150) {
                progress(UpdateEvent::Downloading {
                    version: version.to_string(),
                    downloaded,
                    total,
                });
                last_emit = Instant::now();
            }
        }
        file.sync_all()
            .map_err(|e| format!("flushing update file: {e}"))?;
        Ok(())
    })();
    if let Err(e) = result {
        drop(file);
        let _ = fs::remove_file(dest);
        return Err(e);
    }
    progress(UpdateEvent::Downloading {
        version: version.to_string(),
        downloaded,
        total,
    });
    let hash = hasher.finish();
    Ok(hex(hash.as_ref()))
}

fn normalize_version(v: &str) -> String {
    v.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_version(v: &str) -> Option<([u64; 3], Option<&str>)> {
    let trimmed = v.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match trimmed.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (trimmed, None),
    };
    let core = core.split('+').next().unwrap_or(core);
    let mut parts = [0u64; 3];
    let mut count = 0usize;
    for part in core.split('.') {
        if count >= 3 || part.is_empty() {
            return None;
        }
        parts[count] = part.parse().ok()?;
        count += 1;
    }
    (count > 0).then_some((parts, pre))
}

/// True when `remote` is a newer release version than `current`.
pub fn is_newer(current: &str, remote: &str) -> bool {
    let (Some((c, c_pre)), Some((r, r_pre))) = (parse_version(current), parse_version(remote))
    else {
        return false;
    };
    if r != c {
        return r > c;
    }
    match (c_pre, r_pre) {
        (None, Some(_)) => false,
        (Some(_), None) => true,
        (Some(a), Some(b)) => b > a,
        (None, None) => false,
    }
}

struct Asset {
    name: String,
    url: String,
}

fn select_asset(assets: &[(String, String)], suffix: &str) -> Option<Asset> {
    assets
        .iter()
        .find(|(name, _)| {
            name.starts_with("deckterm-") && name.ends_with(suffix) && !name.ends_with(".sha256")
        })
        .map(|(name, url)| Asset {
            name: name.clone(),
            url: url.clone(),
        })
}

fn parse_sha256(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(token) = line.split_whitespace().next() else {
            continue;
        };
        if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(token.to_ascii_lowercase());
        }
    }
    None
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn read_u16(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

const MAX_EXE_SIZE: u64 = 512 * 1024 * 1024;

/// Extract one file (matched by basename) from a regular zip archive. Supports
/// stored and deflate entries, verifies CRC32 + size, and writes atomically.
fn extract_zip_entry(zip_path: &Path, exe_name: &str, dest: &Path) -> Result<(), String> {
    let mut file = File::open(zip_path).map_err(|e| format!("cannot open update archive: {e}"))?;
    let len = file
        .metadata()
        .map_err(|e| format!("cannot inspect update archive: {e}"))?
        .len();
    if len < 22 {
        return Err("update archive is too small".into());
    }
    let tail_len = len.min(65_557) as usize;
    let mut tail = vec![0u8; tail_len];
    file.seek(SeekFrom::Start(len - tail_len as u64))
        .map_err(|e| format!("seeking update archive: {e}"))?;
    file.read_exact(&mut tail)
        .map_err(|e| format!("reading update archive: {e}"))?;
    let eocd_pos = (0..=tail_len - 22)
        .rev()
        .find(|&i| tail.get(i..i + 4) == Some(&b"PK\x05\x06"[..]))
        .ok_or_else(|| "update archive is not a valid zip file".to_string())?;
    let eocd = &tail[eocd_pos..];
    let total_entries =
        read_u16(eocd, 10).ok_or_else(|| "corrupt zip directory".to_string())? as usize;
    let cd_size = read_u32(eocd, 12).ok_or_else(|| "corrupt zip directory".to_string())? as u64;
    let cd_offset = read_u32(eocd, 16).ok_or_else(|| "corrupt zip directory".to_string())? as u64;
    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err("zip64 update archives are not supported".into());
    }
    if cd_offset.checked_add(cd_size).is_none_or(|end| end > len) || cd_size > 64 * 1024 * 1024 {
        return Err("corrupt zip directory bounds".into());
    }
    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("seeking zip directory: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| format!("reading zip directory: {e}"))?;

    struct Entry {
        method: u16,
        crc: u32,
        comp_size: u64,
        uncomp_size: u64,
        local_offset: u64,
    }
    let mut found = None;
    let mut pos = 0usize;
    for _ in 0..total_entries {
        if cd.get(pos..pos + 4) != Some(&b"PK\x01\x02"[..]) {
            return Err("corrupt zip central directory entry".into());
        }
        let flags = read_u16(&cd, pos + 8).ok_or_else(|| "corrupt zip entry".to_string())?;
        let method = read_u16(&cd, pos + 10).ok_or_else(|| "corrupt zip entry".to_string())?;
        let crc = read_u32(&cd, pos + 16).ok_or_else(|| "corrupt zip entry".to_string())?;
        let comp_size =
            read_u32(&cd, pos + 20).ok_or_else(|| "corrupt zip entry".to_string())? as u64;
        let uncomp_size =
            read_u32(&cd, pos + 24).ok_or_else(|| "corrupt zip entry".to_string())? as u64;
        let name_len =
            read_u16(&cd, pos + 28).ok_or_else(|| "corrupt zip entry".to_string())? as usize;
        let extra_len =
            read_u16(&cd, pos + 30).ok_or_else(|| "corrupt zip entry".to_string())? as usize;
        let comment_len =
            read_u16(&cd, pos + 32).ok_or_else(|| "corrupt zip entry".to_string())? as usize;
        let local_offset =
            read_u32(&cd, pos + 42).ok_or_else(|| "corrupt zip entry".to_string())? as u64;
        let name_start = pos + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "corrupt zip entry".to_string())?;
        let name = cd
            .get(name_start..name_end)
            .ok_or_else(|| "corrupt zip entry name".to_string())?;
        let exe_bytes = exe_name.as_bytes();
        let matches = name == exe_bytes
            || (name.len() > exe_bytes.len()
                && name.ends_with(exe_bytes)
                && name[name.len() - exe_bytes.len() - 1] == b'/');
        if matches {
            if flags & 1 != 0 {
                return Err("update archive entry is encrypted".into());
            }
            if comp_size == 0xFFFF_FFFF || uncomp_size == 0xFFFF_FFFF {
                return Err("zip64 update archives are not supported".into());
            }
            found = Some(Entry {
                method,
                crc,
                comp_size,
                uncomp_size,
                local_offset,
            });
            break;
        }
        pos = name_end
            .checked_add(extra_len)
            .and_then(|p| p.checked_add(comment_len))
            .ok_or_else(|| "corrupt zip entry".to_string())?;
        if pos > cd.len() {
            return Err("corrupt zip entry bounds".into());
        }
    }
    let entry = found.ok_or_else(|| format!("update archive does not contain {exe_name}"))?;
    if entry.uncomp_size > MAX_EXE_SIZE || entry.comp_size > MAX_EXE_SIZE {
        return Err("update executable is unexpectedly large".into());
    }
    if entry.comp_size > len {
        return Err("corrupt zip entry size".into());
    }

    file.seek(SeekFrom::Start(entry.local_offset))
        .map_err(|e| format!("seeking zip entry: {e}"))?;
    let mut local = [0u8; 30];
    file.read_exact(&mut local)
        .map_err(|e| format!("reading zip entry header: {e}"))?;
    if &local[..4] != b"PK\x03\x04" {
        return Err("corrupt zip local header".into());
    }
    let local_name_len =
        read_u16(&local, 26).ok_or_else(|| "corrupt zip header".to_string())? as u64;
    let local_extra_len =
        read_u16(&local, 28).ok_or_else(|| "corrupt zip header".to_string())? as u64;
    let data_offset = entry
        .local_offset
        .checked_add(30)
        .and_then(|o| o.checked_add(local_name_len))
        .and_then(|o| o.checked_add(local_extra_len))
        .ok_or_else(|| "corrupt zip entry offset".to_string())?;
    if data_offset
        .checked_add(entry.comp_size)
        .is_none_or(|end| end > len)
    {
        return Err("corrupt zip entry bounds".into());
    }
    file.seek(SeekFrom::Start(data_offset))
        .map_err(|e| format!("seeking zip entry data: {e}"))?;
    let mut compressed = vec![0u8; entry.comp_size as usize];
    file.read_exact(&mut compressed)
        .map_err(|e| format!("reading zip entry data: {e}"))?;

    let data = match entry.method {
        0 => {
            if compressed.len() as u64 != entry.uncomp_size {
                return Err("corrupt stored zip entry size".into());
            }
            compressed
        }
        8 => {
            let mut out = Vec::with_capacity(entry.uncomp_size.min(16 * 1024 * 1024) as usize);
            DeflateDecoder::new(&compressed[..])
                .take(MAX_EXE_SIZE + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("cannot decompress update executable: {e}"))?;
            if out.len() as u64 != entry.uncomp_size {
                return Err("decompressed update executable has wrong size".into());
            }
            out
        }
        other => return Err(format!("unsupported zip compression method {other}")),
    };
    if crc32(&data) != entry.crc {
        return Err("update executable failed CRC verification".into());
    }
    crate::fsutil::write_atomic(dest, &data)
        .map_err(|e| format!("cannot write staged update: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

impl StagedUpdate {
    /// Install the staged executable after this process exits and relaunch it.
    /// On Windows the running executable is locked, so a detached PowerShell
    /// helper waits for the current PID, swaps the binary and starts the new
    /// version. `config_override` is forwarded as `--config` only when the app
    /// was started with a non-default config path.
    pub fn install_on_exit(&self, config_override: Option<&Path>) -> Result<(), String> {
        if !self.source.exists() {
            return Err("staged update executable is missing".into());
        }
        #[cfg(windows)]
        {
            self.install_windows(config_override)
        }
        #[cfg(not(windows))]
        {
            self.install_unix(config_override)
        }
    }

    #[cfg(windows)]
    fn install_windows(&self, config_override: Option<&Path>) -> Result<(), String> {
        let script = self
            .work_dir
            .join(format!("apply-update-{}.ps1", std::process::id()));
        const SCRIPT: &str = r#"param(
  [int]$WaitPid,
  [string]$Source,
  [string]$Target,
  [string]$ConfigPath = ""
)
$ErrorActionPreference = 'SilentlyContinue'
try { Wait-Process -Id $WaitPid -Timeout 120 } catch {}
Start-Sleep -Milliseconds 300
$copied = $false
for ($i = 0; $i -lt 60; $i++) {
  try {
    Copy-Item -LiteralPath $Source -Destination $Target -Force -ErrorAction Stop
    $copied = $true
    break
  } catch {
    Start-Sleep -Milliseconds 250
  }
}
if (Test-Path -LiteralPath $Target) {
  try {
    if ($ConfigPath -ne "") {
      Start-Process -FilePath $Target -ArgumentList ('--config "' + $ConfigPath + '"')
    } else {
      Start-Process -FilePath $Target
    }
  } catch {}
}
if ($copied) { Remove-Item -LiteralPath $Source -Force -ErrorAction SilentlyContinue }
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#;
        fs::write(&script, SCRIPT)
            .map_err(|e| format!("cannot write update helper script: {e}"))?;
        let mut cmd = crate::process::hidden_command("powershell");
        cmd.arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-File")
            .arg(&script)
            .arg("-WaitPid")
            .arg(std::process::id().to_string())
            .arg("-Source")
            .arg(&self.source)
            .arg("-Target")
            .arg(&self.target)
            .arg("-ConfigPath")
            .arg(config_override.unwrap_or(Path::new("")));
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("cannot launch update helper: {e}"))?;
        Ok(())
    }

    #[cfg(not(windows))]
    fn install_unix(&self, config_override: Option<&Path>) -> Result<(), String> {
        let temp = self
            .target
            .with_file_name(format!(".deckterm-update-{}", std::process::id()));
        fs::copy(&self.source, &temp).map_err(|e| format!("cannot stage update: {e}"))?;
        fs::rename(&temp, &self.target).map_err(|e| format!("cannot install update: {e}"))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.target, fs::Permissions::from_mode(0o755));
        let mut cmd = std::process::Command::new(&self.target);
        if let Some(cfg) = config_override {
            cmd.arg("--config").arg(cfg);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("cannot restart updated deckterm: {e}"))?;
        let _ = fs::remove_file(&self.source);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::collections::HashMap;
    use std::net::{SocketAddr, TcpListener};

    #[test]
    fn version_comparison_handles_tags_and_prereleases() {
        assert!(is_newer("0.7.0", "v0.7.1"));
        assert!(is_newer("0.7.0", "v0.10.0"));
        assert!(is_newer("0.7.0", "v1.0"));
        assert!(!is_newer("0.7.0", "v0.7.0"));
        assert!(!is_newer("0.7.0", "v0.6.9"));
        assert!(!is_newer("0.7.1", "v0.7.1-rc1"));
        assert!(is_newer("0.7.1-rc1", "v0.7.1"));
        assert!(is_newer("0.7.0-rc1", "v0.7.0"));
        assert!(!is_newer("0.7.0", "not-a-version"));
    }

    #[test]
    fn parses_checksum_file() {
        let hash = "a".repeat(64);
        assert_eq!(parse_sha256(&format!("{hash}  deckterm.zip\n")), Some(hash));
        assert_eq!(parse_sha256("not a hash"), None);
        assert_eq!(parse_sha256(&format!("{}  x", "z".repeat(64))), None);
    }

    fn sha256_hex(data: &[u8]) -> String {
        let hash = digest::digest(&digest::SHA256, data);
        hex(hash.as_ref())
    }

    fn make_zip(name: &str, data: &[u8], deflate: bool) -> Vec<u8> {
        let (method, payload) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            (8u16, enc.finish().unwrap())
        } else {
            (0u16, data.to_vec())
        };
        let crc = crc32(data);
        let mut out = Vec::new();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&payload);
        let central_offset = out.len() as u32;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let central_size = out.len() as u32 - central_offset;
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn spawn_routes(
        listener: TcpListener,
        routes: HashMap<String, (String, Vec<u8>)>,
        requests: usize,
    ) -> std::thread::JoinHandle<()> {
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            // Generous deadline: the Windows CI runner starves test threads
            // when ~180 tests run in parallel. A short deadline (10s) expired
            // before the client connected, dropping the listener mid-request
            // and surfacing as WSAECONNABORTED (os error 10053) in the client.
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut served = 0;
            while served < requests && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 1024];
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let text = String::from_utf8_lossy(&buf);
                        let path = text.split_whitespace().nth(1).unwrap_or("/");
                        let (status, content_type, body) = match routes.get(path) {
                            Some((ct, body)) => ("200 OK", ct.as_str(), body.clone()),
                            None => ("404 Not Found", "text/plain", b"not found".to_vec()),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                        served += 1;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    }

    fn release_routes(
        addr: SocketAddr,
        tag: &str,
        zip_name: &str,
        zip: &[u8],
        checksum: &str,
    ) -> HashMap<String, (String, Vec<u8>)> {
        let json = serde_json::json!({
            "tag_name": tag,
            "prerelease": false,
            "assets": [
                {
                    "name": zip_name,
                    "browser_download_url": format!("http://{addr}/asset.zip")
                },
                {
                    "name": format!("{zip_name}.sha256"),
                    "browser_download_url": format!("http://{addr}/asset.sha256")
                }
            ]
        });
        let mut routes = HashMap::new();
        routes.insert(
            "/latest".to_string(),
            (
                "application/json".to_string(),
                json.to_string().into_bytes(),
            ),
        );
        routes.insert(
            "/asset.sha256".to_string(),
            ("text/plain".to_string(), checksum.as_bytes().to_vec()),
        );
        routes.insert(
            "/asset.zip".to_string(),
            ("application/zip".to_string(), zip.to_vec()),
        );
        routes
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "deckterm-update-test-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn downloads_verifies_and_extracts_update() {
        let work = temp_dir("ok");
        let target = work.join("installed/deckterm.exe");
        let new_binary = b"MZfake-new-deckterm-binary-0123456789";
        let zip = make_zip("deckterm.exe", new_binary, true);
        let zip_name = "deckterm-v0.9.0-windows-x64-portable.zip";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let checksum = format!("{}  {zip_name}\n", sha256_hex(&zip));
        let routes = release_routes(addr, "v0.9.0", zip_name, &zip, &checksum);
        let handle = spawn_routes(listener, routes, 3);
        let api_url = format!("http://{addr}/latest");
        let spec = UpdateSpec {
            api_url: &api_url,
            current_version: "0.7.0",
            exe_name: "deckterm.exe",
            asset_suffix: "-windows-x64-portable.zip",
            target_exe: &target,
            work_dir: &work,
        };
        let mut events = Vec::new();
        let mut progress = |ev| events.push(ev);
        let staged = check_and_stage(&spec, &mut progress)
            .expect("update should succeed")
            .expect("newer version should be staged");
        handle.join().unwrap();
        assert_eq!(staged.version, "0.9.0");
        assert_eq!(staged.target, target);
        assert_eq!(fs::read(&staged.source).unwrap(), new_binary);
        assert!(events.iter().any(|e| matches!(e, UpdateEvent::Checking)));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, UpdateEvent::Downloading { .. }))
        );
        assert!(events.iter().any(|e| matches!(e, UpdateEvent::Ready(_))));
        assert!(
            !work.read_dir().unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part"))
        );
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn up_to_date_release_does_not_download() {
        let work = temp_dir("current");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let zip = make_zip("deckterm.exe", b"MZsame", true);
        let zip_name = "deckterm-v0.7.0-windows-x64-portable.zip";
        let checksum = format!("{}  {zip_name}\n", sha256_hex(&zip));
        let routes = release_routes(addr, "v0.7.0", zip_name, &zip, &checksum);
        let handle = spawn_routes(listener, routes, 1);
        let api_url = format!("http://{addr}/latest");
        let spec = UpdateSpec {
            api_url: &api_url,
            current_version: "0.7.0",
            exe_name: "deckterm.exe",
            asset_suffix: "-windows-x64-portable.zip",
            target_exe: &work.join("deckterm.exe"),
            work_dir: &work,
        };
        let mut events = Vec::new();
        let mut progress = |ev| events.push(ev);
        let staged = check_and_stage(&spec, &mut progress).unwrap();
        handle.join().unwrap();
        assert!(staged.is_none());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, UpdateEvent::UpToDate { version } if version == "0.7.0"))
        );
        assert!(!work.exists());
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn rejects_checksum_mismatch() {
        let work = temp_dir("bad");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let zip = make_zip("deckterm.exe", b"MZnew", true);
        let zip_name = "deckterm-v0.9.0-windows-x64-portable.zip";
        let bad_checksum = format!("{}  {zip_name}\n", "0".repeat(64));
        let routes = release_routes(addr, "v0.9.0", zip_name, &zip, &bad_checksum);
        let handle = spawn_routes(listener, routes, 3);
        let api_url = format!("http://{addr}/latest");
        let spec = UpdateSpec {
            api_url: &api_url,
            current_version: "0.7.0",
            exe_name: "deckterm.exe",
            asset_suffix: "-windows-x64-portable.zip",
            target_exe: &work.join("deckterm.exe"),
            work_dir: &work,
        };
        let mut events = Vec::new();
        let mut progress = |ev| events.push(ev);
        let err = check_and_stage(&spec, &mut progress).unwrap_err();
        handle.join().unwrap();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!events.iter().any(|e| matches!(e, UpdateEvent::Ready(_))));
        assert!(
            !work.read_dir().unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".new"))
        );
        let _ = fs::remove_dir_all(&work);
    }
}
