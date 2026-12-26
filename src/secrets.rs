//! Secret encryption for credentials stored in `config.toml`.
//!
//! On Windows passwords and API keys are protected with DPAPI
//! (`CryptProtectData`, user scope) and saved as `dpapi:<base64>`.
//! Existing plaintext values keep working and are encrypted on the next save.
//! On Unix values are encrypted with AES-256-GCM using a per-user key file
//! (`~/.deckterm/secret.key`, mode 0600) and stored as `file:<base64>`.

use anyhow::{Context, Result};
use base64::Engine;

const PREFIX: &str = "dpapi:";
#[cfg(not(windows))]
const FILE_PREFIX: &str = "file:";

fn b64() -> base64::engine::general_purpose::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

#[cfg(windows)]
fn dpapi_protect(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        anyhow::bail!("DPAPI CryptProtectData failed");
    }
    let bytes = unsafe {
        let s = std::slice::from_raw_parts(out.pbData, out.cbData as usize);
        let v = s.to_vec();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        v
    };
    Ok(bytes)
}

#[cfg(windows)]
fn dpapi_unprotect(data: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        anyhow::bail!("DPAPI CryptUnprotectData failed");
    }
    let bytes = unsafe {
        let s = std::slice::from_raw_parts(out.pbData, out.cbData as usize);
        let v = s.to_vec();
        windows_sys::Win32::Foundation::LocalFree(out.pbData as _);
        v
    };
    Ok(bytes)
}

#[cfg(not(windows))]
fn unix_key() -> Result<[u8; 32]> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".deckterm");
    std::fs::create_dir_all(&dir).context("creating ~/.deckterm")?;
    let path = dir.join("secret.key");
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() == 32 {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
    }
    let rng = ring::rand::SystemRandom::new();
    let mut key = [0u8; 32];
    ring::rand::SecureRandom::fill(&rng, &mut key)
        .map_err(|_| anyhow::anyhow!("random key generation failed"))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(&key)?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(key)
}

#[cfg(not(windows))]
fn file_encrypt(plain: &[u8]) -> Result<Vec<u8>> {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
    let key_bytes = unix_key()?;
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|_| anyhow::anyhow!("invalid key"))?,
    );
    let rng = ring::rand::SystemRandom::new();
    let mut nonce = [0u8; NONCE_LEN];
    ring::rand::SecureRandom::fill(&rng, &mut nonce)
        .map_err(|_| anyhow::anyhow!("nonce generation failed"))?;
    let mut out = nonce.to_vec();
    let mut in_out = plain.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut in_out,
    )
    .map_err(|_| anyhow::anyhow!("AES-GCM encrypt failed"))?;
    out.extend_from_slice(&in_out);
    Ok(out)
}

#[cfg(not(windows))]
fn file_decrypt(data: &[u8]) -> Result<Vec<u8>> {
    use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
    if data.len() < NONCE_LEN + 16 {
        anyhow::bail!("encrypted secret is truncated");
    }
    let key_bytes = unix_key()?;
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|_| anyhow::anyhow!("invalid key"))?,
    );
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&data[..NONCE_LEN]);
    let mut in_out = data[NONCE_LEN..].to_vec();
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut in_out,
        )
        .map_err(|_| anyhow::anyhow!("AES-GCM decrypt failed"))?;
    Ok(plain.to_vec())
}

/// Encrypt a secret for config storage. Already-protected values pass through.
pub fn encrypt_secret(plain: &str) -> Result<String> {
    if plain.starts_with(PREFIX) {
        return Ok(plain.to_string());
    }
    #[cfg(windows)]
    {
        let enc = dpapi_protect(plain.as_bytes())?;
        Ok(format!("{PREFIX}{}", b64().encode(enc)))
    }
    #[cfg(not(windows))]
    {
        let enc = file_encrypt(plain.as_bytes())?;
        Ok(format!("{FILE_PREFIX}{}", b64().encode(enc)))
    }
}

/// Decrypt a stored secret. Legacy plaintext values are returned unchanged.
pub fn decrypt_secret(stored: &str) -> Result<String> {
    #[cfg(not(windows))]
    if let Some(rest) = stored.strip_prefix(FILE_PREFIX) {
        let raw = b64().decode(rest).context("decoding encrypted secret")?;
        let plain = file_decrypt(&raw)?;
        return String::from_utf8(plain).context("decrypted secret is not UTF-8");
    }
    if let Some(rest) = stored.strip_prefix(PREFIX) {
        #[cfg(windows)]
        {
            let raw = b64().decode(rest).context("decoding DPAPI secret base64")?;
            let plain = dpapi_unprotect(&raw).context("decrypting DPAPI secret")?;
            String::from_utf8(plain).context("DPAPI secret is not UTF-8")
        }
        #[cfg(not(windows))]
        {
            let _ = rest;
            anyhow::bail!("dpapi secret cannot be read on this platform")
        }
    } else {
        Ok(stored.to_string())
    }
}

/// True when `stored` is DPAPI-protected (not plaintext).
pub fn is_protected(stored: &str) -> bool {
    if stored.starts_with(PREFIX) {
        return true;
    }
    #[cfg(not(windows))]
    {
        stored.starts_with(FILE_PREFIX)
    }
    #[cfg(windows)]
    {
        false
    }
}

/// Encrypt a secret if non-empty (helper for optional config fields).
pub fn encrypt_opt(plain: Option<&str>) -> Result<Option<String>> {
    match plain {
        Some(s) if !s.is_empty() => Ok(Some(encrypt_secret(s)?)),
        _ => Ok(None),
    }
}

/// Decrypt an optional secret if present.
pub fn decrypt_opt(stored: Option<&str>) -> Result<Option<String>> {
    match stored {
        Some(s) if !s.is_empty() => Ok(Some(decrypt_secret(s)?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_legacy_values_pass_through() {
        assert_eq!(decrypt_secret("hunter2").unwrap(), "hunter2");
        assert!(!is_protected("hunter2"));
        assert_eq!(encrypt_opt(None).unwrap(), None);
        assert_eq!(encrypt_opt(Some("")).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip_and_hides_plaintext() {
        let enc = encrypt_secret("s3cret-pass!").unwrap();
        assert!(enc.starts_with("dpapi:"));
        assert!(!enc.contains("s3cret"));
        assert_eq!(decrypt_secret(&enc).unwrap(), "s3cret-pass!");
        // Already protected values are not double-encrypted.
        assert_eq!(encrypt_secret(&enc).unwrap(), enc);
        // Wrong/corrupt payload fails rather than leaking plaintext.
        assert!(decrypt_secret("dpapi:AAAA").is_err());
    }
}
