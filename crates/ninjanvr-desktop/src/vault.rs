use std::collections::BTreeMap;
use std::path::Path;

use cookie::Cookie;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::write_owner_only_file;

const DPAPI_ENTROPY: &[u8] = b"NinjaNVR-Desktop-Vault-v1";

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("Vault encryption/decryption failed: {0}")]
    Crypto(String),
    #[error("Vault I/O failed: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileSecretEntry {
    #[serde(default)]
    pub api_token: Option<String>,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretVault {
    #[serde(default)]
    entries: BTreeMap<String, ProfileSecretEntry>,
}

impl SecretVault {
    pub fn load_or_default(path: &Path) -> Self {
        let raw_bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                tracing::warn!(
                    "Failed to read desktop credential vault {}: {err}",
                    path.display()
                );
                return Self::default();
            }
        };
        if raw_bytes.is_empty() {
            return Self::default();
        }
        let plain_bytes = match unseal_vault_bytes(&raw_bytes) {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(
                    "Failed to unseal desktop credential vault {}: {err}",
                    path.display()
                );
                return Self::default();
            }
        };
        match serde_json::from_slice(&plain_bytes) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(
                    "Corrupt JSON in desktop credential vault {}: {err}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), VaultError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| VaultError::Io(e.to_string()))?;
        }
        let json_bytes = serde_json::to_vec(self).map_err(|e| VaultError::Io(e.to_string()))?;
        let sealed = seal_vault_bytes(&json_bytes)?;
        let tmp_path = path.with_extension("vault.tmp");
        write_owner_only_file(&tmp_path, &sealed).map_err(|e| VaultError::Io(e.to_string()))?;
        std::fs::rename(&tmp_path, path).map_err(|e| VaultError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn get(&self, profile_id: &str) -> Option<&ProfileSecretEntry> {
        self.entries.get(profile_id)
    }

    pub fn has_api_token(&self, profile_id: &str) -> bool {
        self.entries
            .get(profile_id)
            .and_then(|e| e.api_token.as_deref())
            .is_some_and(|t| !t.trim().is_empty())
    }

    pub fn has_session_cookies(&self, profile_id: &str) -> bool {
        self.entries
            .get(profile_id)
            .is_some_and(|e| !e.cookies.is_empty())
    }

    pub fn set_api_token(&mut self, profile_id: &str, token: Option<String>) {
        let clean = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let entry = self.entries.entry(profile_id.to_string()).or_default();
        entry.api_token = clean;
    }

    pub fn set_cookie_pair(&mut self, profile_id: &str, name: &str, value: &str) {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            return;
        }
        let entry = self.entries.entry(profile_id.to_string()).or_default();
        if value.is_empty() {
            entry.cookies.remove(trimmed_name);
        } else {
            entry
                .cookies
                .insert(trimmed_name.to_string(), value.to_string());
        }
    }

    /// Parses upstream `Set-Cookie` headers and updates or expires cookies in the profile jar.
    pub fn apply_set_cookie_header(&mut self, profile_id: &str, raw_set_cookie: &str) -> bool {
        let Ok(parsed) = Cookie::parse(raw_set_cookie) else {
            return false;
        };
        let expired = parsed.max_age().is_some_and(|age| age.whole_seconds() <= 0)
            || parsed.value().is_empty();
        let entry = self.entries.entry(profile_id.to_string()).or_default();
        if expired {
            entry.cookies.remove(parsed.name()).is_some()
        } else {
            let prev = entry
                .cookies
                .insert(parsed.name().to_string(), parsed.value().to_string());
            prev.as_deref() != Some(parsed.value())
        }
    }

    pub fn clear_cookies(&mut self, profile_id: &str) {
        if let Some(entry) = self.entries.get_mut(profile_id) {
            entry.cookies.clear();
        }
    }

    pub fn remove_profile(&mut self, profile_id: &str) {
        self.entries.remove(profile_id);
    }

    pub fn cookie_header_value(&self, profile_id: &str) -> Option<String> {
        let entry = self.entries.get(profile_id)?;
        if entry.cookies.is_empty() {
            return None;
        }
        let joined = entry
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        Some(joined)
    }
}

#[cfg(windows)]
fn seal_vault_bytes(plain: &[u8]) -> Result<Vec<u8>, VaultError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len())
            .map_err(|_| VaultError::Crypto("payload too large".to_string()))?,
        pbData: plain.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(DPAPI_ENTROPY.len()).unwrap_or(0),
        pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };
    let mut data_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    // SAFETY: `data_in` and `entropy` point to valid live byte slices for the duration of the
    // synchronous Win32 `CryptProtectData` call; on success `data_out.pbData` is allocated by
    // Windows via `LocalAlloc` with length `data_out.cbData` and freed immediately via `LocalFree`.
    unsafe {
        let ok = CryptProtectData(
            &raw const data_in,
            std::ptr::null(),
            &raw const entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut data_out,
        );
        if ok == 0 || data_out.pbData.is_null() {
            return Err(VaultError::Crypto("CryptProtectData failed".to_string()));
        }
        let encrypted =
            std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize).to_vec();
        let _ = LocalFree(data_out.pbData.cast());
        Ok(encrypted)
    }
}

#[cfg(windows)]
fn unseal_vault_bytes(sealed: &[u8]) -> Result<Vec<u8>, VaultError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(sealed.len())
            .map_err(|_| VaultError::Crypto("payload too large".to_string()))?,
        pbData: sealed.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(DPAPI_ENTROPY.len()).unwrap_or(0),
        pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };
    let mut data_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    // SAFETY: `data_in` and `entropy` reference valid live byte slices; on success `data_out`
    // holds a `LocalAlloc`-allocated buffer of `cbData` bytes copied out before `LocalFree`.
    unsafe {
        let ok = CryptUnprotectData(
            &raw const data_in,
            std::ptr::null_mut(),
            &raw const entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut data_out,
        );
        if ok == 0 || data_out.pbData.is_null() {
            return Err(VaultError::Crypto("CryptUnprotectData failed".to_string()));
        }
        let len = data_out.cbData as usize;
        let plain = std::slice::from_raw_parts(data_out.pbData, len).to_vec();
        for idx in 0..len {
            std::ptr::write_volatile(data_out.pbData.add(idx), 0);
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        let _ = LocalFree(data_out.pbData.cast());
        Ok(plain)
    }
}

#[cfg(not(windows))]
fn seal_vault_bytes(plain: &[u8]) -> Result<Vec<u8>, VaultError> {
    let _ = DPAPI_ENTROPY;
    Ok(plain.to_vec())
}

#[cfg(not(windows))]
fn unseal_vault_bytes(sealed: &[u8]) -> Result<Vec<u8>, VaultError> {
    Ok(sealed.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_manages_tokens_and_set_cookie_lifecycle() {
        let nonce: u64 = rand::random();
        let path = std::env::temp_dir().join(format!("ninjanvr-vault-{nonce}.bin"));
        let mut vault = SecretVault::default();
        vault.set_api_token("p1", Some("  tok_abc123  ".to_string()));
        assert!(vault.has_api_token("p1"));
        assert_eq!(
            vault.get("p1").unwrap().api_token.as_deref(),
            Some("tok_abc123")
        );

        assert!(vault.apply_set_cookie_header(
            "p1",
            "ninjanvr_session=jwt_val_1; Path=/; HttpOnly; SameSite=Lax"
        ));
        assert!(vault.has_session_cookies("p1"));
        assert_eq!(
            vault.cookie_header_value("p1").as_deref(),
            Some("ninjanvr_session=jwt_val_1")
        );

        vault.save_atomic(&path).unwrap();
        let reloaded = SecretVault::load_or_default(&path);
        assert_eq!(reloaded, vault);

        let mut after_logout = reloaded;
        assert!(
            after_logout
                .apply_set_cookie_header("p1", "ninjanvr_session=; Path=/; Max-Age=0; HttpOnly")
        );
        assert!(!after_logout.has_session_cookies("p1"));
        let _ = std::fs::remove_file(&path);
    }
}
