/// Controls the Windows display/system idle sleep inhibitor for 24/7 video-wall operation.
///
/// On Windows, `SetThreadExecutionState(ES_CONTINUOUS | ...)` maintains per-thread execution state
/// in the kernel, so clearing `ES_DISPLAY_REQUIRED` MUST execute on the exact same OS thread that
/// set it. All transitions are serialized onto a single dedicated background OS thread.
pub fn set_display_awake_inhibitor(keep_awake: bool) {
    #[cfg(windows)]
    {
        use std::sync::{OnceLock, mpsc};
        static POWER_TX: OnceLock<mpsc::Sender<bool>> = OnceLock::new();
        let tx = POWER_TX.get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<bool>();
            let _ = std::thread::Builder::new()
                .name("ninjanvr-power-guard".to_string())
                .spawn(move || {
                    use windows_sys::Win32::System::Power::{
                        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
                        SetThreadExecutionState,
                    };
                    while let Ok(active) = receiver.recv() {
                        let flags = if active {
                            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
                        } else {
                            ES_CONTINUOUS
                        };
                        // SAFETY: `SetThreadExecutionState` is a Win32 kernel32 API taking a
                        // bitmask of `EXECUTION_STATE` flags; running all calls on this single
                        // dedicated OS thread preserves Win32 per-thread execution-state affinity.
                        unsafe {
                            let _ = SetThreadExecutionState(flags);
                        }
                    }
                });
            sender
        });
        let _ = tx.send(keep_awake);
    }
    #[cfg(not(windows))]
    {
        let _ = keep_awake;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_awake_inhibitor_toggles_without_panicking() {
        set_display_awake_inhibitor(true);
        set_display_awake_inhibitor(false);
    }
}
