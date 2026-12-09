use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, delete, get, post};
use axum_extra::extract::cookie::{Cookie as AxumCookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{RwLock, watch};

use crate::config::{
    DesktopConfig, ServerProfile, normalize_server_url, normalize_tls_fingerprint,
    validate_profile_id,
};
use crate::power::set_display_awake_inhibitor;
use crate::proxy::{proxy_http_handler, proxy_ws_handler};
use crate::tls_tofu::{
    build_native_root_store, build_tls_client_config, inspect_untrusted_peer_leaf_if_cert_rejected,
};
use crate::updater::{
    BACKGROUND_UPDATE_CHECK_INTERVAL, DesktopUpdatePhase, DesktopUpdateSnapshot,
    DesktopUpdaterError, ResolvedReleaseCandidate, UpdateRelaunchPlan, UpdaterEndpointConfig,
    check_github_releases, detect_install_mode, download_and_stage_update,
    effective_include_prereleases, now_epoch_ms,
};
use crate::vault::SecretVault;

pub const GATE_COOKIE_NAME: &str = "__ninjanvr_desktop_gate";
const BOOTSTRAP_NONCE_TTL: Duration = Duration::from_secs(60);
const BOOTSTRAP_NONCE_CAP: usize = 32;
const SPA_CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob: https:; media-src 'self' blob:; worker-src 'self' blob:; child-src 'self' blob:; frame-src 'self'; connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'self'; object-src 'none'";

pub struct EmbeddedAsset {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

pub trait EmbeddedAssetProvider: Send + Sync {
    fn get_asset(&self, path: &str) -> Option<EmbeddedAsset>;
}

pub struct DiskAssetProvider {
    dist_dir: PathBuf,
}

impl DiskAssetProvider {
    pub fn new(dist_dir: PathBuf) -> Self {
        Self { dist_dir }
    }
}

impl EmbeddedAssetProvider for DiskAssetProvider {
    fn get_asset(&self, path: &str) -> Option<EmbeddedAsset> {
        let rel = path.trim_start_matches('/');
        if rel.is_empty() || rel.contains("..") || rel.contains('\\') {
            return None;
        }
        let candidate = self.dist_dir.join(rel);
        let bytes = std::fs::read(&candidate).ok()?;
        let mime_type = guess_mime_type(rel).to_string();
        Some(EmbeddedAsset { bytes, mime_type })
    }
}

pub fn guess_mime_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DesktopWindowAction {
    ToggleFullscreen,
    SetAlwaysOnTop { enabled: bool },
    SetPreventDisplaySleep { enabled: bool },
    SetMinimizeToTray { enabled: bool },
    SetUpdateIncludePrereleases { enabled: bool },
    SpawnWallWindow,
}

pub trait DesktopShellHooks: Send + Sync {
    fn apply_window_action(&self, action: &DesktopWindowAction) -> anyhow::Result<Option<bool>>;
    fn start_sso_popup(
        &self,
        profile_id: String,
        server_url: String,
        attempt_id: u64,
    ) -> anyhow::Result<()>;
    fn cancel_sso_popup(&self);
    fn relaunch_for_update(&self, plan: UpdateRelaunchPlan) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Serialize)]
pub struct DesktopServerProfileView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub trusted_tls_sha256: Option<String>,
    pub has_api_token: bool,
    pub has_session_cookies: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DesktopStatusPayload {
    pub desktop: bool,
    pub version: String,
    pub active_profile_id: Option<String>,
    pub active_profile: Option<DesktopServerProfileView>,
    pub profiles: Vec<DesktopServerProfileView>,
    pub minimize_to_tray: bool,
    pub prevent_display_sleep: bool,
    pub always_on_top: bool,
    pub fullscreen: bool,
    pub sso_in_progress: bool,
    pub sso_completed_seq: u64,
    pub open_modal_seq: u64,
    pub update: DesktopUpdateSnapshot,
}

pub(crate) struct ActiveHttpPool {
    pub profile_id: String,
    pub server_url: String,
    pub http_client: reqwest::Client,
    pub tls_config: Arc<rustls::ClientConfig>,
}

pub(crate) struct GatewayInner {
    pub config: DesktopConfig,
    pub vault: SecretVault,
    pub active_pool: Option<ActiveHttpPool>,
    pub fullscreen: bool,
    pub sso_in_progress: bool,
    pub sso_attempt_id: u64,
    pub sso_completed_seq: u64,
    pub open_modal_seq: u64,
    pub version: String,
    pub update_channel_seq: u64,
    pub update_phase: DesktopUpdatePhase,
    pub update_candidate: Option<ResolvedReleaseCandidate>,
    pub update_last_checked_epoch_ms: Option<u64>,
    pub update_error: Option<String>,
}

#[derive(Clone)]
pub struct GatewayState {
    pub(crate) config_path: PathBuf,
    pub(crate) vault_path: PathBuf,
    pub(crate) roots: Arc<rustls::RootCertStore>,
    pub(crate) gate_cookie_value: String,
    pub(crate) bootstrap_nonces: Arc<Mutex<BTreeMap<String, Instant>>>,
    pub(crate) bound_port: Arc<AtomicU16>,
    pub(crate) minimize_to_tray_flag: Arc<AtomicBool>,
    pub(crate) always_on_top_flag: Arc<AtomicBool>,
    pub(crate) assets: Arc<dyn EmbeddedAssetProvider>,
    pub(crate) shell_hooks: Arc<RwLock<Option<Arc<dyn DesktopShellHooks>>>>,
    pub(crate) inner: Arc<RwLock<GatewayInner>>,
    pub(crate) epoch_tx: watch::Sender<u64>,
    pub(crate) status_tx: watch::Sender<u64>,
    pub(crate) updater_endpoint: Arc<UpdaterEndpointConfig>,
    pub(crate) active_staging_phase: Arc<AtomicU8>,
    pub(crate) update_downloaded_bytes: Arc<AtomicU64>,
    pub(crate) update_total_bytes: Arc<AtomicU64>,
}

const fn encode_staging_phase(phase: DesktopUpdatePhase) -> u8 {
    match phase {
        DesktopUpdatePhase::Downloading => 1,
        DesktopUpdatePhase::Verifying => 2,
        DesktopUpdatePhase::Installing => 3,
        _ => 0,
    }
}

const fn decode_staging_phase(code: u8) -> Option<DesktopUpdatePhase> {
    match code {
        1 => Some(DesktopUpdatePhase::Downloading),
        2 => Some(DesktopUpdatePhase::Verifying),
        3 => Some(DesktopUpdatePhase::Installing),
        _ => None,
    }
}

fn random_hex_256() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

impl GatewayState {
    pub fn new(
        config_path: PathBuf,
        vault_path: PathBuf,
        assets: Arc<dyn EmbeddedAssetProvider>,
    ) -> anyhow::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roots = build_native_root_store();
        let config = DesktopConfig::load_or_default(&config_path);
        let vault = SecretVault::load_or_default(&vault_path);
        set_display_awake_inhibitor(config.prevent_display_sleep);
        let active_pool = if let Some(active) = config.active_profile() {
            Some(build_active_pool(roots.clone(), active)?)
        } else {
            None
        };
        let minimize_flag = Arc::new(AtomicBool::new(config.minimize_to_tray));
        let always_on_top_flag = Arc::new(AtomicBool::new(config.always_on_top));
        let (epoch_tx, _) = watch::channel(1u64);
        let (status_tx, _) = watch::channel(1u64);
        Ok(Self {
            config_path,
            vault_path,
            roots,
            gate_cookie_value: random_hex_256(),
            bootstrap_nonces: Arc::new(Mutex::new(BTreeMap::new())),
            bound_port: Arc::new(AtomicU16::new(0)),
            minimize_to_tray_flag: minimize_flag,
            always_on_top_flag,
            assets,
            shell_hooks: Arc::new(RwLock::new(None)),
            inner: Arc::new(RwLock::new(GatewayInner {
                config,
                vault,
                active_pool,
                fullscreen: false,
                sso_in_progress: false,
                sso_attempt_id: 0,
                sso_completed_seq: 0,
                open_modal_seq: 0,
                version: env!("CARGO_PKG_VERSION").to_string(),
                update_channel_seq: 0,
                update_phase: DesktopUpdatePhase::Idle,
                update_candidate: None,
                update_last_checked_epoch_ms: None,
                update_error: None,
            })),
            epoch_tx,
            status_tx,
            updater_endpoint: Arc::new(UpdaterEndpointConfig::production()),
            active_staging_phase: Arc::new(AtomicU8::new(0)),
            update_downloaded_bytes: Arc::new(AtomicU64::new(0)),
            update_total_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn with_updater_endpoint(mut self, endpoint: UpdaterEndpointConfig) -> Self {
        self.updater_endpoint = Arc::new(endpoint);
        self
    }

    pub(crate) fn notify_status_changed(&self) {
        self.status_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub async fn set_app_version(&self, version: String) {
        if !version.trim().is_empty() {
            self.inner.write().await.version = version;
            self.notify_status_changed();
        }
    }

    pub async fn set_shell_hooks(&self, hooks: Arc<dyn DesktopShellHooks>) {
        *self.shell_hooks.write().await = Some(hooks);
    }

    pub fn port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire)
    }

    pub fn minimize_to_tray_atomic(&self) -> bool {
        self.minimize_to_tray_flag.load(Ordering::Acquire)
    }

    pub fn always_on_top_atomic(&self) -> bool {
        self.always_on_top_flag.load(Ordering::Acquire)
    }

    pub fn mint_bootstrap_url(&self) -> String {
        let nonce = random_hex_256();
        let now = Instant::now();
        if let Ok(mut guard) = self.bootstrap_nonces.lock() {
            guard.retain(|_, ts| now.duration_since(*ts) <= BOOTSTRAP_NONCE_TTL);
            if guard.len() >= BOOTSTRAP_NONCE_CAP
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
            guard.insert(nonce.clone(), now);
        }
        format!(
            "http://127.0.0.1:{}/__desktop/bootstrap?nonce={nonce}",
            self.port()
        )
    }

    /// Validates candidate SSO cookies against `<expected_server_url>/api/auth/providers` using
    /// the profile's TLS verifier and commits them only if `authenticated == true` and the profile
    /// still matches `(profile_id, expected_server_url)`.
    pub async fn verify_and_import_sso_cookies(
        &self,
        profile_id: &str,
        expected_server_url: &str,
        attempt_id: u64,
        cookies: Vec<(String, String)>,
    ) -> anyhow::Result<bool> {
        if cookies.is_empty() {
            return Ok(false);
        }
        let trusted_tls = {
            let guard = self.inner.read().await;
            if guard.sso_attempt_id != attempt_id {
                return Ok(false);
            }
            let Some(prof) = guard
                .config
                .profiles
                .iter()
                .find(|p| p.id == profile_id && p.url == expected_server_url)
            else {
                return Ok(false);
            };
            prof.trusted_tls_sha256.clone()
        };

        let cookie_hdr = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let tls_cfg = build_tls_client_config(self.roots.clone(), trusted_tls)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(tls_cfg)
            .build()?;
        let resp = client
            .get(format!("{expected_server_url}/api/auth/providers"))
            .header(header::COOKIE.as_str(), cookie_hdr.as_bytes())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(false);
        }
        let body: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
        let auth_enabled = body
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let authenticated = body
            .get("authenticated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if auth_enabled && !authenticated {
            return Ok(false);
        }

        let mut guard = self.inner.write().await;
        if guard.sso_attempt_id != attempt_id {
            return Ok(false);
        }
        let still_matches = guard
            .config
            .profiles
            .iter()
            .any(|p| p.id == profile_id && p.url == expected_server_url);
        if !still_matches {
            guard.sso_in_progress = false;
            return Ok(false);
        }
        guard.vault.set_api_token(profile_id, None);
        for (name, val) in cookies {
            guard.vault.set_cookie_pair(profile_id, &name, &val);
        }
        guard.sso_in_progress = false;
        guard.sso_completed_seq = guard.sso_completed_seq.wrapping_add(1);
        guard.vault.save_atomic(&self.vault_path)?;
        drop(guard);
        self.notify_status_changed();
        Ok(true)
    }

    pub async fn clear_sso_in_progress(&self, attempt_id: u64) {
        let mut guard = self.inner.write().await;
        if guard.sso_attempt_id == attempt_id {
            guard.sso_in_progress = false;
            drop(guard);
            self.notify_status_changed();
        }
    }

    pub async fn set_fullscreen_state(&self, fullscreen: bool) {
        self.inner.write().await.fullscreen = fullscreen;
        self.notify_status_changed();
    }

    pub async fn request_open_desktop_modal_and_check_updates(&self) {
        {
            let mut guard = self.inner.write().await;
            guard.open_modal_seq = guard.open_modal_seq.wrapping_add(1);
        }
        self.notify_status_changed();
        let _ = self.trigger_update_check(None).await;
    }

    pub async fn run_background_update_checker(self) {
        self.run_background_update_checker_with_initial_delay(Duration::from_secs(4))
            .await;
    }

    pub(crate) async fn run_background_update_checker_with_initial_delay(
        self,
        initial_delay: Duration,
    ) {
        tokio::time::sleep(initial_delay).await;
        let _ = self.trigger_update_check(None).await;
        let mut interval = tokio::time::interval(BACKGROUND_UPDATE_CHECK_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            let idle_enough = {
                let guard = self.inner.read().await;
                matches!(
                    guard.update_phase,
                    DesktopUpdatePhase::Idle
                        | DesktopUpdatePhase::UpToDate
                        | DesktopUpdatePhase::Available
                        | DesktopUpdatePhase::Error
                )
            };
            if idle_enough {
                let _ = self.trigger_update_check(None).await;
            }
        }
    }

    /// Spawns the periodic GitHub Releases update checker safely from either an active Tokio
    /// runtime context or a synchronous OS/Win32 main thread (such as Tauri's `Builder::setup`).
    pub fn spawn_background_update_checker(&self) {
        let task = self.clone().run_background_update_checker();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(task));
        } else {
            drop(tauri::async_runtime::spawn(task));
        }
    }

    pub async fn trigger_update_check(
        &self,
        include_prereleases_override: Option<bool>,
    ) -> Result<DesktopStatusPayload, DesktopUpdaterError> {
        let (mut current_version, mut include_prereleases, install_mode, mut observed_seq) = {
            let mut guard = self.inner.write().await;
            if self.active_staging_phase.load(Ordering::Acquire) != 0
                || matches!(
                    guard.update_phase,
                    DesktopUpdatePhase::Checking
                        | DesktopUpdatePhase::Downloading
                        | DesktopUpdatePhase::Verifying
                        | DesktopUpdatePhase::Installing
                        | DesktopUpdatePhase::Restarting
                )
            {
                return Err(DesktopUpdaterError::Busy);
            }
            if let Some(explicit) = include_prereleases_override {
                guard.config.update_include_prereleases = Some(explicit);
                guard.update_channel_seq = guard.update_channel_seq.wrapping_add(1);
                let _ = guard.config.save_atomic(&self.config_path);
            }
            let effective_pre = effective_include_prereleases(
                &guard.version,
                guard.config.update_include_prereleases,
            );
            let mode = detect_install_mode(&self.updater_endpoint.executable_path);
            self.update_downloaded_bytes.store(0, Ordering::Release);
            self.update_total_bytes.store(0, Ordering::Release);
            guard.update_phase = DesktopUpdatePhase::Checking;
            guard.update_error = None;
            (
                guard.version.clone(),
                effective_pre,
                mode,
                guard.update_channel_seq,
            )
        };
        self.notify_status_changed();

        for _ in 0..3 {
            let check_res = check_github_releases(
                self.roots.clone(),
                &self.updater_endpoint,
                &current_version,
                include_prereleases,
                install_mode,
            )
            .await;

            let mut guard = self.inner.write().await;
            if guard.update_channel_seq != observed_seq {
                observed_seq = guard.update_channel_seq;
                current_version = guard.version.clone();
                include_prereleases = effective_include_prereleases(
                    &guard.version,
                    guard.config.update_include_prereleases,
                );
                continue;
            }

            guard.update_last_checked_epoch_ms = Some(now_epoch_ms());
            match check_res {
                Ok(Some(candidate)) => {
                    guard.update_candidate = Some(candidate);
                    guard.update_phase = DesktopUpdatePhase::Available;
                    guard.update_error = None;
                }
                Ok(None) => {
                    guard.update_candidate = None;
                    guard.update_phase = DesktopUpdatePhase::UpToDate;
                    guard.update_error = None;
                }
                Err(err) => {
                    guard.update_phase = DesktopUpdatePhase::Error;
                    guard.update_error = Some(err.to_string());
                }
            }
            let snapshot = self.status_snapshot(&guard);
            drop(guard);
            self.notify_status_changed();
            return Ok(snapshot);
        }

        let mut guard = self.inner.write().await;
        guard.update_candidate = None;
        guard.update_phase = DesktopUpdatePhase::Idle;
        let snapshot = self.status_snapshot(&guard);
        drop(guard);
        self.notify_status_changed();
        Ok(snapshot)
    }

    pub(crate) fn status_snapshot(&self, inner: &GatewayInner) -> DesktopStatusPayload {
        let profiles: Vec<DesktopServerProfileView> = inner
            .config
            .profiles
            .iter()
            .map(|p| DesktopServerProfileView {
                id: p.id.clone(),
                name: p.name.clone(),
                url: p.url.clone(),
                trusted_tls_sha256: p.trusted_tls_sha256.clone(),
                has_api_token: inner.vault.has_api_token(&p.id),
                has_session_cookies: inner.vault.has_session_cookies(&p.id),
            })
            .collect();
        let active_profile = inner
            .config
            .active_profile_id
            .as_ref()
            .and_then(|id| profiles.iter().find(|p| &p.id == id).cloned());
        let install_mode = detect_install_mode(&self.updater_endpoint.executable_path);
        let include_prereleases =
            effective_include_prereleases(&inner.version, inner.config.update_include_prereleases);
        let total_raw = self.update_total_bytes.load(Ordering::Acquire);
        let effective_phase =
            decode_staging_phase(self.active_staging_phase.load(Ordering::Acquire))
                .unwrap_or(inner.update_phase);
        let update = DesktopUpdateSnapshot {
            install_mode,
            current_version: inner.version.clone(),
            include_prereleases,
            phase: effective_phase,
            available: inner.update_candidate.as_ref().map(|c| c.view.clone()),
            downloaded_bytes: self.update_downloaded_bytes.load(Ordering::Acquire),
            total_bytes: (total_raw > 0).then_some(total_raw),
            last_checked_epoch_ms: inner.update_last_checked_epoch_ms,
            error: inner.update_error.clone(),
        };
        DesktopStatusPayload {
            desktop: true,
            version: inner.version.clone(),
            active_profile_id: inner.config.active_profile_id.clone(),
            active_profile,
            profiles,
            minimize_to_tray: inner.config.minimize_to_tray,
            prevent_display_sleep: inner.config.prevent_display_sleep,
            always_on_top: inner.config.always_on_top,
            fullscreen: inner.fullscreen,
            sso_in_progress: inner.sso_in_progress,
            sso_completed_seq: inner.sso_completed_seq,
            open_modal_seq: inner.open_modal_seq,
            update,
        }
    }
}

pub(crate) fn build_active_pool(
    roots: Arc<rustls::RootCertStore>,
    profile: &ServerProfile,
) -> anyhow::Result<ActiveHttpPool> {
    let tls_cfg = build_tls_client_config(roots, profile.trusted_tls_sha256.clone())?;
    let http_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(6))
        .use_preconfigured_tls(tls_cfg.clone())
        .build()?;
    Ok(ActiveHttpPool {
        profile_id: profile.id.clone(),
        server_url: profile.url.clone(),
        http_client,
        tls_config: Arc::new(tls_cfg),
    })
}

pub fn build_gateway_router(state: GatewayState) -> Router {
    Router::new()
        .route("/__desktop/bootstrap", get(handle_bootstrap))
        .route("/__desktop/status", get(handle_desktop_status))
        .route("/__desktop/events", get(handle_desktop_events))
        .route("/__desktop/probe", post(handle_desktop_probe))
        .route("/__desktop/profiles", post(handle_save_profile))
        .route(
            "/__desktop/profiles/{id}/activate",
            post(handle_activate_profile),
        )
        .route("/__desktop/profiles/{id}", delete(handle_delete_profile))
        .route("/__desktop/window", post(handle_window_action))
        .route("/__desktop/auth/sso-start", post(handle_sso_start))
        .route("/__desktop/update/check", post(handle_update_check))
        .route("/__desktop/update/install", post(handle_update_install))
        .route("/ws", get(proxy_ws_handler))
        .route("/live/mse/api/ws", get(proxy_ws_handler))
        .route("/live/webrtc/api/ws", get(proxy_ws_handler))
        .route("/api/{*path}", any(proxy_http_handler))
        .route("/vod/{*path}", any(proxy_http_handler))
        .route("/exports/{*path}", any(proxy_http_handler))
        .route("/clips/{*path}", any(proxy_http_handler))
        .route("/recordings/{*path}", any(proxy_http_handler))
        .route("/share/{*path}", any(proxy_http_handler))
        .route("/healthz", get(proxy_http_handler))
        .route("/readyz", get(proxy_http_handler))
        .route("/version", get(proxy_http_handler))
        .route("/auth", get(proxy_http_handler))
        .route("/logout", post(proxy_http_handler))
        .fallback(get(serve_embedded_spa))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            loopback_security_gate,
        ))
        .with_state(state)
}

pub async fn start_loopback_gateway(state: GatewayState) -> anyhow::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    state.bound_port.store(addr.port(), Ordering::Release);
    let app = build_gateway_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(addr)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn loopback_security_gate(
    State(state): State<GatewayState>,
    jar: CookieJar,
    req: Request<Body>,
    next: Next,
) -> Response {
    let port = state.port();
    let expected_host = format!("127.0.0.1:{port}");
    let host_ok = port > 0
        && req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|h| h.trim() == expected_host);
    if !host_ok {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "message": "Rejected non-loopback Host header" })),
        )
            .into_response();
    }

    if req.uri().path() == "/__desktop/bootstrap" && req.method() == Method::GET {
        return next.run(req).await;
    }

    let cookie_ok = jar.get(GATE_COOKIE_NAME).is_some_and(|c| {
        constant_time_eq(c.value().as_bytes(), state.gate_cookie_value.as_bytes())
    });
    if !cookie_ok {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "message": "Desktop session gate cookie required" })),
        )
            .into_response();
    }

    let is_ws = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
    let is_mutating = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    );

    if is_mutating || is_ws {
        let expected_origin = format!("http://{expected_host}");
        let origin_ok = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|o| o.trim() == expected_origin);
        if !origin_ok {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "message": "Missing or cross-origin Origin header rejected by desktop gate" })),
            )
                .into_response();
        }
        if let Some(raw_sfs) = req.headers().get("sec-fetch-site") {
            let sfs_ok = raw_sfs
                .to_str()
                .ok()
                .is_some_and(|s| s.trim() == "same-origin");
            if !sfs_ok {
                return (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({ "message": "Cross-site fetch rejected by desktop gate" })),
                )
                    .into_response();
            }
        }
    }

    next.run(req).await
}

#[derive(Deserialize)]
struct BootstrapQuery {
    nonce: String,
}

async fn handle_bootstrap(
    State(state): State<GatewayState>,
    jar: CookieJar,
    Query(query): Query<BootstrapQuery>,
) -> Response {
    let now = Instant::now();
    let valid = state.bootstrap_nonces.lock().ok().is_some_and(|mut map| {
        map.retain(|_, ts| now.duration_since(*ts) <= BOOTSTRAP_NONCE_TTL);
        map.remove(query.nonce.trim()).is_some()
    });
    if !valid {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "message": "Invalid or expired bootstrap nonce" })),
        )
            .into_response();
    }
    let mut cookie = AxumCookie::new(GATE_COOKIE_NAME, state.gate_cookie_value);
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Strict);
    (jar.add(cookie), Redirect::to("/")).into_response()
}

async fn handle_desktop_status(State(state): State<GatewayState>) -> Response {
    let guard = state.inner.read().await;
    axum::Json(state.status_snapshot(&guard)).into_response()
}

#[derive(Deserialize)]
struct ProbeBody {
    url: String,
    trusted_tls_sha256: Option<String>,
    api_token: Option<String>,
}

async fn handle_desktop_probe(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<ProbeBody>,
) -> Response {
    let normalized = match normalize_server_url(&body.url) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };
    let pinned = match body
        .trusted_tls_sha256
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(normalize_tls_fingerprint)
        .transpose()
    {
        Ok(fp) => fp,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };

    let Ok(tls_cfg) = build_tls_client_config(state.roots.clone(), pinned.clone()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "message": "Failed to initialize TLS verifier" })),
        )
            .into_response();
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .use_preconfigured_tls(tls_cfg)
        .build()
    else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "message": "Failed to construct HTTP probe client" })),
        )
            .into_response();
    };

    let candidate_token = body
        .api_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target = format!("{normalized}/api/auth/providers");
    let mut req = client.get(&target);
    if let Some(tok) = candidate_token {
        req = req.bearer_auth(tok);
    }

    match req.send().await {
        Ok(resp) if resp.status().is_success() || resp.status() == StatusCode::UNAUTHORIZED => {
            let status_code = resp.status();
            let Ok(payload) = resp.json::<serde_json::Value>().await else {
                return axum::Json(json!({
                    "reachable": false,
                    "normalized_url": normalized,
                    "untrusted_tls": null,
                    "error": "Endpoint did not return a valid NinjaNVR /api/auth/providers JSON response"
                }))
                .into_response();
            };
            let Some(auth_enabled) = payload.get("enabled").and_then(|v| v.as_bool()) else {
                return axum::Json(json!({
                    "reachable": false,
                    "normalized_url": normalized,
                    "untrusted_tls": null,
                    "error": "Endpoint is not a valid NinjaNVR server (/api/auth/providers missing 'enabled')"
                }))
                .into_response();
            };
            let authenticated = payload
                .get("authenticated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let oidc_enabled = payload
                .get("oidc")
                .and_then(|o| o.get("enabled"))
                .and_then(|v| v.as_bool());
            if candidate_token.is_some()
                && (status_code == StatusCode::UNAUTHORIZED || (auth_enabled && !authenticated))
            {
                return axum::Json(json!({
                    "reachable": false,
                    "normalized_url": normalized,
                    "untrusted_tls": null,
                    "error": "API token was rejected by the NinjaNVR server (401 Unauthorized)"
                }))
                .into_response();
            }
            axum::Json(json!({
                "reachable": true,
                "normalized_url": normalized,
                "auth_enabled": auth_enabled,
                "oidc_enabled": oidc_enabled,
                "untrusted_tls": null,
                "error": null
            }))
            .into_response()
        }
        Ok(resp) => axum::Json(json!({
            "reachable": false,
            "normalized_url": normalized,
            "untrusted_tls": null,
            "error": format!("Unexpected HTTP {} from /api/auth/providers", resp.status())
        }))
        .into_response(),
        Err(err) => {
            if normalized.starts_with("https://")
                && let Some((fp, subject)) = inspect_untrusted_peer_leaf_if_cert_rejected(
                    state.roots.clone(),
                    &normalized,
                    pinned,
                )
                .await
            {
                return axum::Json(json!({
                    "reachable": false,
                    "normalized_url": normalized,
                    "untrusted_tls": {
                        "sha256_fingerprint": fp,
                        "subject": subject
                    },
                    "error": err.to_string()
                }))
                .into_response();
            }
            axum::Json(json!({
                "reachable": false,
                "normalized_url": normalized,
                "untrusted_tls": null,
                "error": err.to_string()
            }))
            .into_response()
        }
    }
}

#[derive(Deserialize)]
struct SaveProfileBody {
    id: Option<String>,
    name: String,
    url: String,
    api_token: Option<String>,
    #[serde(default)]
    clear_api_token: bool,
    trusted_tls_sha256: Option<String>,
    #[serde(default = "default_activate")]
    activate: bool,
}

const fn default_activate() -> bool {
    true
}

fn generate_profile_id() -> String {
    let suffix: u32 = rand::random();
    format!("srv_{suffix:08x}")
}

async fn handle_save_profile(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<SaveProfileBody>,
) -> Response {
    let normalized_url = match normalize_server_url(&body.url) {
        Ok(u) => u,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };
    let profile_id = match body
        .id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(validate_profile_id)
    {
        Some(Ok(id)) => id,
        Some(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
        None => generate_profile_id(),
    };
    let trusted_tls = match body
        .trusted_tls_sha256
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(normalize_tls_fingerprint)
        .transpose()
    {
        Ok(fp) => fp,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };

    let display_name = if body.name.trim().is_empty() {
        normalized_url.clone()
    } else {
        body.name.trim().to_string()
    };
    let profile = ServerProfile {
        id: profile_id.clone(),
        name: display_name,
        url: normalized_url,
        trusted_tls_sha256: trusted_tls,
    };

    let hooks_opt = state.shell_hooks.read().await.clone();
    let mut guard = state.inner.write().await;
    let prev_active_id = guard.config.active_profile_id.clone();
    let url_changed = guard
        .config
        .profiles
        .iter()
        .find(|p| p.id == profile_id)
        .is_some_and(|prev| prev.url != profile.url);
    if url_changed {
        guard.vault.clear_cookies(&profile_id);
        guard.vault.set_api_token(&profile_id, None);
    }
    if body.clear_api_token {
        guard.vault.set_api_token(&profile_id, None);
    } else if let Some(tok) = body.api_token
        && !tok.trim().is_empty()
    {
        guard.vault.clear_cookies(&profile_id);
        guard.vault.set_api_token(&profile_id, Some(tok));
    }

    guard.config.upsert_profile(profile, body.activate);
    let active_touched = prev_active_id != guard.config.active_profile_id
        || guard.config.active_profile_id.as_deref() == Some(profile_id.as_str());
    if active_touched {
        guard.sso_in_progress = false;
        guard.sso_attempt_id = guard.sso_attempt_id.wrapping_add(1);
        if let Some(active) = guard.config.active_profile().cloned() {
            match build_active_pool(state.roots.clone(), &active) {
                Ok(pool) => {
                    guard.active_pool = Some(pool);
                    state.epoch_tx.send_modify(|e| *e = e.wrapping_add(1));
                }
                Err(err) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({ "message": err.to_string() })),
                    )
                        .into_response();
                }
            }
        }
    }
    if let Err(err) = guard.config.save_atomic(&state.config_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "message": err.to_string() })),
        )
            .into_response();
    }
    if let Err(err) = guard.vault.save_atomic(&state.vault_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "message": err.to_string() })),
        )
            .into_response();
    }
    let snapshot = state.status_snapshot(&guard);
    drop(guard);
    state.notify_status_changed();
    if active_touched && let Some(h) = hooks_opt {
        let _ = tokio::task::spawn_blocking(move || h.cancel_sso_popup()).await;
    }
    axum::Json(snapshot).into_response()
}

async fn handle_activate_profile(
    State(state): State<GatewayState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let hooks_opt = state.shell_hooks.read().await.clone();
    let mut guard = state.inner.write().await;
    let Some(target) = guard.config.profiles.iter().find(|p| p.id == id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "message": "Server profile not found" })),
        )
            .into_response();
    };
    let pool = match build_active_pool(state.roots.clone(), &target) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({ "message": err.to_string() })),
            )
                .into_response();
        }
    };
    guard.config.active_profile_id = Some(target.id);
    guard.active_pool = Some(pool);
    guard.sso_in_progress = false;
    guard.sso_attempt_id = guard.sso_attempt_id.wrapping_add(1);
    state.epoch_tx.send_modify(|e| *e = e.wrapping_add(1));
    let _ = guard.config.save_atomic(&state.config_path);
    let snapshot = state.status_snapshot(&guard);
    drop(guard);
    state.notify_status_changed();
    if let Some(h) = hooks_opt {
        let _ = tokio::task::spawn_blocking(move || h.cancel_sso_popup()).await;
    }
    axum::Json(snapshot).into_response()
}

async fn handle_delete_profile(
    State(state): State<GatewayState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let hooks_opt = state.shell_hooks.read().await.clone();
    let mut guard = state.inner.write().await;
    let was_active = guard.config.active_profile_id.as_deref() == Some(id.as_str());
    if !guard.config.remove_profile(&id) {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(json!({ "message": "Server profile not found" })),
        )
            .into_response();
    }
    guard.vault.remove_profile(&id);
    if was_active {
        guard.sso_in_progress = false;
        guard.sso_attempt_id = guard.sso_attempt_id.wrapping_add(1);
        guard.active_pool = guard
            .config
            .active_profile()
            .and_then(|active| build_active_pool(state.roots.clone(), active).ok());
        state.epoch_tx.send_modify(|e| *e = e.wrapping_add(1));
    }
    let _ = guard.config.save_atomic(&state.config_path);
    let _ = guard.vault.save_atomic(&state.vault_path);
    let snapshot = state.status_snapshot(&guard);
    drop(guard);
    state.notify_status_changed();
    if was_active && let Some(h) = hooks_opt {
        let _ = tokio::task::spawn_blocking(move || h.cancel_sso_popup()).await;
    }
    axum::Json(snapshot).into_response()
}

async fn handle_window_action(
    State(state): State<GatewayState>,
    axum::Json(action): axum::Json<DesktopWindowAction>,
) -> Response {
    let hooks = state.shell_hooks.read().await.clone();
    let mut fullscreen_override = None;
    if let Some(h) = hooks {
        let act_clone = action.clone();
        let join_res = tokio::task::spawn_blocking(move || h.apply_window_action(&act_clone)).await;
        match join_res {
            Ok(Ok(fs_opt)) => fullscreen_override = fs_opt,
            Ok(Err(err)) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({ "message": err.to_string() })),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({ "message": err.to_string() })),
                )
                    .into_response();
            }
        }
    }

    let mut recheck_channel = false;
    let mut guard = state.inner.write().await;
    match action {
        DesktopWindowAction::ToggleFullscreen => {
            guard.fullscreen = fullscreen_override.unwrap_or(!guard.fullscreen);
        }
        DesktopWindowAction::SetAlwaysOnTop { enabled } => {
            guard.config.always_on_top = enabled;
            state.always_on_top_flag.store(enabled, Ordering::Release);
            let _ = guard.config.save_atomic(&state.config_path);
        }
        DesktopWindowAction::SetPreventDisplaySleep { enabled } => {
            guard.config.prevent_display_sleep = enabled;
            set_display_awake_inhibitor(enabled);
            let _ = guard.config.save_atomic(&state.config_path);
        }
        DesktopWindowAction::SetMinimizeToTray { enabled } => {
            guard.config.minimize_to_tray = enabled;
            state
                .minimize_to_tray_flag
                .store(enabled, Ordering::Release);
            let _ = guard.config.save_atomic(&state.config_path);
        }
        DesktopWindowAction::SetUpdateIncludePrereleases { enabled } => {
            guard.config.update_include_prereleases = Some(enabled);
            guard.update_channel_seq = guard.update_channel_seq.wrapping_add(1);
            if !enabled
                && guard
                    .update_candidate
                    .as_ref()
                    .is_some_and(|c| c.view.prerelease)
            {
                guard.update_candidate = None;
                if guard.update_phase == DesktopUpdatePhase::Available {
                    guard.update_phase = DesktopUpdatePhase::Idle;
                }
            }
            let _ = guard.config.save_atomic(&state.config_path);
            recheck_channel = true;
        }
        DesktopWindowAction::SpawnWallWindow => {}
    }
    let snapshot = state.status_snapshot(&guard);
    drop(guard);
    state.notify_status_changed();
    if recheck_channel {
        let bg = state.clone();
        tokio::spawn(async move {
            let _ = bg.trigger_update_check(None).await;
        });
    }
    axum::Json(snapshot).into_response()
}

async fn trigger_sso_popup_inner(state: &GatewayState) -> Result<(), (StatusCode, String)> {
    let hooks = state.shell_hooks.read().await.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Desktop window manager not attached".to_string(),
        )
    })?;
    let (profile_id, server_url, attempt_id) = {
        let mut guard = state.inner.write().await;
        let Some(active) = guard.config.active_profile().cloned() else {
            return Err((
                StatusCode::BAD_REQUEST,
                "No active server profile configured".to_string(),
            ));
        };
        guard.sso_attempt_id = guard.sso_attempt_id.wrapping_add(1);
        guard.sso_in_progress = true;
        (active.id, active.url, guard.sso_attempt_id)
    };
    let spawn_res = tokio::task::spawn_blocking(move || {
        hooks.start_sso_popup(profile_id, server_url, attempt_id)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    .and_then(|r| r.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())));

    if let Err(err) = spawn_res {
        state.clear_sso_in_progress(attempt_id).await;
        return Err(err);
    }
    Ok(())
}

async fn handle_sso_start(State(state): State<GatewayState>) -> Response {
    state.notify_status_changed();
    match trigger_sso_popup_inner(&state).await {
        Ok(()) => {
            state.notify_status_changed();
            axum::Json(json!({ "started": true })).into_response()
        }
        Err((code, msg)) => (code, axum::Json(json!({ "message": msg }))).into_response(),
    }
}

async fn handle_desktop_events(
    State(state): State<GatewayState>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = state.status_tx.subscribe();
    let stream =
        futures_util::stream::unfold((state, rx, true), |(st, mut rx, first)| async move {
            if !first && rx.changed().await.is_err() {
                return None;
            }
            let payload = {
                let guard = st.inner.read().await;
                st.status_snapshot(&guard)
            };
            let json_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
            let evt = SseEvent::default().event("status").data(json_str);
            Some((Ok(evt), (st, rx, false)))
        });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("keep-alive"),
    )
}

#[derive(Debug, Default, Deserialize)]
struct UpdateCheckBody {
    #[serde(default)]
    include_prereleases: Option<bool>,
}

async fn handle_update_check(
    State(state): State<GatewayState>,
    body: Option<axum::Json<UpdateCheckBody>>,
) -> Response {
    let include_override = body.and_then(|b| b.0.include_prereleases);
    match state.trigger_update_check(include_override).await {
        Ok(snapshot) => axum::Json(snapshot).into_response(),
        Err(DesktopUpdaterError::Busy) => (
            StatusCode::CONFLICT,
            axum::Json(json!({ "message": DesktopUpdaterError::Busy.to_string() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({ "message": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_update_install(State(state): State<GatewayState>) -> Response {
    let needs_initial_check = {
        let guard = state.inner.read().await;
        if matches!(
            guard.update_phase,
            DesktopUpdatePhase::Checking
                | DesktopUpdatePhase::Downloading
                | DesktopUpdatePhase::Verifying
                | DesktopUpdatePhase::Installing
                | DesktopUpdatePhase::Restarting
        ) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({ "message": DesktopUpdaterError::Busy.to_string() })),
            )
                .into_response();
        }
        guard.update_candidate.is_none()
    };

    if needs_initial_check && let Err(err) = state.trigger_update_check(None).await {
        let code = match err {
            DesktopUpdaterError::Busy => StatusCode::CONFLICT,
            _ => StatusCode::BAD_GATEWAY,
        };
        return (code, axum::Json(json!({ "message": err.to_string() }))).into_response();
    }

    let (candidate, current_version, install_mode) = {
        let mut guard = state.inner.write().await;
        if matches!(
            guard.update_phase,
            DesktopUpdatePhase::Checking
                | DesktopUpdatePhase::Downloading
                | DesktopUpdatePhase::Verifying
                | DesktopUpdatePhase::Installing
                | DesktopUpdatePhase::Restarting
        ) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({ "message": DesktopUpdaterError::Busy.to_string() })),
            )
                .into_response();
        }
        let Some(cand) = guard.update_candidate.clone() else {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(
                    json!({ "message": DesktopUpdaterError::NoUpdateAvailable.to_string() }),
                ),
            )
                .into_response();
        };
        state.update_downloaded_bytes.store(0, Ordering::Release);
        state
            .update_total_bytes
            .store(cand.view.asset_size_bytes, Ordering::Release);
        state.active_staging_phase.store(
            encode_staging_phase(DesktopUpdatePhase::Downloading),
            Ordering::Release,
        );
        guard.update_phase = DesktopUpdatePhase::Downloading;
        guard.update_error = None;
        let mode = detect_install_mode(&state.updater_endpoint.executable_path);
        (cand, guard.version.clone(), mode)
    };
    state.notify_status_changed();

    let state_for_progress = state.clone();
    let stage_res = download_and_stage_update(
        state.roots.clone(),
        &state.updater_endpoint,
        &current_version,
        install_mode,
        &candidate,
        move |phase, downloaded, total| {
            state_for_progress
                .update_downloaded_bytes
                .store(downloaded, Ordering::Release);
            state_for_progress
                .update_total_bytes
                .store(total.unwrap_or(0), Ordering::Release);
            state_for_progress
                .active_staging_phase
                .store(encode_staging_phase(phase), Ordering::Release);
            state_for_progress.notify_status_changed();
        },
    )
    .await;

    let relaunch_plan = match stage_res {
        Ok(plan) => plan,
        Err(err) => {
            let status_code = match &err {
                DesktopUpdaterError::Network(_) => StatusCode::BAD_GATEWAY,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            let msg = err.to_string();
            let mut guard = state.inner.write().await;
            state.active_staging_phase.store(0, Ordering::Release);
            guard.update_phase = DesktopUpdatePhase::Error;
            guard.update_error = Some(msg.clone());
            drop(guard);
            state.notify_status_changed();
            return (status_code, axum::Json(json!({ "message": msg }))).into_response();
        }
    };

    let Some(hooks) = state.shell_hooks.read().await.clone() else {
        let msg = "Desktop shell window manager not attached".to_string();
        let mut guard = state.inner.write().await;
        state.active_staging_phase.store(0, Ordering::Release);
        guard.update_phase = DesktopUpdatePhase::Error;
        guard.update_error = Some(msg.clone());
        drop(guard);
        state.notify_status_changed();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "message": msg })),
        )
            .into_response();
    };

    let snapshot = {
        let mut guard = state.inner.write().await;
        state.active_staging_phase.store(0, Ordering::Release);
        guard.update_phase = DesktopUpdatePhase::Restarting;
        guard.update_error = None;
        state.status_snapshot(&guard)
    };
    state.notify_status_changed();

    let state_relaunch = state;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let res =
            tokio::task::spawn_blocking(move || hooks.relaunch_for_update(relaunch_plan)).await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let mut g = state_relaunch.inner.write().await;
                g.update_phase = DesktopUpdatePhase::Error;
                g.update_error = Some(format!("Failed to relaunch updated application: {err}"));
                drop(g);
                state_relaunch.notify_status_changed();
            }
            Err(err) => {
                let mut g = state_relaunch.inner.write().await;
                g.update_phase = DesktopUpdatePhase::Error;
                g.update_error = Some(format!("Relaunch task failed: {err}"));
                drop(g);
                state_relaunch.notify_status_changed();
            }
        }
    });

    axum::Json(snapshot).into_response()
}

async fn serve_embedded_spa(State(state): State<GatewayState>, req: Request<Body>) -> Response {
    let raw_path = req.uri().path();
    let lookup_path = if raw_path == "/" {
        "index.html"
    } else {
        raw_path
    };
    if let Some(asset) = state.assets.get_asset(lookup_path) {
        return build_asset_response(asset);
    }
    if !raw_path.starts_with("/assets/")
        && let Some(index) = state.assets.get_asset("index.html")
    {
        return build_asset_response(index);
    }
    (StatusCode::NOT_FOUND, "Asset not found").into_response()
}

fn build_asset_response(asset: EmbeddedAsset) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(ct) = HeaderValue::from_str(&asset.mime_type) {
        headers.insert(header::CONTENT_TYPE, ct);
    }
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SPA_CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    (StatusCode::OK, headers, asset.bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    struct MockUpdateShellHooks {
        captured_plan: Arc<Mutex<Option<UpdateRelaunchPlan>>>,
    }

    impl DesktopShellHooks for MockUpdateShellHooks {
        fn apply_window_action(
            &self,
            _action: &DesktopWindowAction,
        ) -> anyhow::Result<Option<bool>> {
            Ok(None)
        }

        fn start_sso_popup(
            &self,
            _profile_id: String,
            _server_url: String,
            _attempt_id: u64,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn cancel_sso_popup(&self) {}

        fn relaunch_for_update(&self, plan: UpdateRelaunchPlan) -> anyhow::Result<()> {
            *self.captured_plan.lock().unwrap() = Some(plan);
            Ok(())
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut s = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    async fn spawn_mock_github_server(
        portable_bytes: Vec<u8>,
        setup_bytes: Vec<u8>,
        tamper_checksum: bool,
    ) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let portable_hash = if tamper_checksum {
            "0000000000000000000000000000000000000000000000000000000000000000".to_string()
        } else {
            sha256_hex(&portable_bytes)
        };
        let setup_hash = sha256_hex(&setup_bytes);
        let sums_body = format!(
            "{portable_hash}  NinjaNVR-Console-0.2.0-rc.1-windows-x64-portable.exe\n\
             {setup_hash}  NinjaNVR-Console-0.2.0-rc.1-windows-x64-setup.exe\n"
        );
        let portable_len = portable_bytes.len() as u64;
        let setup_len = setup_bytes.len() as u64;
        let sums_len = sums_body.len() as u64;

        let app = Router::new()
            .route(
                "/releases",
                get(move || {
                    let b = base.clone();
                    async move {
                        axum::Json(json!([{
                            "tag_name": "desktop-v0.2.0-rc.1",
                            "draft": false,
                            "prerelease": true,
                            "published_at": "2026-12-08T21:00:00Z",
                            "html_url": "https://github.com/JustShinobi/NinjaNVR/releases/tag/desktop-v0.2.0-rc.1",
                            "body": "### Features\n- Self-update pipeline",
                            "assets": [
                                {
                                    "name": "NinjaNVR-Console-0.2.0-rc.1-windows-x64-portable.exe",
                                    "browser_download_url": format!("{b}/dl/portable.exe"),
                                    "size": portable_len
                                },
                                {
                                    "name": "NinjaNVR-Console-0.2.0-rc.1-windows-x64-setup.exe",
                                    "browser_download_url": format!("{b}/dl/setup.exe"),
                                    "size": setup_len
                                },
                                {
                                    "name": "NinjaNVR-Console-0.2.0-rc.1-windows-x64-SHA256SUMS.txt",
                                    "browser_download_url": format!("{b}/dl/SHA256SUMS.txt"),
                                    "size": sums_len
                                }
                            ]
                        }]))
                    }
                }),
            )
            .route(
                "/dl/portable.exe",
                get(move || {
                    let bytes = portable_bytes.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/dl/setup.exe",
                get(move || {
                    let bytes = setup_bytes.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/dl/SHA256SUMS.txt",
                get(move || {
                    let body = sums_body.clone();
                    async move { body }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    async fn setup_test_gateway(
        tmp_dir: &std::path::Path,
        gh_addr: SocketAddr,
        create_uninstaller: bool,
    ) -> (
        GatewayState,
        String,
        String,
        Arc<Mutex<Option<UpdateRelaunchPlan>>>,
    ) {
        std::fs::create_dir_all(tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("index.html"), b"<html></html>").unwrap();
        let exe_path = tmp_dir.join("ninjanvr-console.exe");
        std::fs::write(&exe_path, b"MZ-original-2.3.0-rc.23").unwrap();
        if create_uninstaller {
            std::fs::write(tmp_dir.join("uninstall.exe"), b"MZ-uninst").unwrap();
        }

        let state = GatewayState::new(
            tmp_dir.join("desktop.json"),
            tmp_dir.join("vault.bin"),
            Arc::new(DiskAssetProvider::new(tmp_dir.to_path_buf())),
        )
        .unwrap()
        .with_updater_endpoint(UpdaterEndpointConfig {
            releases_api_url: format!("http://{gh_addr}/releases"),
            executable_path: exe_path,
            temp_dir: tmp_dir.join("upd-temp"),
            allow_loopback_http: true,
            require_pe_mz_header: true,
        });
        state.set_app_version("0.1.0-rc.1".to_string()).await;

        let captured = Arc::new(Mutex::new(None));
        state
            .set_shell_hooks(Arc::new(MockUpdateShellHooks {
                captured_plan: captured.clone(),
            }))
            .await;

        let gw_addr = start_loopback_gateway(state.clone()).await.unwrap();
        let gw_base = format!("http://{gw_addr}");
        let no_redir = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let boot = no_redir
            .get(state.mint_bootstrap_url())
            .send()
            .await
            .unwrap();
        let cookie_pair = boot
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        (state, gw_base, cookie_pair, captured)
    }

    #[tokio::test]
    async fn portable_self_update_checks_verifies_sha256_swaps_binary_and_relaunches() {
        let gh_addr = spawn_mock_github_server(
            b"MZ-updated-portable-2.3.0-rc.24".to_vec(),
            b"MZ-updated-setup-2.3.0-rc.24".to_vec(),
            false,
        )
        .await;
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr-gw-upd-ok-{nonce:016x}"));
        let (_state, gw_base, gate_cookie, captured) =
            setup_test_gateway(&tmp_dir, gh_addr, false).await;

        let client = reqwest::Client::new();
        let check_resp = client
            .post(format!("{gw_base}/__desktop/update/check"))
            .header(header::COOKIE, &gate_cookie)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(check_resp.status(), StatusCode::OK);
        let check_json: serde_json::Value = check_resp.json().await.unwrap();
        assert_eq!(check_json["update"]["phase"], "available");
        assert_eq!(check_json["update"]["install_mode"], "portable");
        assert_eq!(check_json["update"]["available"]["version"], "0.2.0-rc.1");

        let install_resp = client
            .post(format!("{gw_base}/__desktop/update/install"))
            .header(header::COOKIE, &gate_cookie)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(install_resp.status(), StatusCode::OK);
        let install_json: serde_json::Value = install_resp.json().await.unwrap();
        assert_eq!(install_json["update"]["phase"], "restarting");
        assert_eq!(
            std::fs::read(tmp_dir.join("ninjanvr-console.exe")).unwrap(),
            b"MZ-updated-portable-2.3.0-rc.24"
        );
        assert_eq!(
            std::fs::read(tmp_dir.join("ninjanvr-console.exe.old")).unwrap(),
            b"MZ-original-2.3.0-rc.23"
        );

        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            *captured.lock().unwrap(),
            Some(UpdateRelaunchPlan::PortableReplaced {
                executable_path: tmp_dir.join("ninjanvr-console.exe")
            })
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn tampered_binary_is_rejected_and_preserves_existing_executable() {
        let gh_addr =
            spawn_mock_github_server(b"MZ-tampered-payload".to_vec(), b"MZ-setup".to_vec(), true)
                .await;
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr-gw-upd-bad-{nonce:016x}"));
        let (_state, gw_base, gate_cookie, captured) =
            setup_test_gateway(&tmp_dir, gh_addr, false).await;

        let client = reqwest::Client::new();
        let install_resp = client
            .post(format!("{gw_base}/__desktop/update/install"))
            .header(header::COOKIE, &gate_cookie)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(install_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            std::fs::read(tmp_dir.join("ninjanvr-console.exe")).unwrap(),
            b"MZ-original-2.3.0-rc.23"
        );
        assert!(captured.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn nsis_install_mode_stages_verified_setup_and_requests_silent_upgrade() {
        let gh_addr = spawn_mock_github_server(
            b"MZ-portable".to_vec(),
            b"MZ-verified-nsis-setup-2.3.0-rc.24".to_vec(),
            false,
        )
        .await;
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr-gw-upd-nsis-{nonce:016x}"));
        let (_state, gw_base, gate_cookie, captured) =
            setup_test_gateway(&tmp_dir, gh_addr, true).await;

        let client = reqwest::Client::new();
        let install_resp = client
            .post(format!("{gw_base}/__desktop/update/install"))
            .header(header::COOKIE, &gate_cookie)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(install_resp.status(), StatusCode::OK);
        let expected_installer = tmp_dir
            .join("upd-temp")
            .join("NinjaNVR-Console-0.2.0-rc.1-windows-x64-setup.exe");
        assert_eq!(
            std::fs::read(&expected_installer).unwrap(),
            b"MZ-verified-nsis-setup-2.3.0-rc.24"
        );

        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            *captured.lock().unwrap(),
            Some(UpdateRelaunchPlan::NsisSilentUpgrade {
                installer_path: expected_installer
            })
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn mid_flight_disable_prereleases_rechecks_and_discards_rc_candidate() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = listener.local_addr().unwrap();
        let base = format!("http://{gh_addr}");
        let slow_gh = Router::new().route(
            "/releases",
            get(move || {
                let b = base.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                    axum::Json(json!([{
                        "tag_name": "desktop-v0.2.0-rc.1",
                        "draft": false,
                        "prerelease": true,
                        "assets": [
                            {
                                "name": "NinjaNVR-Console-0.2.0-rc.1-windows-x64-portable.exe",
                                "browser_download_url": format!("{b}/dl/p.exe"),
                                "size": 1024
                            },
                            {
                                "name": "NinjaNVR-Console-0.2.0-rc.1-windows-x64-SHA256SUMS.txt",
                                "browser_download_url": format!("{b}/dl/sums.txt"),
                                "size": 128
                            }
                        ]
                    }]))
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, slow_gh).await;
        });

        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr-gw-toctou-{nonce:016x}"));
        let (state, gw_base, gate_cookie, _captured) =
            setup_test_gateway(&tmp_dir, gh_addr, false).await;

        let check_task = {
            let st = state.clone();
            tokio::spawn(async move { st.trigger_update_check(None).await.unwrap() })
        };

        // Wait until check is in-flight, then toggle include_prereleases -> false
        tokio::time::sleep(Duration::from_millis(40)).await;
        let client = reqwest::Client::new();
        let toggle_resp = client
            .post(format!("{gw_base}/__desktop/window"))
            .header(header::COOKIE, &gate_cookie)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({
                "action": "set_update_include_prereleases",
                "enabled": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(toggle_resp.status(), StatusCode::OK);

        let final_snapshot = check_task.await.unwrap();
        assert!(!final_snapshot.update.include_prereleases);
        assert!(final_snapshot.update.available.is_none());
        assert_eq!(final_snapshot.update.phase, DesktopUpdatePhase::UpToDate);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn non_tokio_main_thread_startup_and_background_update_checker_do_not_panic() {
        // Simulates the exact Win32 `tauri::Builder::setup` thread environment where NO Tokio
        // runtime context guard is active on the calling OS thread (`Handle::try_current().is_err()`).
        let join = std::thread::Builder::new()
            .name("win32-setup-sim".to_string())
            .spawn(|| {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "test thread must not have an active Tokio runtime guard"
                );

                let nonce: u64 = rand::random();
                let tmp_dir =
                    std::env::temp_dir().join(format!("ninjanvr-non-tokio-boot-{nonce:016x}"));
                std::fs::create_dir_all(&tmp_dir).unwrap();
                std::fs::write(tmp_dir.join("index.html"), b"<html></html>").unwrap();
                let exe_path = tmp_dir.join("ninjanvr-console.exe");
                std::fs::write(&exe_path, b"MZ-portable").unwrap();

                // Pre-populate an active server profile so `GatewayState::new` also exercises
                // `build_active_pool` (`reqwest::Client::builder().build()` + `rustls`) outside Tokio.
                let config_path = tmp_dir.join("desktop-config.json");
                let mut initial_cfg = DesktopConfig::default();
                initial_cfg.upsert_profile(
                    ServerProfile {
                        id: "nvr-main".to_string(),
                        name: "Main NVR".to_string(),
                        url: "https://127.0.0.1:8971".to_string(),
                        trusted_tls_sha256: None,
                    },
                    true,
                );
                initial_cfg.save_atomic(&config_path).unwrap();

                let gh_addr = tauri::async_runtime::block_on(async {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let app = Router::new().route(
                        "/releases",
                        get(|| async { axum::Json(serde_json::json!([])) }),
                    );
                    tokio::spawn(async move {
                        let _ = axum::serve(listener, app).await;
                    });
                    addr
                });

                let state = GatewayState::new(
                    config_path,
                    tmp_dir.join("credentials.vault"),
                    Arc::new(DiskAssetProvider::new(tmp_dir.clone())),
                )
                .unwrap()
                .with_updater_endpoint(UpdaterEndpointConfig {
                    releases_api_url: format!("http://{gh_addr}/releases"),
                    executable_path: exe_path,
                    temp_dir: tmp_dir.join("updates"),
                    allow_loopback_http: true,
                    require_pe_mz_header: true,
                });

                let gw_addr = tauri::async_runtime::block_on(async {
                    state.set_app_version("0.1.1".to_string()).await;
                    start_loopback_gateway(state.clone()).await
                })
                .unwrap();
                assert!(gw_addr.port() > 0);

                // Still outside any Tokio runtime guard on this OS thread: must not panic!
                assert!(tokio::runtime::Handle::try_current().is_err());
                state.spawn_background_update_checker();

                let state_fast = state.clone();
                let checker_handle = tauri::async_runtime::spawn(
                    state_fast.run_background_update_checker_with_initial_delay(
                        Duration::from_millis(15),
                    ),
                );

                // Verify the background checker actually executed on `tauri::async_runtime`.
                let mut checked = false;
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(25));
                    let phase = tauri::async_runtime::block_on(async {
                        state.inner.read().await.update_phase
                    });
                    if phase == DesktopUpdatePhase::UpToDate {
                        checked = true;
                        break;
                    }
                }
                checker_handle.abort();
                let _ = std::fs::remove_dir_all(&tmp_dir);
                assert!(
                    checked,
                    "background update checker should reach UpToDate on tauri::async_runtime"
                );
            })
            .unwrap();

        join.join()
            .expect("startup sequence on non-Tokio main thread panicked");
    }
}
