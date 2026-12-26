//! Minimal AWS Signature Version 4 (HMAC-SHA256) implementation and helpers
//! for loading credentials from the standard env vars / shared credentials
//! file / AWS SSO cache. No external crypto crates are required.

use std::path::PathBuf;

/// Pure-Rust SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    let mut outer = Vec::with_capacity(64 + 32);
    for b in key_block {
        inner.push(b ^ 0x36);
        outer.push(b ^ 0x5c);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256(&inner);
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

pub fn hmac_hex(key: &[u8], data: &[u8]) -> String {
    hex(&hmac_sha256(key, data))
}

/// Percent-encode per SigV4 rules (RFC 3986 unreserved kept).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::new();
    for b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else if *b == b'/' && !encode_slash {
            out.push('/');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Canonical query string from unsorted `(key, value)` pairs (sorted by
/// encoded name then value).
pub fn canonical_query(params: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn canonical_headers(headers: &[(&str, &str)]) -> (String, String) {
    let mut list: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.trim().to_ascii_lowercase(),
                v.trim().split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    let canon = list
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let signed = list
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    (canon, signed)
}

/// AWS credentials resolved from environment / shared files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

impl AwsCredentials {
    pub fn clone_with_region(&self, region: &str, session_token: Option<String>) -> Self {
        Self {
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
            session_token,
            region: region.to_string(),
        }
    }
}

/// Sign a request and return the `Authorization` header.
/// `payload_hash` is the lowercase hex SHA-256 of the request body (or
/// `"UNSIGNED-PAYLOAD"` where allowed); the common `e3b0c442...` constant is
/// the empty-body hash.
#[allow(clippy::too_many_arguments)]
pub fn authorization_header(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    payload_hash: &str,
    amz_date: &str,
    creds: &AwsCredentials,
    service: &str,
) -> String {
    authorization_header_extra(
        method,
        host,
        path,
        query,
        &[],
        payload_hash,
        amz_date,
        creds,
        service,
    )
}

/// Like [`authorization_header`] but also signs caller-supplied headers.
#[allow(clippy::too_many_arguments)]
pub fn authorization_header_extra(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    extra: &[(&str, &str)],
    payload_hash: &str,
    amz_date: &str,
    creds: &AwsCredentials,
    service: &str,
) -> String {
    let date = &amz_date[..8];
    let mut headers: Vec<(&str, String)> = vec![
        ("host", host.to_string()),
        ("x-amz-date", amz_date.to_string()),
    ];
    for (k, v) in extra {
        headers.push((k, (*v).to_string()));
    }
    if let Some(token) = &creds.session_token {
        headers.push(("x-amz-security-token", token.clone()));
    }
    let header_refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (canon_headers, signed_headers) = canonical_headers(&header_refs);
    let canonical_request = format!(
        "{method}\n{}\n{}\n{canon_headers}\n{signed_headers}\n{payload_hash}",
        uri_encode(path, false),
        canonical_query(query)
    );
    let scope = format!("{date}/{}/{service}/aws4_request", creds.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&sha256(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", creds.secret_access_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, creds.region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hmac_hex(&k_signing, string_to_sign.as_bytes());
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    )
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn aws_dir() -> PathBuf {
    if let Some(dir) = env_nonempty("AWS_SHARED_CREDENTIALS_FILE") {
        return PathBuf::from(dir)
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".aws")
}

/// Parse an INI section (`[profile]` or `[profile name]`).
fn ini_section(text: &str, name: &str) -> Vec<(String, String)> {
    let mut in_section = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            let sec = &t[1..t.len() - 1];
            in_section = sec == name
                || sec == format!("profile {name}")
                || sec == format!("sso-session {name}");
            continue;
        }
        if !in_section || t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            out.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    out
}

fn profile_value(text: &str, profile: &str, key: &str) -> Option<String> {
    ini_section(text, profile)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

pub fn region_for(region: Option<&str>, aws_profile: Option<&str>) -> String {
    if let Some(r) = region.filter(|r| !r.trim().is_empty()) {
        return r.trim().to_string();
    }
    if let Some(r) = env_nonempty("AWS_REGION").or_else(|| env_nonempty("AWS_DEFAULT_REGION")) {
        return r;
    }
    let dir = aws_dir();
    if let (Some(p), Ok(cfg)) = (
        aws_profile.filter(|p| !p.trim().is_empty()),
        std::fs::read_to_string(dir.join("config")),
    ) {
        if let Some(r) = profile_value(&cfg, p.trim(), "region") {
            return r;
        }
    }
    "us-east-1".into()
}

/// Resolve credentials from environment variables or the shared credentials
/// file (also honoring SSO cached temporary credentials in `~/.aws/sso/cache`).
pub fn resolve_credentials(aws_profile: Option<&str>) -> Option<AwsCredentials> {
    let profile = aws_profile
        .filter(|p| !p.trim().is_empty())
        .map(str::to_string)
        .or_else(|| env_nonempty("AWS_PROFILE"));
    if let Some(access) = env_nonempty("AWS_ACCESS_KEY_ID") {
        return Some(AwsCredentials {
            access_key_id: access,
            secret_access_key: env_nonempty("AWS_SECRET_ACCESS_KEY")?,
            session_token: env_nonempty("AWS_SESSION_TOKEN"),
            region: region_for(None, None),
        });
    }
    // SSO cached role credentials written by `aws sso login` / CLI.
    if let Some(profile) = &profile {
        if let Some(creds) = sso_cached_credentials(profile) {
            return Some(creds);
        }
    }
    let dir = aws_dir();
    let path = env_nonempty("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("credentials"));
    let text = std::fs::read_to_string(path).ok()?;
    let section = profile.as_deref().unwrap_or("default");
    let get = |key: &str| profile_value(&text, section, key);
    let access = get("aws_access_key_id")?;
    let secret = get("aws_secret_access_key")?;
    Some(AwsCredentials {
        access_key_id: access,
        secret_access_key: secret,
        session_token: get("aws_session_token"),
        region: region_for(None, aws_profile),
    })
}

/// Read temporary SSO role credentials written to `~/.aws/cli/cache` or
/// exchange an SSO access token from `~/.aws/sso/cache` (if a role cache is
/// not already present). Returns None when SSO is not configured.
fn sso_cached_credentials(profile: &str) -> Option<AwsCredentials> {
    let dir = aws_dir();
    // `aws` caches AssumeRole results (including SSO) here.
    if let Ok(rd) = std::fs::read_dir(dir.join("cli/cache")) {
        for entry in rd.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let prov = v.get("ProviderType").and_then(|x| x.as_str()).unwrap_or("");
            if !prov.to_ascii_lowercase().contains("sso") {
                continue;
            }
            let creds = v.get("Credentials").unwrap_or(&v);
            let Some(access) = creds.get("AccessKeyId").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(secret) = creds.get("SecretAccessKey").and_then(|x| x.as_str()) else {
                continue;
            };
            if let Some(exp) = creds.get("Expiration").and_then(|x| x.as_str()) {
                if expired_iso(exp) {
                    continue;
                }
            }
            return Some(AwsCredentials {
                access_key_id: access.to_string(),
                secret_access_key: secret.to_string(),
                session_token: creds
                    .get("SessionToken")
                    .and_then(|x| x.as_str())
                    .map(str::to_string),
                region: region_for(None, Some(profile)),
            });
        }
    }
    // Direct SSO access token cache → GetRoleCredentials.
    let cfg_text = std::fs::read_to_string(dir.join("config")).ok()?;
    if !profile_value(&cfg_text, profile, "sso_start_url").is_some()
        && !profile_value(&cfg_text, profile, "sso_session").is_some()
    {
        return None;
    }
    let role = profile_value(&cfg_text, profile, "sso_role_name")?;
    let account = profile_value(&cfg_text, profile, "sso_account_id")?;
    let region = region_for(None, Some(profile));
    let portal = std::env::var("AWS_SSO_PORTAL_BASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("https://portal.sso.{region}.amazonaws.com"));
    let mut token = env_nonempty("AWS_SSO_ACCESS_TOKEN");
    if token.is_none() {
        if let Ok(rd) = std::fs::read_dir(dir.join("sso/cache")) {
            for entry in rd.flatten() {
                let Ok(text) = std::fs::read_to_string(entry.path()) else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if let Some(exp) = v.get("expiresAt").and_then(|x| x.as_str()) {
                    if expired_iso(exp) {
                        continue;
                    }
                }
                if let Some(t) = v.get("accessToken").and_then(|x| x.as_str()) {
                    token = Some(t.to_string());
                    break;
                }
            }
        }
    }
    let token = token?;
    let url = format!(
        "{portal}/federation/credentials?account_id={}&role_name={}",
        uri_encode(&account, true),
        uri_encode(&role, true)
    );
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let mut resp = agent
        .get(&url)
        .header("x-amz-sso_bearer_token", &token)
        .call()
        .ok()?;
    let status = resp.status().as_u16();
    let mut body = String::new();
    use std::io::Read;
    resp.body_mut().as_reader().read_to_string(&mut body).ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    let rc = v.get("roleCredentials")?;
    Some(AwsCredentials {
        access_key_id: rc.get("accessKeyId")?.as_str()?.to_string(),
        secret_access_key: rc.get("secretAccessKey")?.as_str()?.to_string(),
        session_token: rc
            .get("sessionToken")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        region,
    })
}

/// Very small ISO-8601 UTC expiry comparison (`YYYY-MM-DDTHH:MM:SSZ`).
fn expired_iso(expiry: &str) -> bool {
    let Ok(days) = parse_unix_days(expiry) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(i64::MAX);
    days < now
}

fn parse_unix_days(s: &str) -> Result<i64, ()> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return Err(());
    }
    let num = |a: usize, z: usize| -> Result<i64, ()> {
        s.get(a..z).ok_or(())?.parse::<i64>().map_err(|_| ())
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
    let y = y - if mo <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = mo + if mo > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Ok(days * 86400 + h * 3600 + mi * 60 + sec)
}

/// Format seconds since epoch as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_iso8601(secs: i64) -> String {
    let amz = format_amz_date(secs);
    format!(
        "{}-{}-{}T{}:{}:{}Z",
        &amz[0..4],
        &amz[4..6],
        &amz[6..8],
        &amz[9..11],
        &amz[11..13],
        &amz[13..15]
    )
}

pub fn amz_date_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_amz_date(secs)
}

/// Format seconds since epoch as `YYYYMMDDTHHMMSSZ`.
pub fn format_amz_date(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}{m:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_hmac_match_reference_vectors() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // RFC 4231 test case 2.
        assert_eq!(
            hmac_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sigv4_matches_aws_documented_example() {
        // https://docs.aws.amazon.com/general/latest/gr/sigv4-signed-request-examples.html
        // (example: GET iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08)
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            region: "us-east-1".into(),
        };
        let auth = authorization_header_extra(
            "GET",
            "iam.amazonaws.com",
            "/",
            &[
                ("Action".into(), "ListUsers".into()),
                ("Version".into(), "2010-05-08".into()),
            ],
            &[(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "20150830T123600Z",
            &creds,
            "iam",
        );
        assert!(
            auth.contains("Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request"),
            "{auth}"
        );
        assert!(
            auth.contains("SignedHeaders=content-type;host;x-amz-date"),
            "{auth}"
        );
        assert!(
            auth.ends_with(
                "Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
            ),
            "{auth}"
        );
    }

    #[test]
    fn parses_iso_expiry_and_formats_dates() {
        assert_eq!(parse_unix_days("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(parse_unix_days("2024-02-29T00:00:00Z").unwrap(), 1709164800);
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        assert_eq!(format_amz_date(1709164800), "20240229T000000Z");
        assert!(expired_iso("2000-01-01T00:00:00Z"));
        assert!(!expired_iso("2999-01-01T00:00:00Z"));
    }

    #[test]
    fn canonical_query_sorts_and_encodes() {
        let q = canonical_query(&[
            ("Version".into(), "2016-11-15".into()),
            ("Action".into(), "DescribeInstances".into()),
            ("Filter.1.Value.1".into(), "a b".into()),
        ]);
        assert_eq!(
            q,
            "Action=DescribeInstances&Filter.1.Value.1=a%20b&Version=2016-11-15"
        );
        assert_eq!(uri_encode("/a b/c", false), "/a%20b/c");
    }
}
