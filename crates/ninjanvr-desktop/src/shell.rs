use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_window_state::StateFlags;
use url::Url;

use crate::config::resolve_app_data_dir;
use crate::gateway::{
    DesktopShellHooks, DesktopWindowAction, EmbeddedAsset, EmbeddedAssetProvider, GatewayState,
    start_loopback_gateway,
};
use crate::power::set_display_awake_inhibitor;

/// Chromium / WebView2 launch flags tuned for 24/7 multi-camera video-wall stability while
/// preserving Wry's default Windows WebView2 feature suppressions (`msWebOOUI`, `msPdfOOUI`,
/// `msSmartScreenProtection`).
pub const WEBVIEW2_VIDEO_WALL_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required --disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows --enable-features=PlatformHEVCDecoderSupport";

const DESKTOP_INIT_SCRIPT: &str =
    "if (window.location.hostname === '127.0.0.1') { window.__NINJANVR_DESKTOP__ = true; }";

struct TauriAssetProvider {
    app: AppHandle,
}

impl EmbeddedAssetProvider for TauriAssetProvider {
    fn get_asset(&self, path: &str) -> Option<EmbeddedAsset> {
        let clean = path.trim_start_matches('/');
        if clean != "index.html"
            && path.starts_with("/assets/")
            && !self
                .app
                .asset_resolver()
                .iter()
                .any(|(k, _)| k.trim_start_matches('/') == clean)
        {
            return None;
        }
        let asset = self.app.asset_resolver().get(path.to_string())?;
        Some(EmbeddedAsset {
            bytes: asset.bytes,
            mime_type: asset.mime_type,
        })
    }
}

struct TauriShellHooks {
    app: AppHandle,
    gateway: GatewayState,
    wall_seq: AtomicU32,
}

impl TauriShellHooks {
    fn spawn_console_window(
        &self,
        label: &str,
        title: &str,
        always_on_top: bool,
    ) -> anyhow::Result<()> {
        let bound_port = self.gateway.port();
        let boot_url = Url::parse(&self.gateway.mint_bootstrap_url())?;
        let builder = WebviewWindowBuilder::new(&self.app, label, WebviewUrl::External(boot_url))
            .title(title)
            .inner_size(1600.0, 960.0)
            .min_inner_size(960.0, 620.0)
            .always_on_top(always_on_top)
            .initialization_script(DESKTOP_INIT_SCRIPT)
            .additional_browser_args(WEBVIEW2_VIDEO_WALL_ARGS)
            .on_navigation(move |nav_url| {
                nav_url.scheme() == "http"
                    && nav_url.host_str() == Some("127.0.0.1")
                    && nav_url.port() == Some(bound_port)
            });
        let _win = builder.build()?;
        Ok(())
    }

    fn target_console_window(&self) -> Option<WebviewWindow> {
        let windows = self.app.webview_windows();
        if let Some(focused) = windows
            .iter()
            .filter(|(label, _)| !label.starts_with("sso-auth"))
            .find_map(|(_, w)| w.is_focused().unwrap_or(false).then(|| w.clone()))
        {
            return Some(focused);
        }
        self.app.get_webview_window("main")
    }

    fn destroy_all_sso_windows(&self) {
        for (lbl, win) in self.app.webview_windows() {
            if lbl.starts_with("sso-auth") {
                let _ = win.destroy();
            }
        }
    }
}

impl DesktopShellHooks for TauriShellHooks {
    fn apply_window_action(&self, action: &DesktopWindowAction) -> anyhow::Result<Option<bool>> {
        match action {
            DesktopWindowAction::ToggleFullscreen => {
                if let Some(win) = self.target_console_window() {
                    let next = !win.is_fullscreen().unwrap_or(false);
                    win.set_fullscreen(next)?;
                    return Ok(Some(next));
                }
                Ok(None)
            }
            DesktopWindowAction::SetAlwaysOnTop { enabled } => {
                if let Some(win) = self.target_console_window() {
                    win.set_always_on_top(*enabled)?;
                }
                Ok(None)
            }
            DesktopWindowAction::SpawnWallWindow => {
                let n = self.wall_seq.fetch_add(1, Ordering::Relaxed);
                let label = format!("wall-{n}");
                let title = format!("NinjaNVR Video-Wall #{n}");
                let always_on_top = self.gateway.always_on_top_atomic();
                self.spawn_console_window(&label, &title, always_on_top)?;
                Ok(None)
            }
            DesktopWindowAction::SetPreventDisplaySleep { .. }
            | DesktopWindowAction::SetMinimizeToTray { .. } => Ok(None),
        }
    }

    fn start_sso_popup(
        &self,
        profile_id: String,
        server_url: String,
        attempt_id: u64,
    ) -> anyhow::Result<()> {
        self.destroy_all_sso_windows();
        let nonce: u64 = rand::random();
        let sso_label = format!("sso-auth-{attempt_id}");
        let sso_data_dir =
            std::env::temp_dir().join(format!("ninjanvr-sso-{attempt_id}-{nonce:016x}"));
        let login_url = Url::parse(&format!("{server_url}/api/auth/oidc/login"))?;
        let origin_url = Url::parse(&server_url)?;
        let sso_win =
            WebviewWindowBuilder::new(&self.app, &sso_label, WebviewUrl::External(login_url))
                .title("NinjaNVR — SSO Sign-In")
                .inner_size(540.0, 720.0)
                .resizable(true)
                .center()
                .incognito(true)
                .data_directory(sso_data_dir.clone())
                .build()?;

        let app_handle = self.app.clone();
        let gw = self.gateway.clone();
        tauri::async_runtime::spawn(async move {
            monitor_sso_window(
                app_handle,
                gw,
                sso_win,
                sso_label,
                attempt_id,
                profile_id,
                server_url,
                origin_url,
                sso_data_dir,
            )
            .await;
        });
        Ok(())
    }

    fn cancel_sso_popup(&self) {
        self.destroy_all_sso_windows();
    }
}

fn has_oidc_error_query(url: &Url) -> bool {
    url.query_pairs().any(|(k, _)| {
        matches!(
            k.as_ref(),
            "oidc_error" | "auth_error" | "error" | "error_description"
        )
    })
}

async fn remove_ephemeral_sso_dir_with_retries(dir: PathBuf) {
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            return;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "SSO watcher tracks isolated window, attempt epoch, profile, and temp dir"
)]
async fn monitor_sso_window(
    app: AppHandle,
    gateway: GatewayState,
    sso_win: WebviewWindow,
    sso_label: String,
    attempt_id: u64,
    profile_id: String,
    server_url: String,
    origin_url: Url,
    sso_data_dir: PathBuf,
) {
    for _ in 0..600 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if app.get_webview_window(&sso_label).is_none() {
            break;
        }

        let win_probe = sso_win.clone();
        let origin_probe = origin_url.clone();
        let probe_res = tokio::task::spawn_blocking(move || {
            let current_url = win_probe.url().ok()?;
            let same_host = current_url.scheme() == origin_probe.scheme()
                && current_url.host_str() == origin_probe.host_str()
                && current_url.port_or_known_default() == origin_probe.port_or_known_default();
            if !same_host || current_url.path().starts_with("/api/auth/oidc") {
                return None;
            }
            if has_oidc_error_query(&current_url) {
                let _ = win_probe.destroy();
                return Some(Vec::new());
            }
            let cookies = win_probe.cookies_for_url(origin_probe).ok()?;
            let pairs: Vec<(String, String)> = cookies
                .iter()
                .filter(|c| c.name() != "ninjanvr_oidc_pkce")
                .map(|c| (c.name().to_string(), c.value().to_string()))
                .collect();
            if pairs.is_empty() {
                return None;
            }
            Some(pairs)
        })
        .await
        .ok()
        .flatten();

        let Some(pairs) = probe_res else {
            continue;
        };
        if pairs.is_empty() {
            break;
        }

        if let Ok(true) = gateway
            .verify_and_import_sso_cookies(&profile_id, &server_url, attempt_id, pairs)
            .await
        {
            let win_cleanup = sso_win.clone();
            let origin_cleanup = origin_url.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(cookies) = win_cleanup.cookies_for_url(origin_cleanup) {
                    for c in cookies {
                        let _ = win_cleanup.delete_cookie(c);
                    }
                }
                let _ = win_cleanup.destroy();
            })
            .await;
            remove_ephemeral_sso_dir_with_retries(sso_data_dir).await;
            return;
        }
    }

    gateway.clear_sso_in_progress(attempt_id).await;
    remove_ephemeral_sso_dir_with_retries(sso_data_dir).await;
}

fn setup_system_tray(
    app: &AppHandle,
    hooks: Arc<TauriShellHooks>,
    quitting: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let open_item = MenuItemBuilder::with_id("open", "Open NinjaNVR Console").build(app)?;
    let wall_item = MenuItemBuilder::with_id("new_wall", "New Video-Wall Window").build(app)?;
    let fs_item = MenuItemBuilder::with_id("fullscreen", "Toggle Fullscreen (F11)").build(app)?;
    let quit_item = MenuItemBuilder::with_id("quit", "Quit NinjaNVR Console").build(app)?;

    let menu = MenuBuilder::new(app)
        .items(&[&open_item, &wall_item, &fs_item, &quit_item])
        .build()?;

    let mut tray_builder = TrayIconBuilder::with_id("ninjanvr-tray")
        .tooltip("NinjaNVR Console")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
                && let Some(win) = tray.app_handle().get_webview_window("main")
            {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
            }
        })
        .on_menu_event(move |app_handle, event| match event.id().as_ref() {
            "open" => {
                if let Some(win) = app_handle.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                }
            }
            "new_wall" => {
                let h = hooks.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.apply_window_action(&DesktopWindowAction::SpawnWallWindow);
                    })
                    .await;
                });
            }
            "fullscreen" => {
                let h = hooks.clone();
                let gw = hooks.gateway.clone();
                tauri::async_runtime::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        h.apply_window_action(&DesktopWindowAction::ToggleFullscreen)
                    })
                    .await;
                    if let Ok(Ok(Some(fs))) = res {
                        gw.set_fullscreen_state(fs).await;
                    }
                });
            }
            "quit" => {
                quitting.store(true, Ordering::Release);
                set_display_awake_inhibitor(false);
                app_handle.exit(0);
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        tray_builder = tray_builder.icon(icon);
    }
    let _ = tray_builder.build(app)?;
    Ok(())
}

pub fn run_desktop_app() -> anyhow::Result<()> {
    let quitting = Arc::new(AtomicBool::new(false));
    let quitting_for_win = quitting.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
            }
        }))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_filter(|label| !label.starts_with("sso-auth"))
                .with_state_flags(StateFlags::all() & !StateFlags::VISIBLE)
                .build(),
        )
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let data_dir = resolve_app_data_dir();
            let config_path = data_dir.join("desktop-config.json");
            let vault_path = data_dir.join("credentials.vault");
            let asset_provider = Arc::new(TauriAssetProvider {
                app: app_handle.clone(),
            });

            let gateway = GatewayState::new(config_path, vault_path, asset_provider)?;
            let resolved_ver = app.package_info().version.to_string();
            tauri::async_runtime::block_on(async {
                gateway.set_app_version(resolved_ver).await;
                start_loopback_gateway(gateway.clone()).await
            })?;

            let hooks = Arc::new(TauriShellHooks {
                app: app_handle.clone(),
                gateway: gateway.clone(),
                wall_seq: AtomicU32::new(1),
            });
            tauri::async_runtime::block_on(gateway.set_shell_hooks(hooks.clone()));

            let always_on_top = gateway.always_on_top_atomic();
            hooks.spawn_console_window("main", "NinjaNVR Console", always_on_top)?;
            let _ = setup_system_tray(&app_handle, hooks, quitting);
            app.manage(gateway);
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main"
                && let WindowEvent::CloseRequested { api, .. } = event
                && !quitting_for_win.load(Ordering::Acquire)
                && let Some(gw) = window.try_state::<GatewayState>()
                && gw.minimize_to_tray_atomic()
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}
