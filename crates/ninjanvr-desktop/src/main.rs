#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_CRASH_LOG_BYTES: u64 = 512 * 1024;

fn append_diagnostic_log_line(log_path: &Path, level: &str, message: &str) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(log_path)
        .ok()
        .is_some_and(|m| m.len() > MAX_CRASH_LOG_BYTES)
    {
        let rotated = log_path.with_extension("log.1");
        let _ = std::fs::rename(log_path, rotated);
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(log_path) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let sanitized = message.replace(['\r', '\n'], " ");
        let _ = writeln!(file, "[{ts}] [{level}] {sanitized}");
        let _ = file.flush();
    }
}

fn install_crash_log_panic_hook() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let location = panic_info.location().map_or_else(
            || "unknown:0".to_string(),
            |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
        );
        let log_path = ninjanvr_desktop::config::resolve_app_data_dir().join("desktop.log");
        append_diagnostic_log_line(
            &log_path,
            "PANIC",
            &format!("panic at {location}: {payload}"),
        );
        prev_hook(panic_info);
    }));
}

fn main() {
    install_crash_log_panic_hook();
    ninjanvr_desktop::tls_tofu::ensure_rustls_crypto_provider();

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    if let Err(err) = ninjanvr_desktop::shell::run_desktop_app() {
        let formatted = format!("NinjaNVR Console exited with error: {err:#}");
        tracing::error!("{formatted}");
        let log_path = ninjanvr_desktop::config::resolve_app_data_dir().join("desktop.log");
        append_diagnostic_log_line(&log_path, "FATAL", &formatted);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_log_appends_and_rotates_past_size_cap() {
        let nonce: u64 = rand::random();
        let dir = std::env::temp_dir().join(format!("ninjanvr-diag-log-{nonce:016x}"));
        let log_path = dir.join("desktop.log");

        append_diagnostic_log_line(&log_path, "FATAL", "first failure\nline2");
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("[FATAL] first failure line2"));

        // Exceed 512 KiB cap and confirm bounded rotation to `desktop.log.1`.
        std::fs::write(&log_path, vec![b'x'; (MAX_CRASH_LOG_BYTES as usize) + 64]).unwrap();
        append_diagnostic_log_line(&log_path, "PANIC", "post-rotation panic");

        assert!(dir.join("desktop.log.1").is_file());
        let fresh = std::fs::read_to_string(&log_path).unwrap();
        assert!(fresh.contains("[PANIC] post-rotation panic"));
        assert!(fresh.len() < 256);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
