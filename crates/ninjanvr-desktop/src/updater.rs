use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use url::Url;

pub const GITHUB_REPO_SLUG: &str = "JustShinobi/NinjaNVR";
pub const DESKTOP_RELEASE_TAG_PREFIX: &str = "desktop-v";
pub const DEFAULT_GITHUB_RELEASES_API_URL: &str =
    "https://api.github.com/repos/JustShinobi/NinjaNVR/releases?per_page=100";
pub const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
pub const MAX_BINARY_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
pub const BACKGROUND_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const STALE_TMP_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Error)]
pub enum DesktopUpdaterError {
    #[error("Update operation already in progress")]
    Busy,
    #[error("No compatible update is currently available")]
    NoUpdateAvailable,
    #[error("Invalid release URL: {0}")]
    UntrustedUrl(String),
    #[error("GitHub release check failed: {0}")]
    Network(String),
    #[error("Checksum verification failed: {0}")]
    Checksum(String),
    #[error(
        "Application folder is write-protected ({0}). Move the portable executable to a writable folder or run as Administrator."
    )]
    WriteProtectedDirectory(String),
    #[error("Failed to stage or replace binary: {0}")]
    Filesystem(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopInstallMode {
    Portable,
    NsisInstaller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopUpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    Installing,
    Restarting,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableReleaseView {
    pub tag_name: String,
    pub version: String,
    pub prerelease: bool,
    pub published_at: Option<String>,
    pub html_url: Option<String>,
    pub asset_name: String,
    pub asset_size_bytes: u64,
    pub release_notes_excerpt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedReleaseCandidate {
    pub view: AvailableReleaseView,
    pub asset_download_url: String,
    pub checksums_name: String,
    pub checksums_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopUpdateSnapshot {
    pub install_mode: DesktopInstallMode,
    pub current_version: String,
    pub include_prereleases: bool,
    pub phase: DesktopUpdatePhase,
    pub available: Option<AvailableReleaseView>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub last_checked_epoch_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateRelaunchPlan {
    PortableReplaced { executable_path: PathBuf },
    NsisSilentUpgrade { installer_path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseSemver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<String>,
}

impl ReleaseSemver {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or_else(|| raw.trim());
        let without_build = trimmed.split('+').next()?.trim();
        let (core, pre_opt) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut nums = core.split('.');
        let major: u64 = nums.next()?.parse().ok()?;
        let minor: u64 = nums.next()?.parse().ok()?;
        let patch: u64 = nums.next()?.parse().ok()?;
        if nums.next().is_some() {
            return None;
        }
        let prerelease = match pre_opt {
            Some("") => return None,
            Some(p) => {
                let parts: Vec<String> = p.split('.').map(str::to_string).collect();
                if parts.iter().any(|seg| {
                    seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }) {
                    return None;
                }
                parts
            }
            None => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }
}

impl Ord for ReleaseSemver {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => {}
            ord => return ord,
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                        (Ok(na), Ok(nb)) => na.cmp(&nb),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => a.cmp(b),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
    }
}

impl PartialOrd for ReleaseSemver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn effective_include_prereleases(current_version: &str, config_override: Option<bool>) -> bool {
    if let Some(explicit) = config_override {
        return explicit;
    }
    ReleaseSemver::parse(current_version).is_some_and(|v| v.is_prerelease())
}

pub fn detect_install_mode(exe_path: &Path) -> DesktopInstallMode {
    if exe_path
        .parent()
        .is_some_and(|dir| dir.join("uninstall.exe").is_file())
    {
        DesktopInstallMode::NsisInstaller
    } else {
        DesktopInstallMode::Portable
    }
}

pub fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn validate_github_release_asset_url(
    raw_url: &str,
    allow_loopback_http: bool,
) -> Result<Url, DesktopUpdaterError> {
    let parsed = Url::parse(raw_url.trim())
        .map_err(|e| DesktopUpdaterError::UntrustedUrl(format!("malformed URL: {e}")))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(DesktopUpdaterError::UntrustedUrl(
            "credentials in URL rejected".to_string(),
        ));
    }
    if allow_loopback_http
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
    {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" {
        return Err(DesktopUpdaterError::UntrustedUrl(
            "HTTPS required for release downloads".to_string(),
        ));
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let path_lower = parsed.path().to_ascii_lowercase();
    let repo_lower = GITHUB_REPO_SLUG.to_ascii_lowercase();
    let allowed = (host == "github.com"
        && path_lower.starts_with(&format!("/{repo_lower}/releases/download/")))
        || (host == "api.github.com"
            && path_lower.starts_with(&format!("/repos/{repo_lower}/releases/assets/")));
    if !allowed {
        return Err(DesktopUpdaterError::UntrustedUrl(format!(
            "asset URL is outside {GITHUB_REPO_SLUG} GitHub Releases"
        )));
    }
    Ok(parsed)
}

pub fn is_trusted_github_asset_redirect(url: &Url, allow_loopback_http: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if allow_loopback_http
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
    {
        return true;
    }
    if url.scheme() != "https" {
        return false;
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "github.com"
        || host == "api.github.com"
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

pub fn sanitize_release_html_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let prefix = format!("/{}/releases/tag/", GITHUB_REPO_SLUG.to_ascii_lowercase());
    if host == "github.com" && parsed.path().to_ascii_lowercase().starts_with(&prefix) {
        Some(parsed.to_string())
    } else {
        None
    }
}

pub fn lookup_sha256_for_asset(
    checksums_text: &str,
    expected_asset_name: &str,
) -> Result<String, DesktopUpdaterError> {
    if !is_safe_asset_filename(expected_asset_name) {
        return Err(DesktopUpdaterError::Checksum(
            "unsafe target asset filename".to_string(),
        ));
    }
    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(name_token) = parts.next() else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        let clean_name = name_token
            .strip_prefix('*')
            .unwrap_or(name_token)
            .strip_prefix("./")
            .unwrap_or(name_token.strip_prefix('*').unwrap_or(name_token));
        if clean_name == expected_asset_name {
            let normalized = hash_raw.to_ascii_lowercase();
            if normalized.len() != 64 || !normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(DesktopUpdaterError::Checksum(format!(
                    "malformed SHA-256 digest in checksum manifest for {expected_asset_name}"
                )));
            }
            return Ok(normalized);
        }
    }
    Err(DesktopUpdaterError::Checksum(format!(
        "asset '{expected_asset_name}' not listed in SHA256SUMS.txt"
    )))
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubAssetDto {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubReleaseDto {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub assets: Vec<GitHubAssetDto>,
}

fn truncate_release_notes(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 600;
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= MAX_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    Some(out)
}

pub fn parse_desktop_release_tag(raw_tag: &str) -> Option<(String, ReleaseSemver)> {
    let clean_ver = raw_tag.trim().strip_prefix(DESKTOP_RELEASE_TAG_PREFIX)?;
    if !clean_ver.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || clean_ver != clean_ver.trim()
    {
        return None;
    }
    let semver = ReleaseSemver::parse(clean_ver)?;
    Some((clean_ver.to_string(), semver))
}

pub(crate) fn select_best_release_candidate(
    releases: &[GitHubReleaseDto],
    current_version: &str,
    include_prereleases: bool,
    install_mode: DesktopInstallMode,
    allow_loopback_http: bool,
) -> Option<ResolvedReleaseCandidate> {
    let current_semver = ReleaseSemver::parse(current_version)?;
    let required_suffix = match install_mode {
        DesktopInstallMode::Portable => "-windows-x64-portable.exe",
        DesktopInstallMode::NsisInstaller => "-windows-x64-setup.exe",
    };

    let mut best: Option<(ReleaseSemver, ResolvedReleaseCandidate)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some((clean_ver, rel_semver)) = parse_desktop_release_tag(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || rel_semver.is_prerelease();
        if !include_prereleases && is_pre {
            continue;
        }
        if rel_semver <= current_semver {
            continue;
        }

        let Some(bin_asset) = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            is_safe_asset_filename(&a.name)
                && lower.starts_with("ninjanvr-console-")
                && lower.ends_with(required_suffix)
                && a.size > 0
                && a.size <= MAX_BINARY_DOWNLOAD_BYTES
                && validate_github_release_asset_url(&a.browser_download_url, allow_loopback_http)
                    .is_ok()
        }) else {
            continue;
        };

        let Some(sums_asset) = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            is_safe_asset_filename(&a.name)
                && lower.ends_with("sha256sums.txt")
                && a.size <= MAX_CHECKSUMS_BYTES as u64
                && validate_github_release_asset_url(&a.browser_download_url, allow_loopback_http)
                    .is_ok()
        }) else {
            continue;
        };

        let candidate = ResolvedReleaseCandidate {
            view: AvailableReleaseView {
                tag_name: rel.tag_name.trim().to_string(),
                version: clean_ver,
                prerelease: is_pre,
                published_at: rel.published_at.clone(),
                html_url: rel.html_url.as_deref().and_then(sanitize_release_html_url),
                asset_name: bin_asset.name.clone(),
                asset_size_bytes: bin_asset.size,
                release_notes_excerpt: truncate_release_notes(rel.body.as_deref()),
            },
            asset_download_url: bin_asset.browser_download_url.trim().to_string(),
            checksums_name: sums_asset.name.clone(),
            checksums_download_url: sums_asset.browser_download_url.trim().to_string(),
        };

        let replace = best
            .as_ref()
            .is_none_or(|(best_ver, _)| &rel_semver > best_ver);
        if replace {
            best = Some((rel_semver, candidate));
        }
    }

    best.map(|(_, c)| c)
}

#[derive(Debug, Clone)]
pub struct UpdaterEndpointConfig {
    pub releases_api_url: String,
    pub executable_path: PathBuf,
    pub temp_dir: PathBuf,
    pub allow_loopback_http: bool,
    pub require_pe_mz_header: bool,
}

impl UpdaterEndpointConfig {
    pub fn production() -> Self {
        let executable_path =
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ninjanvr-console.exe"));
        Self {
            releases_api_url: DEFAULT_GITHUB_RELEASES_API_URL.to_string(),
            executable_path,
            temp_dir: crate::config::resolve_app_data_dir().join("updates"),
            allow_loopback_http: false,
            require_pe_mz_header: true,
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn build_updater_http_client(
    roots: Arc<rustls::RootCertStore>,
    current_version: &str,
    allow_loopback_http: bool,
    overall_timeout: Duration,
) -> Result<reqwest::Client, DesktopUpdaterError> {
    crate::tls_tofu::ensure_rustls_crypto_provider();
    let provider = crate::tls_tofu::default_rustls_crypto_provider();
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| DesktopUpdaterError::Network(format!("TLS init failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if is_trusted_github_asset_redirect(attempt.url(), allow_loopback_http) {
            attempt.follow()
        } else {
            attempt.error("redirect to untrusted host blocked")
        }
    });

    let ua = format!("NinjaNVR-Console/{}", current_version.trim());
    reqwest::Client::builder()
        .user_agent(ua)
        .connect_timeout(Duration::from_secs(10))
        .timeout(overall_timeout)
        .redirect(redirect_policy)
        .use_preconfigured_tls(tls_cfg)
        .build()
        .map_err(|e| DesktopUpdaterError::Network(format!("HTTP client init failed: {e}")))
}

pub(crate) async fn check_github_releases(
    roots: Arc<rustls::RootCertStore>,
    endpoint: &UpdaterEndpointConfig,
    current_version: &str,
    include_prereleases: bool,
    install_mode: DesktopInstallMode,
) -> Result<Option<ResolvedReleaseCandidate>, DesktopUpdaterError> {
    let api_url = Url::parse(endpoint.releases_api_url.trim())
        .map_err(|e| DesktopUpdaterError::UntrustedUrl(format!("invalid API URL: {e}")))?;
    if !endpoint.allow_loopback_http && api_url.scheme() != "https" {
        return Err(DesktopUpdaterError::UntrustedUrl(
            "HTTPS required for GitHub Releases API".to_string(),
        ));
    }

    let client = build_updater_http_client(
        roots,
        current_version,
        endpoint.allow_loopback_http,
        Duration::from_secs(20),
    )?;
    let resp = client
        .get(api_url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| DesktopUpdaterError::Network(e.to_string()))?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(DesktopUpdaterError::Network(format!(
            "GitHub API rate limit reached (HTTP {status}). Please try again later."
        )));
    }
    if !status.is_success() {
        return Err(DesktopUpdaterError::Network(format!(
            "GitHub Releases API returned HTTP {status}"
        )));
    }

    let releases: Vec<GitHubReleaseDto> = resp
        .json()
        .await
        .map_err(|e| DesktopUpdaterError::Network(format!("invalid GitHub JSON response: {e}")))?;

    Ok(select_best_release_candidate(
        &releases,
        current_version,
        include_prereleases,
        install_mode,
        endpoint.allow_loopback_http,
    ))
}

fn constant_time_eq_ascii(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn append_backup_suffix(exe_path: &Path, suffix: &str) -> PathBuf {
    let mut os = exe_path.as_os_str().to_os_string();
    os.push(format!(".{suffix}"));
    PathBuf::from(os)
}

fn open_exclusive_staging_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Exclusive lock during download prevents concurrent local modification (TOCTOU).
        opts.share_mode(0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn rename_with_windows_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    const MAX_ATTEMPTS: usize = 8;
    const RETRY_DELAY: Duration = Duration::from_millis(120);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let transient_lock = err.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5 | 32));
                if transient_lock && attempt < MAX_ATTEMPTS {
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
                return Err(err);
            }
        }
    }
}

pub fn atomic_swap_portable_executable(
    current_exe: &Path,
    staged_path: &Path,
) -> Result<(), DesktopUpdaterError> {
    atomic_swap_portable_executable_with_renamer(
        current_exe,
        staged_path,
        rename_with_windows_retry,
    )
}

pub(crate) fn atomic_swap_portable_executable_with_renamer<R>(
    current_exe: &Path,
    staged_path: &Path,
    mut renamer: R,
) -> Result<(), DesktopUpdaterError>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if !current_exe.is_file() {
        return Err(DesktopUpdaterError::Filesystem(format!(
            "target executable not found at {}",
            current_exe.display()
        )));
    }
    if !staged_path.is_file() {
        return Err(DesktopUpdaterError::Filesystem(format!(
            "staged update binary not found at {}",
            staged_path.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| DesktopUpdaterError::Filesystem(format!("chmod +x failed: {e}")))?;
    }

    let primary_backup = append_backup_suffix(current_exe, "old");
    let backup_path = if primary_backup.exists() && std::fs::remove_file(&primary_backup).is_err() {
        append_backup_suffix(current_exe, &format!("{}.old", std::process::id()))
    } else {
        primary_backup
    };

    if let Err(err) = renamer(current_exe, &backup_path) {
        let _ = std::fs::remove_file(staged_path);
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            return Err(DesktopUpdaterError::WriteProtectedDirectory(
                current_exe.display().to_string(),
            ));
        }
        return Err(DesktopUpdaterError::Filesystem(format!(
            "failed to move running binary aside: {err}"
        )));
    }

    if let Err(swap_err) = renamer(staged_path, current_exe) {
        return match renamer(&backup_path, current_exe) {
            Ok(()) => {
                let _ = std::fs::remove_file(staged_path);
                Err(DesktopUpdaterError::Filesystem(format!(
                    "failed to place new executable (rolled back cleanly): {swap_err}"
                )))
            }
            Err(rollback_err) => Err(DesktopUpdaterError::Filesystem(format!(
                "failed to place new executable ({swap_err}) and rollback also failed ({rollback_err}); original binary preserved at {}",
                backup_path.display()
            ))),
        };
    }

    Ok(())
}

pub fn cleanup_stale_update_artifacts(executable_path: &Path, temp_dir: &Path) {
    let tmp_cutoff = SystemTime::now().checked_sub(STALE_TMP_ARTIFACT_MAX_AGE);
    if let Some(parent) = executable_path.parent()
        && let Some(exe_name) = executable_path.file_name().and_then(|n| n.to_str())
        && let Ok(entries) = std::fs::read_dir(parent)
    {
        let old_prefix = format!("{exe_name}.");
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with(&old_prefix) {
                continue;
            }
            if name.ends_with(".old") {
                let _ = std::fs::remove_file(&path);
            } else if name.contains("ninjanvr-update-") && name.ends_with(".tmp") {
                let is_stale = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .zip(tmp_cutoff)
                    .is_some_and(|(mtime, limit)| mtime < limit);
                if is_stale {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(temp_dir) {
        let cutoff = SystemTime::now().checked_sub(Duration::from_secs(3600));
        for entry in entries.flatten() {
            let path = entry.path();
            let is_stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .zip(cutoff)
                .is_some_and(|(mtime, limit)| mtime < limit);
            if is_stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

async fn fetch_bounded_checksums_text(
    client: &reqwest::Client,
    checksums_url: Url,
) -> Result<String, DesktopUpdaterError> {
    let resp = client
        .get(checksums_url)
        .send()
        .await
        .map_err(|e| DesktopUpdaterError::Network(format!("checksums fetch failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(DesktopUpdaterError::Network(format!(
            "checksums download returned HTTP {}",
            resp.status()
        )));
    }
    let mut buf = Vec::with_capacity(1024);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res
            .map_err(|e| DesktopUpdaterError::Network(format!("checksums stream: {e}")))?;
        if buf.len().saturating_add(chunk.len()) > MAX_CHECKSUMS_BYTES {
            return Err(DesktopUpdaterError::Checksum(
                "SHA256SUMS.txt exceeded 64 KiB safety limit".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|_| DesktopUpdaterError::Checksum("SHA256SUMS.txt is not valid UTF-8".to_string()))
}

pub(crate) async fn download_and_stage_update<F>(
    roots: Arc<rustls::RootCertStore>,
    endpoint: &UpdaterEndpointConfig,
    current_version: &str,
    install_mode: DesktopInstallMode,
    candidate: &ResolvedReleaseCandidate,
    mut on_progress: F,
) -> Result<UpdateRelaunchPlan, DesktopUpdaterError>
where
    F: FnMut(DesktopUpdatePhase, u64, Option<u64>) + Send,
{
    if !is_safe_asset_filename(&candidate.view.asset_name) {
        return Err(DesktopUpdaterError::UntrustedUrl(
            "unsafe binary asset filename".to_string(),
        ));
    }
    let checksums_url = validate_github_release_asset_url(
        &candidate.checksums_download_url,
        endpoint.allow_loopback_http,
    )?;
    let binary_url = validate_github_release_asset_url(
        &candidate.asset_download_url,
        endpoint.allow_loopback_http,
    )?;

    let nonce: u64 = rand::random();
    let staging_path = match install_mode {
        DesktopInstallMode::Portable => {
            let parent = endpoint.executable_path.parent().ok_or_else(|| {
                DesktopUpdaterError::Filesystem("cannot resolve executable directory".to_string())
            })?;
            let exe_name = endpoint
                .executable_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("ninjanvr-console.exe");
            parent.join(format!("{exe_name}.ninjanvr-update-{nonce:016x}.tmp"))
        }
        DesktopInstallMode::NsisInstaller => {
            tokio::fs::create_dir_all(&endpoint.temp_dir)
                .await
                .map_err(|e| DesktopUpdaterError::Filesystem(e.to_string()))?;
            endpoint
                .temp_dir
                .join(format!("ninjanvr-setup-{nonce:016x}.tmp"))
        }
    };

    let staging_open_path = staging_path.clone();
    let std_file =
        match tokio::task::spawn_blocking(move || open_exclusive_staging_file(&staging_open_path))
            .await
            .map_err(|e| DesktopUpdaterError::Filesystem(e.to_string()))?
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(DesktopUpdaterError::WriteProtectedDirectory(
                    staging_path.display().to_string(),
                ));
            }
            Err(err) => {
                return Err(DesktopUpdaterError::Filesystem(format!(
                    "failed to create staging file {}: {err}",
                    staging_path.display()
                )));
            }
        };
    let mut file = tokio::fs::File::from_std(std_file);

    let result: Result<UpdateRelaunchPlan, DesktopUpdaterError> = async {
        let client = build_updater_http_client(
            roots,
            current_version,
            endpoint.allow_loopback_http,
            Duration::from_secs(300),
        )?;

        let checksums_text = fetch_bounded_checksums_text(&client, checksums_url).await?;
        let expected_sha256 = lookup_sha256_for_asset(&checksums_text, &candidate.view.asset_name)?;

        let total_hint = Some(candidate.view.asset_size_bytes).filter(|&s| s > 0);
        on_progress(DesktopUpdatePhase::Downloading, 0, total_hint);

        let resp =
            client.get(binary_url).send().await.map_err(|e| {
                DesktopUpdaterError::Network(format!("binary download failed: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(DesktopUpdaterError::Network(format!(
                "binary download returned HTTP {}",
                resp.status()
            )));
        }
        let total_bytes = resp.content_length().filter(|&n| n > 0).or(total_hint);

        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut last_reported: u64 = 0;
        let mut mz_prefix = Vec::with_capacity(2);
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res
                .map_err(|e| DesktopUpdaterError::Network(format!("download interrupted: {e}")))?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > MAX_BINARY_DOWNLOAD_BYTES {
                return Err(DesktopUpdaterError::Filesystem(
                    "downloaded binary exceeded 256 MiB safety limit".to_string(),
                ));
            }
            if mz_prefix.len() < 2 {
                let take = (2 - mz_prefix.len()).min(chunk.len());
                mz_prefix.extend_from_slice(&chunk[..take]);
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| DesktopUpdaterError::Filesystem(format!("disk write failed: {e}")))?;

            if downloaded.saturating_sub(last_reported) >= 131_072 {
                last_reported = downloaded;
                on_progress(DesktopUpdatePhase::Downloading, downloaded, total_bytes);
            }
        }

        file.flush()
            .await
            .map_err(|e| DesktopUpdaterError::Filesystem(format!("flush failed: {e}")))?;
        file.sync_all()
            .await
            .map_err(|e| DesktopUpdaterError::Filesystem(format!("fsync failed: {e}")))?;
        drop(file);

        on_progress(DesktopUpdatePhase::Verifying, downloaded, total_bytes);

        if downloaded == 0 {
            return Err(DesktopUpdaterError::Checksum(
                "downloaded binary is empty".to_string(),
            ));
        }
        if endpoint.require_pe_mz_header && mz_prefix.as_slice() != b"MZ" {
            return Err(DesktopUpdaterError::Checksum(
                "downloaded file is not a valid Windows PE executable (missing MZ header)"
                    .to_string(),
            ));
        }

        let actual_sha256 = hex_encode_lower(&hasher.finalize());
        if !constant_time_eq_ascii(actual_sha256.as_bytes(), expected_sha256.as_bytes()) {
            return Err(DesktopUpdaterError::Checksum(format!(
                "SHA-256 mismatch for {} (expected {expected_sha256}, got {actual_sha256})",
                candidate.view.asset_name
            )));
        }

        on_progress(DesktopUpdatePhase::Installing, downloaded, total_bytes);

        match install_mode {
            DesktopInstallMode::Portable => {
                let exe_target = endpoint.executable_path.clone();
                let staged = staging_path.clone();
                tokio::task::spawn_blocking(move || {
                    atomic_swap_portable_executable(&exe_target, &staged)
                })
                .await
                .map_err(|e| DesktopUpdaterError::Filesystem(e.to_string()))??;

                Ok(UpdateRelaunchPlan::PortableReplaced {
                    executable_path: endpoint.executable_path.clone(),
                })
            }
            DesktopInstallMode::NsisInstaller => {
                let final_installer = endpoint.temp_dir.join(&candidate.view.asset_name);
                let _ = tokio::fs::remove_file(&final_installer).await;
                let staged = staging_path.clone();
                let target_inst = final_installer.clone();
                tokio::task::spawn_blocking(move || {
                    rename_with_windows_retry(&staged, &target_inst)
                })
                .await
                .map_err(|e| DesktopUpdaterError::Filesystem(e.to_string()))?
                .map_err(|e| {
                    DesktopUpdaterError::Filesystem(format!(
                        "failed to finalize NSIS setup binary: {e}"
                    ))
                })?;
                Ok(UpdateRelaunchPlan::NsisSilentUpgrade {
                    installer_path: final_installer,
                })
            }
        }
    }
    .await;

    if result.is_err() && endpoint.executable_path.exists() {
        let _ = tokio::fs::remove_file(&staging_path).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_semver_orders_stable_and_numeric_rc_tags_correctly() {
        let v220 = ReleaseSemver::parse("v2.2.0").unwrap();
        let rc9 = ReleaseSemver::parse("v2.3.0-rc.9").unwrap();
        let rc23 = ReleaseSemver::parse("2.3.0-rc.23+win64").unwrap();
        let v230 = ReleaseSemver::parse("v2.3.0").unwrap();

        assert!(v220 < rc9);
        assert!(rc9 < rc23);
        assert!(rc23 < v230);
        assert!(!v230.is_prerelease());
        assert!(rc23.is_prerelease());
        assert!(ReleaseSemver::parse("not-a-version").is_none());
        assert!(ReleaseSemver::parse("1.2").is_none());

        assert_eq!(
            parse_desktop_release_tag("desktop-v0.1.0").unwrap().0,
            "0.1.0"
        );
        assert!(parse_desktop_release_tag("v2.3.0").is_none());
        assert!(parse_desktop_release_tag("desktop-latest").is_none());
        assert!(parse_desktop_release_tag("desktop-v 0.1.0").is_none());
        assert!(parse_desktop_release_tag("desktop-vv0.1.0").is_none());
    }

    #[test]
    fn effective_include_prereleases_follows_running_track_unless_overridden() {
        assert!(effective_include_prereleases("2.3.0-rc.23", None));
        assert!(!effective_include_prereleases("2.3.0", None));
        assert!(effective_include_prereleases("2.3.0", Some(true)));
        assert!(!effective_include_prereleases("2.3.0-rc.23", Some(false)));
    }

    #[test]
    fn lookup_sha256_parses_gnu_and_binary_manifests_and_rejects_bad_digests() {
        let sums = "\
# Release checksums
aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899  NinjaNVR-Console-2.3.0-windows-x64-portable.exe
11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff *NinjaNVR-Console-2.3.0-windows-x64-setup.exe
";
        assert_eq!(
            lookup_sha256_for_asset(sums, "NinjaNVR-Console-2.3.0-windows-x64-portable.exe")
                .unwrap(),
            "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
        );
        assert_eq!(
            lookup_sha256_for_asset(sums, "NinjaNVR-Console-2.3.0-windows-x64-setup.exe").unwrap(),
            "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff"
        );
        assert!(lookup_sha256_for_asset(sums, "missing.exe").is_err());
    }

    #[test]
    fn url_validators_enforce_justshinobi_ninjanvr_https_allowlist() {
        assert!(
            validate_github_release_asset_url(
                "https://github.com/JustShinobi/NinjaNVR/releases/download/v2.3.0/NinjaNVR-Console-2.3.0-windows-x64-portable.exe",
                false
            )
            .is_ok()
        );
        assert!(
            validate_github_release_asset_url(
                "http://github.com/JustShinobi/NinjaNVR/releases/download/v2.3.0/app.exe",
                false
            )
            .is_err()
        );
        assert!(
            validate_github_release_asset_url(
                "https://github.com/evil-org/NinjaNVR/releases/download/v2.3.0/app.exe",
                false
            )
            .is_err()
        );
        assert!(
            validate_github_release_asset_url(
                "https://user:pass@github.com/JustShinobi/NinjaNVR/releases/download/v2.3.0/app.exe",
                false
            )
            .is_err()
        );

        let cdn =
            Url::parse("https://objects.githubusercontent.com/github-production-release-asset/123")
                .unwrap();
        let attacker = Url::parse("https://evil.example.com/payload.exe").unwrap();
        assert!(is_trusted_github_asset_redirect(&cdn, false));
        assert!(!is_trusted_github_asset_redirect(&attacker, false));
        assert!(
            sanitize_release_html_url(
                "https://github.com/JustShinobi/NinjaNVR/releases/tag/v2.3.0"
            )
            .is_some()
        );
        assert!(sanitize_release_html_url("javascript:alert(1)").is_none());
    }

    #[test]
    fn select_best_candidate_ignores_server_tags_and_incomplete_ci_releases() {
        let server_release = GitHubReleaseDto {
            tag_name: "v9.9.9".to_string(),
            draft: false,
            prerelease: false,
            published_at: None,
            html_url: None,
            body: Some("Server release must never match desktop updater".to_string()),
            assets: vec![
                GitHubAssetDto {
                    name: "NinjaNVR-Console-9.9.9-windows-x64-portable.exe".to_string(),
                    browser_download_url: "https://github.com/JustShinobi/NinjaNVR/releases/download/v9.9.9/NinjaNVR-Console-9.9.9-windows-x64-portable.exe".to_string(),
                    size: 31_000_000,
                },
                GitHubAssetDto {
                    name: "NinjaNVR-Console-9.9.9-windows-x64-SHA256SUMS.txt".to_string(),
                    browser_download_url: "https://github.com/JustShinobi/NinjaNVR/releases/download/v9.9.9/NinjaNVR-Console-9.9.9-windows-x64-SHA256SUMS.txt".to_string(),
                    size: 256,
                },
            ],
        };
        let rolling_alias = GitHubReleaseDto {
            tag_name: "desktop-latest".to_string(),
            draft: false,
            prerelease: false,
            published_at: None,
            html_url: None,
            body: None,
            assets: Vec::new(),
        };
        let incomplete_rc2 = GitHubReleaseDto {
            tag_name: "desktop-v0.2.0-rc.2".to_string(),
            draft: false,
            prerelease: true,
            published_at: None,
            html_url: None,
            body: Some("Windows job still building...".to_string()),
            assets: Vec::new(),
        };
        let complete_rc1 = GitHubReleaseDto {
            tag_name: "desktop-v0.2.0-rc.1".to_string(),
            draft: false,
            prerelease: true,
            published_at: Some("2026-12-08T20:00:00Z".to_string()),
            html_url: Some(
                "https://github.com/JustShinobi/NinjaNVR/releases/tag/desktop-v0.2.0-rc.1"
                    .to_string(),
            ),
            body: Some("### Features\n- Self-update support".to_string()),
            assets: vec![
                GitHubAssetDto {
                    name: "NinjaNVR-Console-0.2.0-rc.1-windows-x64-portable.exe".to_string(),
                    browser_download_url: "https://github.com/JustShinobi/NinjaNVR/releases/download/desktop-v0.2.0-rc.1/NinjaNVR-Console-0.2.0-rc.1-windows-x64-portable.exe".to_string(),
                    size: 31_000_000,
                },
                GitHubAssetDto {
                    name: "NinjaNVR-Console-0.2.0-rc.1-windows-x64-setup.exe".to_string(),
                    browser_download_url: "https://github.com/JustShinobi/NinjaNVR/releases/download/desktop-v0.2.0-rc.1/NinjaNVR-Console-0.2.0-rc.1-windows-x64-setup.exe".to_string(),
                    size: 24_000_000,
                },
                GitHubAssetDto {
                    name: "NinjaNVR-Console-0.2.0-rc.1-windows-x64-SHA256SUMS.txt".to_string(),
                    browser_download_url: "https://github.com/JustShinobi/NinjaNVR/releases/download/desktop-v0.2.0-rc.1/NinjaNVR-Console-0.2.0-rc.1-windows-x64-SHA256SUMS.txt".to_string(),
                    size: 256,
                },
            ],
        };

        let releases = vec![server_release, rolling_alias, incomplete_rc2, complete_rc1];
        let portable = select_best_release_candidate(
            &releases,
            "0.1.0",
            true,
            DesktopInstallMode::Portable,
            false,
        )
        .unwrap();
        assert_eq!(portable.view.version, "0.2.0-rc.1");
        assert!(portable.view.asset_name.ends_with("-portable.exe"));

        let nsis = select_best_release_candidate(
            &releases,
            "0.1.0",
            true,
            DesktopInstallMode::NsisInstaller,
            false,
        )
        .unwrap();
        assert!(nsis.view.asset_name.ends_with("-setup.exe"));

        assert!(
            select_best_release_candidate(
                &releases,
                "0.1.0",
                false,
                DesktopInstallMode::Portable,
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn portable_atomic_swap_and_startup_cleanup_preserve_integrity() {
        let nonce: u64 = rand::random();
        let dir = std::env::temp_dir().join(format!("ninjanvr-upd-swap-{nonce:016x}"));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("ninjanvr-console.exe");
        let staged = dir.join("ninjanvr-console.exe.ninjanvr-update-1.tmp");
        std::fs::write(&exe, b"MZ-old-binary").unwrap();
        std::fs::write(&staged, b"MZ-new-binary").unwrap();

        assert_eq!(detect_install_mode(&exe), DesktopInstallMode::Portable);
        atomic_swap_portable_executable(&exe, &staged).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"MZ-new-binary");
        assert!(dir.join("ninjanvr-console.exe.old").is_file());

        // Fresh .tmp files must NOT be deleted during the 2s post-startup cleanup window
        let fresh_tmp = dir.join("ninjanvr-console.exe.ninjanvr-update-fresh.tmp");
        std::fs::write(&fresh_tmp, b"in-flight").unwrap();
        cleanup_stale_update_artifacts(&exe, &dir.join("tmp"));
        assert!(!dir.join("ninjanvr-console.exe.old").exists());
        assert!(fresh_tmp.is_file());
        let _ = std::fs::remove_file(&fresh_tmp);

        std::fs::write(dir.join("uninstall.exe"), b"MZ").unwrap();
        assert_eq!(detect_install_mode(&exe), DesktopInstallMode::NsisInstaller);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portable_atomic_swap_rolls_back_or_preserves_backup_when_second_rename_fails() {
        let nonce: u64 = rand::random();
        let dir = std::env::temp_dir().join(format!("ninjanvr-upd-rb-{nonce:016x}"));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("ninjanvr-console.exe");
        let staged = dir.join("ninjanvr-console.exe.ninjanvr-update-rb.tmp");
        std::fs::write(&exe, b"MZ-original").unwrap();
        std::fs::write(&staged, b"MZ-candidate").unwrap();

        // Case 1: 2nd rename fails, rollback succeeds -> original binary restored, staged deleted
        let mut step = 0usize;
        let err = atomic_swap_portable_executable_with_renamer(&exe, &staged, |from, to| {
            step += 1;
            if step == 2 {
                Err(std::io::Error::other("simulated swap failure"))
            } else {
                std::fs::rename(from, to)
            }
        })
        .unwrap_err();
        assert!(err.to_string().contains("rolled back cleanly"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"MZ-original");
        assert!(!staged.exists());

        // Case 2: Both 2nd rename and rollback fail -> .old and staged are preserved on disk
        std::fs::write(&staged, b"MZ-candidate-2").unwrap();
        let mut step2 = 0usize;
        let err2 = atomic_swap_portable_executable_with_renamer(&exe, &staged, |from, to| {
            step2 += 1;
            if step2 >= 2 {
                Err(std::io::Error::other("simulated persistent lock"))
            } else {
                std::fs::rename(from, to)
            }
        })
        .unwrap_err();
        assert!(err2.to_string().contains("rollback also failed"));
        assert!(dir.join("ninjanvr-console.exe.old").is_file());
        assert!(staged.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
