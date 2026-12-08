#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    if let Err(err) = ninjanvr_desktop::shell::run_desktop_app() {
        tracing::error!("NinjaNVR Console exited with error: {err:#}");
        std::process::exit(1);
    }
}
