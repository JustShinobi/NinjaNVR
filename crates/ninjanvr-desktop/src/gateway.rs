use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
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
    pub version: String,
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
                version: env!("CARGO_PKG_VERSION").to_string(),
            })),
            epoch_tx,
        })
    }

    pub async fn set_app_version(&self, version: String) {
        if !version.trim().is_empty() {
            self.inner.write().await.version = version;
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
        Ok(true)
    }

    pub async fn clear_sso_in_progress(&self, attempt_id: u64) {
        let mut guard = self.inner.write().await;
        if guard.sso_attempt_id == attempt_id {
            guard.sso_in_progress = false;
        }
    }

    pub async fn set_fullscreen_state(&self, fullscreen: bool) {
        self.inner.write().await.fullscreen = fullscreen;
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
        .route("/__desktop/probe", post(handle_desktop_probe))
        .route("/__desktop/profiles", post(handle_save_profile))
        .route(
            "/__desktop/profiles/{id}/activate",
            post(handle_activate_profile),
        )
        .route("/__desktop/profiles/{id}", delete(handle_delete_profile))
        .route("/__desktop/window", post(handle_window_action))
        .route("/__desktop/auth/sso-start", post(handle_sso_start))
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
        DesktopWindowAction::SpawnWallWindow => {}
    }
    axum::Json(state.status_snapshot(&guard)).into_response()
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
    match trigger_sso_popup_inner(&state).await {
        Ok(()) => axum::Json(json!({ "started": true })).into_response(),
        Err((code, msg)) => (code, axum::Json(json!({ "message": msg }))).into_response(),
    }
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
