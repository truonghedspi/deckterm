//! AWS IAM Identity Center (SSO) device authorization flow (OAuth 2.0 device
//! grant) using the public OIDC endpoints — no AWS CLI required.
//!
//! `start_device_auth` registers a public client, starts device authorization
//! and returns the user code + verification URL. `poll_token` checks for
//! approval once (the UI can call it repeatedly); an approved token is cached
//! in the standard `~/.aws/sso/cache/<sha1(startUrl)>.json` format so both
//! deckterm's built-in SigV4 credential resolver and the AWS CLI can use it.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct DeviceAuth {
    pub client_id: String,
    pub client_secret: String,
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub interval_secs: u64,
    pub expires_at: u64,
    pub region: String,
    pub start_url: String,
}

impl DeviceAuth {
    pub fn best_url(&self) -> &str {
        self.verification_uri_complete
            .as_deref()
            .unwrap_or(&self.verification_uri)
    }
}

#[derive(Debug, Clone)]
pub struct SsoToken {
    pub access_token: String,
    pub expires_at: u64,
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn oidc_base(region: &str) -> String {
    std::env::var("AWS_SSO_OIDC_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://oidc.{region}.amazonaws.com"))
}

fn post_json(url: &str, body: &Value) -> Result<(u16, Value), String> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut resp = agent
        .post(url)
        .header("Content-Type", "application/json")
        .send_json(body.clone())
        .map_err(|e| format!("SSO OIDC request failed: {e}"))?;
    let status = resp.status().as_u16();
    let mut text = String::new();
    resp.body_mut()
        .as_reader()
        .read_to_string(&mut text)
        .map_err(|e| format!("reading SSO OIDC response: {e}"))?;
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
    Ok((status, v))
}

/// Register a public OIDC client and begin device authorization.
pub fn start_device_auth(start_url: &str, region: &str) -> Result<DeviceAuth, String> {
    let start_url = start_url.trim();
    let region = region.trim();
    if start_url.is_empty()
        || !(start_url.starts_with("https://") || start_url.starts_with("http://"))
    {
        return Err("SSO start URL must start with https://".into());
    }
    if region.is_empty() {
        return Err("SSO region is required".into());
    }
    let base = oidc_base(region);
    let (status, reg) = post_json(
        &format!("{base}/client/register"),
        &json!({
            "clientName": "deckterm",
            "clientType": "public",
            "scopes": ["codewhisperer:completions"]
        }),
    )?;
    if !(200..300).contains(&status) {
        return Err(format!("SSO client/register failed (HTTP {status}): {reg}"));
    }
    let client_id = reg
        .get("clientId")
        .and_then(Value::as_str)
        .ok_or("client/register response missing clientId")?
        .to_string();
    let client_secret = reg
        .get("clientSecret")
        .and_then(Value::as_str)
        .ok_or("client/register response missing clientSecret")?
        .to_string();
    let (status, dev) = post_json(
        &format!("{base}/device_authorization"),
        &json!({
            "clientId": client_id,
            "clientSecret": client_secret,
            "startUrl": start_url
        }),
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "SSO device_authorization failed (HTTP {status}): {dev}"
        ));
    }
    let expires_in = dev.get("expiresIn").and_then(Value::as_u64).unwrap_or(600);
    Ok(DeviceAuth {
        client_id,
        client_secret,
        device_code: dev
            .get("deviceCode")
            .and_then(Value::as_str)
            .ok_or("device_authorization missing deviceCode")?
            .to_string(),
        user_code: dev
            .get("userCode")
            .and_then(Value::as_str)
            .ok_or("device_authorization missing userCode")?
            .to_string(),
        verification_uri: dev
            .get("verificationUri")
            .and_then(Value::as_str)
            .unwrap_or("https://device.sso.amazonaws.com/")
            .to_string(),
        verification_uri_complete: dev
            .get("verificationUriComplete")
            .and_then(Value::as_str)
            .map(str::to_string),
        interval_secs: dev.get("interval").and_then(Value::as_u64).unwrap_or(5),
        expires_at: now_epoch() + expires_in,
        region: region.to_string(),
        start_url: start_url.to_string(),
    })
}

/// Poll the token endpoint once. Returns `Ok(None)` while the user has not
/// finished approval, `Ok(Some(token))` after approval.
pub fn poll_token(auth: &mut DeviceAuth) -> Result<Option<SsoToken>, String> {
    if now_epoch() >= auth.expires_at {
        return Err("SSO device authorization expired; start again".into());
    }
    let base = oidc_base(&auth.region);
    let (status, v) = post_json(
        &format!("{base}/token"),
        &json!({
            "grantType": "urn:ietf:params:oauth:grant-type:device_code",
            "clientId": auth.client_id,
            "clientSecret": auth.client_secret,
            "deviceCode": auth.device_code
        }),
    )?;
    if (200..300).contains(&status) {
        let access = v
            .get("accessToken")
            .and_then(Value::as_str)
            .ok_or("token response missing accessToken")?
            .to_string();
        let expires_in = v.get("expiresIn").and_then(Value::as_u64).unwrap_or(28800);
        return Ok(Some(SsoToken {
            access_token: access,
            expires_at: now_epoch() + expires_in,
        }));
    }
    let err = v.get("error").and_then(Value::as_str).unwrap_or("");
    match err {
        "authorization_pending" => Ok(None),
        "slow_down" => {
            auth.interval_secs = auth.interval_secs.saturating_add(5);
            Ok(None)
        }
        "expired_token" => Err("SSO device code expired; start again".into()),
        "access_denied" => Err("SSO login was denied".into()),
        _ => Err(format!("SSO token failed (HTTP {status}): {v}")),
    }
}

/// AWS CLI-compatible SSO cache path (`<sha1(startUrl)>.json`).
pub fn cache_path(dir: &Path, start_url: &str) -> PathBuf {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        start_url.as_bytes(),
    );
    dir.join(format!("{}.json", crate::aws_sig::hex(digest.as_ref())))
}

/// Save a token to the SSO cache directory and return the written path.
pub fn store_token(
    dir: &Path,
    start_url: &str,
    region: &str,
    token: &SsoToken,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("creating SSO cache dir: {e}"))?;
    let path = cache_path(dir, start_url);
    let expires_at = crate::aws_sig::format_iso8601(token.expires_at as i64);
    let body = json!({
        "startUrl": start_url,
        "region": region,
        "accessToken": token.access_token,
        "expiresAt": expires_at,
    });
    let text = serde_json::to_string_pretty(&body).map_err(|e| e.to_string())?;
    crate::fsutil::write_atomic(&path, text.as_bytes())
        .map_err(|e| format!("writing SSO cache: {e}"))?;
    Ok(path)
}

/// Standard `~/.aws/sso/cache` directory (honours `AWS_SSO_CACHE_DIR` override).
pub fn default_cache_dir() -> PathBuf {
    if let Ok(p) = std::env::var("AWS_SSO_CACHE_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".aws")
        .join("sso")
        .join("cache")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn device_flow_against_mock_oidc_and_cache_roundtrip() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut polls = 0;
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let mut head_end = None;
                let mut len = 0usize;
                loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if head_end.is_none() {
                        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            head_end = Some(pos + 4);
                            let h = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                            len = h
                                .lines()
                                .find_map(|l| {
                                    l.strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse().ok())
                                })
                                .unwrap_or(0);
                        }
                    }
                    if let Some(s) = head_end {
                        if data.len() >= s + len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&data).to_string();
                let first = req.lines().next().unwrap_or("");
                let (status, body) = if first.starts_with("POST /client/register") {
                    (
                        200,
                        json!({"clientId":"cid","clientSecret":"csec","clientSecretExpiresAt":9999999999u64}),
                    )
                } else if first.starts_with("POST /device_authorization") {
                    (
                        200,
                        json!({"deviceCode":"dev1","userCode":"ABCD-EFGH","verificationUri":"https://device.example/","verificationUriComplete":"https://device.example/?code=ABCD-EFGH","expiresIn":600,"interval":1}),
                    )
                } else if first.starts_with("POST /token") {
                    polls += 1;
                    if polls == 1 {
                        (400, json!({"error":"authorization_pending"}))
                    } else {
                        (200, json!({"accessToken":"tok-123","expiresIn":3600}))
                    }
                } else {
                    (404, json!({"error":"not_found"}))
                };
                let b = body.to_string();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        // SAFETY: test-only env var mutation; serialized by running in this single test.
        unsafe { std::env::set_var("AWS_SSO_OIDC_BASE", format!("http://{addr}")) };
        let mut auth =
            start_device_auth("https://example.awsapps.com/start", "ap-southeast-1").unwrap();
        assert_eq!(auth.user_code, "ABCD-EFGH");
        assert!(auth.best_url().contains("code=ABCD-EFGH"));
        assert!(poll_token(&mut auth).unwrap().is_none());
        let token = poll_token(&mut auth).unwrap().unwrap();
        assert_eq!(token.access_token, "tok-123");
        unsafe {
            std::env::remove_var("AWS_SSO_OIDC_BASE");
        }

        let dir = std::env::temp_dir().join(format!("deckterm-sso-cache-{}", std::process::id()));
        let path = store_token(
            &dir,
            "https://example.awsapps.com/start",
            "ap-southeast-1",
            &token,
        )
        .unwrap();
        assert!(path.exists());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["accessToken"], "tok-123");
        assert_eq!(v["startUrl"], "https://example.awsapps.com/start");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = server.join();
    }

    #[test]
    fn validates_start_url_and_region() {
        assert!(start_device_auth("", "us-east-1").is_err());
        assert!(start_device_auth("not-a-url", "us-east-1").is_err());
        assert!(start_device_auth("https://example.awsapps.com/start", "").is_err());
    }
}
