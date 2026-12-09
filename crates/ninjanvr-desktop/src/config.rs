use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DesktopConfigError {
    #[error("Server URL cannot be empty")]
    EmptyUrl,
    #[error("Invalid server URL: {0}")]
    InvalidUrl(String),
    #[error("Server URL must use http:// or https://")]
    UnsupportedScheme,
    #[error("Server URL must not embed credentials")]
    EmbeddedCredentialsRejected,
    #[error("Invalid profile identifier '{0}'")]
    InvalidProfileId(String),
    #[error("Invalid SHA-256 certificate fingerprint")]
    InvalidTlsFingerprint,
    #[error("Failed to persist desktop configuration: {0}")]
    Io(String),
}

/// Non-sensitive metadata for a saved NinjaNVR server profile.
/// Credentials (API tokens and session cookies) are never stored here; they live in [`crate::vault`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerProfile {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub trusted_tls_sha256: Option<String>,
}

/// Persistent operator settings for the Tauri v2 desktop & video-wall console.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DesktopConfig {
    #[serde(default)]
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ServerProfile>,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub prevent_display_sleep: bool,
    #[serde(default)]
    pub always_on_top: bool,
    #[serde(default)]
    pub update_include_prereleases: Option<bool>,
}

const fn default_true() -> bool {
    true
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            active_profile_id: None,
            profiles: Vec::new(),
            minimize_to_tray: true,
            prevent_display_sleep: true,
            always_on_top: false,
            update_include_prereleases: None,
        }
    }
}

/// Canonicalizes a candidate server URL to `http(s)://host[:port]` and rejects credentials or unsafe schemes.
pub fn normalize_server_url(raw: &str) -> Result<String, DesktopConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DesktopConfigError::EmptyUrl);
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed =
        Url::parse(&with_scheme).map_err(|err| DesktopConfigError::InvalidUrl(err.to_string()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(DesktopConfigError::UnsupportedScheme);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DesktopConfigError::EmbeddedCredentialsRejected);
    }
    let Some(host) = parsed.host_str() else {
        return Err(DesktopConfigError::InvalidUrl("missing host".to_string()));
    };
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Ok(origin)
}

/// Normalizes a SHA-256 hex certificate fingerprint (allowing optional `:` separators) into 64 lowercase hex chars.
pub fn normalize_tls_fingerprint(raw: &str) -> Result<String, DesktopConfigError> {
    let hex: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DesktopConfigError::InvalidTlsFingerprint);
    }
    Ok(hex)
}

pub fn validate_profile_id(id: &str) -> Result<String, DesktopConfigError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(DesktopConfigError::InvalidProfileId(id.to_string()));
    }
    Ok(trimmed.to_string())
}

pub fn resolve_app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.trim().is_empty()
        {
            return PathBuf::from(appdata).join("NinjaNVR");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("ninjanvr");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".config").join("ninjanvr");
    }
    std::env::temp_dir().join("ninjanvr-desktop")
}

impl DesktopConfig {
    pub fn load_or_default(path: &Path) -> Self {
        let mut cfg: Self = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        if let Some(active_id) = &cfg.active_profile_id
            && !cfg.profiles.iter().any(|p| &p.id == active_id)
        {
            cfg.active_profile_id = cfg.profiles.first().map(|p| p.id.clone());
        }
        cfg
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), DesktopConfigError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| DesktopConfigError::Io(e.to_string()))?;
        }
        let payload =
            serde_json::to_vec_pretty(self).map_err(|e| DesktopConfigError::Io(e.to_string()))?;
        let tmp_path = path.with_extension("json.tmp");
        write_owner_only_file(&tmp_path, &payload)
            .map_err(|e| DesktopConfigError::Io(e.to_string()))?;
        std::fs::rename(&tmp_path, path).map_err(|e| DesktopConfigError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn active_profile(&self) -> Option<&ServerProfile> {
        let active_id = self.active_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.id == active_id)
    }

    pub fn upsert_profile(&mut self, profile: ServerProfile, activate: bool) {
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile.clone();
        } else {
            self.profiles.push(profile.clone());
        }
        if activate || self.active_profile_id.is_none() {
            self.active_profile_id = Some(profile.id);
        }
    }

    pub fn remove_profile(&mut self, profile_id: &str) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.id != profile_id);
        let removed = self.profiles.len() < before;
        if self.active_profile_id.as_deref() == Some(profile_id) {
            self.active_profile_id = self.profiles.first().map(|p| p.id.clone());
        }
        removed
    }
}

pub(crate) fn write_owner_only_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_server_url_canonicalizes_origins_and_rejects_unsafe_inputs() {
        assert_eq!(
            normalize_server_url("https://nvr.example.com:8971/api/stats?x=1").unwrap(),
            "https://nvr.example.com:8971"
        );
        assert_eq!(
            normalize_server_url("nvr.example.com:8971").unwrap(),
            "https://nvr.example.com:8971"
        );
        assert_eq!(
            normalize_server_url("http://localhost:5000/").unwrap(),
            "http://localhost:5000"
        );
        assert_eq!(
            normalize_server_url("https://user:pass@nvr.example.com"),
            Err(DesktopConfigError::EmbeddedCredentialsRejected)
        );
        assert_eq!(
            normalize_server_url("ftp://nvr.example.com"),
            Err(DesktopConfigError::UnsupportedScheme)
        );
    }

    #[test]
    fn desktop_config_roundtrip_and_profile_lifecycle() {
        let nonce: u64 = rand::random();
        let path = std::env::temp_dir().join(format!("ninjanvr-desktop-cfg-{nonce}.json"));
        let mut cfg = DesktopConfig::default();
        assert!(cfg.active_profile().is_none());

        cfg.upsert_profile(
            ServerProfile {
                id: "primary".to_string(),
                name: "Primary".to_string(),
                url: "https://localhost:8971".to_string(),
                trusted_tls_sha256: None,
            },
            true,
        );
        cfg.save_atomic(&path).unwrap();
        let loaded = DesktopConfig::load_or_default(&path);
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.active_profile().unwrap().id, "primary");

        let mut after_del = loaded;
        assert!(after_del.remove_profile("primary"));
        assert!(after_del.active_profile().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_desktop_config_json_without_update_fields_deserializes_cleanly() {
        let legacy_json = r#"{
            "active_profile_id": "nvr1",
            "profiles": [
                { "id": "nvr1", "name": "HQ", "url": "https://nvr.example.com:8971" }
            ],
            "minimize_to_tray": true,
            "prevent_display_sleep": false,
            "always_on_top": true
        }"#;
        let parsed: DesktopConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.update_include_prereleases, None);
        assert_eq!(parsed.active_profile_id.as_deref(), Some("nvr1"));
        assert!(!parsed.prevent_display_sleep);
        assert!(parsed.always_on_top);
    }

    #[test]
    fn tauri_nsis_manifest_wires_root_start_menu_shortcut_hooks() {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let conf_raw = std::fs::read_to_string(crate_dir.join("tauri.conf.json")).unwrap();
        let conf: serde_json::Value = serde_json::from_str(&conf_raw).unwrap();

        let nsis = &conf["bundle"]["windows"]["nsis"];
        assert_eq!(nsis["installMode"].as_str(), Some("currentUser"));
        assert!(
            nsis.get("startMenuFolder").is_none() || nsis["startMenuFolder"].is_null(),
            "Start Menu shortcut should be created directly at Start Menu root without an extra wizard folder step"
        );

        let hooks_rel = nsis["installerHooks"]
            .as_str()
            .expect("bundle.windows.nsis.installerHooks must be configured");
        let hooks_path = crate_dir.join(hooks_rel);
        let hooks = std::fs::read_to_string(&hooks_path)
            .unwrap_or_else(|e| panic!("missing NSIS hooks file {}: {e}", hooks_path.display()));

        assert!(hooks.contains("!macro NSIS_HOOK_POSTINSTALL"));
        assert!(hooks.contains("!macro NSIS_HOOK_POSTUNINSTALL"));
        assert!(hooks.contains("CreateDirectory \"$SMPROGRAMS\""));
        assert!(hooks.contains("\"$SMPROGRAMS\\${PRODUCTNAME}.lnk\""));
        assert!(
            hooks.contains("!insertmacro SetLnkAppUserModelId \"$SMPROGRAMS\\${PRODUCTNAME}.lnk\"")
        );
        assert!(hooks.contains("Shell32::SHChangeNotify"));
        assert!(hooks.contains("$NoShortcutMode <> 1"));
    }
}
