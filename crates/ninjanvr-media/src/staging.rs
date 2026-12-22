//! Per-camera exclusion and bounded recovery for closed FFmpeg segments.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use tracing::warn;

// A lease is exclusive per camera. Blocking work retains its own reference
// because cancelling a Tokio task cannot stop an in-flight spawn_blocking.
pub(super) struct Lease {
    pub pid: Arc<AtomicU32>,
}

struct Camera {
    owner: Weak<Lease>,
    pid: Arc<AtomicU32>,
}

#[derive(Default)]
pub(super) struct Registry(Mutex<HashMap<String, Camera>>);

impl Registry {
    pub fn claim(&self, camera: &str) -> Option<Arc<Lease>> {
        let mut map = self.0.lock().ok()?;
        map.retain(|_, slot| slot.owner.strong_count() > 0 || slot.pid.load(Ordering::SeqCst) != 0);
        if map.contains_key(camera) {
            return None;
        }
        let lease = Arc::new(Lease {
            pid: Arc::new(AtomicU32::new(0)),
        });
        map.insert(
            camera.to_owned(),
            Camera {
                owner: Arc::downgrade(&lease),
                pid: lease.pid.clone(),
            },
        );
        Some(lease)
    }

    /// Apply TTL even to disabled or removed cameras during normal retention.
    pub fn trim_idle(&self, root: &Path) -> io::Result<()> {
        match fs::symlink_metadata(root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::Error::other("unsafe staging root")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(camera) = name.to_str()
                && super::is_safe_identifier(camera)
                && entry.file_type()?.is_dir()
                && let Some(_lease) = self.claim(camera)
                && let Err(err) = collect(&entry.path(), SystemTime::now(), None)
            {
                warn!("Unable to trim idle staging for {camera}: {err}");
            }
        }
        Ok(())
    }
}

impl Lease {
    pub fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _owner = owner;
            work()
        })
    }
}

// The reaper owns the child even if the supervisor is aborted. Dropping
// the sender requests a forced stop. Only a successful wait releases the PID.
pub(super) fn supervise(
    mut child: tokio::process::Child,
    pid: Arc<AtomicU32>,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<io::Result<std::process::ExitStatus>>,
) {
    let (kill, cancelled) = tokio::sync::oneshot::channel();
    let reaper = tokio::spawn(async move {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = cancelled => {
                if let Err(err) = child.start_kill() {
                    warn!("Failed to signal recorder child: {err}");
                }
                child.wait().await
            }
        };
        if status.is_ok() {
            pid.store(0, Ordering::SeqCst);
        }
        status
    });
    (kill, reaper)
}

const MAX_FILES: usize = 64;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(3600);
pub(super) const BATCH: usize = 8;

/// While FFmpeg runs, only touch files through the last CSV-confirmed
/// sequence. The muxer may already have opened one or more newer segments.
pub(super) struct ClosedThrough {
    pub prefix: String,
    pub sequence: u64,
}

impl ClosedThrough {
    fn protects(&self, path: &Path) -> bool {
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(&self.prefix))
            .is_some_and(|seq| !matches!(seq.parse::<u64>(), Ok(n) if n <= self.sequence))
    }
}

/// Inspect metadata once, holding at most MAX_FILES + 1 entries. Always
/// evict oldest first, with a lexical tie break for coarse timestamp clocks.
pub(super) fn collect(
    dir: &Path,
    now: SystemTime,
    live: Option<&ClosedThrough>,
) -> io::Result<Vec<PathBuf>> {
    let parent = dir
        .parent()
        .ok_or_else(|| io::Error::other("missing staging root"))?;
    if !fs::symlink_metadata(parent)?.is_dir() || !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("unsafe camera staging directory"));
    }
    let mut kept = BinaryHeap::new();
    let mut bytes = 0u64;
    let mut cutoff = None;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path
            .extension()
            .is_some_and(|e| e == "mp4" || e == "committed")
            || live.is_some_and(|session| session.protects(&path))
        {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => continue,
            Err(err) => {
                warn!("Skipping inaccessible staging metadata: {err}");
                continue;
            }
        };
        let modified = meta.modified()?;
        let expired = now.duration_since(modified).is_ok_and(|age| age >= TTL);
        if expired
            || cutoff
                .as_ref()
                .is_some_and(|(time, name)| (modified, &path) <= (*time, name))
            || path.extension().is_some_and(|e| e == "committed")
        {
            discard(&path);
            continue;
        }
        bytes = bytes.saturating_add(meta.len());
        kept.push(Reverse((modified, path, meta.len())));
        while kept.len() > MAX_FILES || bytes > MAX_BYTES {
            let Some(Reverse((time, oldest, len))) = kept.pop() else {
                break;
            };
            bytes = bytes.saturating_sub(len);
            discard(&oldest);
            cutoff = Some((time, oldest));
        }
    }
    Ok(kept
        .into_sorted_vec()
        .into_iter()
        .rev()
        .map(|Reverse((_, path, _))| path)
        .collect())
}

fn discard(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        warn!("Failed to evict staged segment {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CameraRecordPolicy, CameraRecorderSpec, NinjaConfig, NinjaDatabase, RecordingEngine,
        SupervisedRecorderHandle, new_activity_ledger, random_suffix,
    };
    use anyhow::Result;
    use tokio::sync::RwLock;

    struct Fixture {
        root: PathBuf,
        dir: PathBuf,
        engine: RecordingEngine,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let root = std::env::temp_dir().join(format!("staging-{}", random_suffix()));
            let dir = root.join("recordings/.staging/cam");
            fs::create_dir_all(&dir)?;
            let cfg = NinjaConfig::from_yaml_str(
                "cameras:\n  cam:\n    enabled: true\n    record: {enabled: true}\n    ffmpeg:\n      inputs:\n        - path: rtsp://127.0.0.1:8554/cam\n          roles: [record]\n",
                root.join("config.yml"),
            )?;
            let db = NinjaDatabase::open(root.join("catalog.db"))?;
            let engine = RecordingEngine::new(
                Arc::new(RwLock::new(cfg)),
                db,
                root.clone(),
                new_activity_ledger(),
            )
            .with_ffmpeg_bin(root.join("unused-recorder"));
            Ok(Self { root, dir, engine })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn policy() -> CameraRecordPolicy {
        CameraRecordPolicy {
            keep_continuous: true,
            keep_motion: false,
            continuous_substream: false,
            retain_mode: "all".into(),
            audio_offset_ms: 0,
            audio_probe_enabled: false,
        }
    }

    fn handle(
        join_handle: tokio::task::JoinHandle<()>,
        active_pid: Arc<AtomicU32>,
    ) -> SupervisedRecorderHandle {
        SupervisedRecorderHandle {
            spec: CameraRecorderSpec {
                rtsp_url: "old".into(),
                policy: policy(),
            },
            stop_flag: Arc::default(),
            stop_notify: Arc::default(),
            active_pid,
            join_handle,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abort_signal_reaps_real_child_before_clearing_pid() -> Result<()> {
        let mut child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let _keep_open = child.stdin.take().unwrap();
        let pid = Arc::new(AtomicU32::new(child.id().unwrap()));
        let (cancel, exit) = supervise(child, pid.clone());
        drop(cancel);
        let status = tokio::time::timeout(Duration::from_secs(3), exit).await???;
        assert!(!status.success());
        assert_eq!(pid.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_keeps_camera_quarantined_until_child_and_finalizer_exit() -> Result<()> {
        let f = Fixture::new()?;
        let engine = &f.engine;
        let marker = f.dir.join("unfinished.mp4");
        fs::write(&marker, [])?;
        let lease = engine.staging.claim("cam").unwrap();
        let pid = lease.pid.clone();
        // Outside the platform's signed PID range, never sent a signal.
        pid.store(u32::MAX, Ordering::SeqCst);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::sync_channel(1);
        let finalizer = lease.blocking(move || {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        });
        let worker = tokio::spawn(async move {
            let _lease = lease;
            std::future::pending::<()>().await;
        });
        ready.await?;
        worker.abort();
        engine
            .recorders
            .lock()
            .await
            .insert("cam".into(), handle(worker, pid.clone()));
        engine.reconcile().await;
        assert!(engine.active_recorder_cameras().await.is_empty());
        assert!(marker.exists());
        pid.store(0, Ordering::SeqCst);
        engine.reconcile().await;
        assert!(engine.active_recorder_cameras().await.is_empty());
        assert!(marker.exists());
        release.send(())?;
        finalizer.await?;
        let lease = engine.staging.claim("cam").unwrap();
        lease.pid.store(u32::MAX, Ordering::SeqCst);
        let pid = lease.pid.clone();
        drop(lease);
        engine.reconcile().await;
        assert!(engine.active_recorder_cameras().await.is_empty());
        pid.store(0, Ordering::SeqCst);
        engine.reconcile().await;
        assert_eq!(engine.active_recorder_cameras().await, ["cam"]);
        engine.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn joins_all_handles_before_sweeping_the_first_camera() -> Result<()> {
        let f = Fixture::new()?;
        let marker = f.dir.join("truncated.mp4");
        fs::write(&marker, [])?;
        // The second task retains the first camera's lease until explicitly
        // released. A one-phase stop would skip that first sweep.
        let lease = f.engine.staging.claim("cam").unwrap();
        let (release, wait) = tokio::sync::oneshot::channel();
        let second = tokio::spawn(async move {
            wait.await.unwrap();
            drop(lease);
        });
        let (done, finished) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(async move {
            done.send(()).unwrap();
        });
        finished.await?;
        assert!(first.is_finished());
        let handles = vec![
            ("cam".into(), handle(first, Arc::default())),
            ("other".into(), handle(second, Arc::default())),
        ];
        let stop = f.engine.stop_handles_gracefully(handles);
        tokio::pin!(stop);
        tokio::select! {
            biased;
            _ = &mut stop => panic!("returned before joining the second recorder"),
            _ = std::future::ready(()) => {}
        }
        assert!(marker.exists());
        release.send(()).unwrap();
        assert!(stop.await.is_empty());
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn staging_fifo_enforces_count_bytes_ttl_and_excludes_active_writer() -> Result<()> {
        let f = Fixture::new()?;
        let now = SystemTime::now();
        let write = |name: &str, size, age| -> io::Result<PathBuf> {
            let path = f.dir.join(name);
            let file = fs::File::create(&path)?;
            file.set_len(size)?;
            file.set_modified(now - age)?;
            Ok(path)
        };
        for i in 0..=MAX_FILES {
            write(&format!("{i}.mp4"), 1, Duration::from_secs(i as u64 + 1))?;
        }
        let kept = collect(&f.dir, now, None)?;
        assert_eq!(kept.len(), MAX_FILES);
        assert!(!f.dir.join(format!("{MAX_FILES}.mp4")).exists());
        assert_eq!(kept[0], f.dir.join(format!("{}.mp4", MAX_FILES - 1)));
        let pending = write(
            ".pending_100_9_0123456789abcdef0123456789abcdef.mp4",
            MAX_BYTES,
            Duration::ZERO,
        )?;
        let active = write("cam_100_seg_000000002.mp4", MAX_BYTES, TTL)?;
        let live = ClosedThrough {
            prefix: "cam_100_seg_".into(),
            sequence: 1,
        };
        assert_eq!(collect(&f.dir, now, Some(&live))?, [pending]);
        assert!(active.exists());
        assert!(collect(&f.dir, now + TTL, None)?.is_empty());
        assert_eq!(fs::read_dir(&f.dir)?.count(), 0);
        write("a.mp4", 1, Duration::ZERO)?;
        let newer = write("b.mp4", MAX_BYTES, Duration::ZERO)?;
        assert_eq!(collect(&f.dir, now, None)?, [newer]);
        Ok(())
    }

    #[tokio::test]
    async fn unknown_duration_expires_even_for_idle_camera() -> Result<()> {
        let f = Fixture::new()?;
        let unknown = f.dir.join("unknown.mp4");
        fs::write(&unknown, b"\x00\x00\x00\x08moov")?;
        let lease = f.engine.staging.claim("cam").unwrap();
        f.engine
            .sweep_staging_dir("cam", &f.dir, &policy(), &lease)
            .await;
        assert!(unknown.exists());
        fs::File::open(&unknown)?.set_modified(SystemTime::now() - TTL - Duration::from_secs(1))?;
        let root = f.dir.parent().unwrap();
        f.engine.staging.trim_idle(root)?;
        assert!(unknown.exists());
        drop(lease);
        f.engine.staging.trim_idle(root)?;
        assert!(!unknown.exists());
        Ok(())
    }

    #[tokio::test]
    async fn live_session_limits_pending_files_and_recovers_one_per_success() -> Result<()> {
        let f = Fixture::new()?;
        let lease = f.engine.staging.claim("cam").unwrap();
        let writer = f.dir.join("cam_100_seg_000000002.mp4");
        fs::write(&writer, [])?;
        for i in 0..=MAX_FILES {
            fs::write(
                f.dir.join(format!(".pending_100_9_{i:032x}.mp4")),
                segment(),
            )?;
        }
        for (result, remaining) in [
            (Err(anyhow::anyhow!("insert rejected")), MAX_FILES),
            (Ok(()), MAX_FILES - 1),
        ] {
            let closed = ClosedThrough {
                prefix: "cam_100_seg_".into(),
                sequence: 1,
            };
            f.engine
                .trim_live_staging("cam", &f.dir, &policy(), &lease, closed, &result)
                .await;
            assert_eq!(fs::read_dir(&f.dir)?.count(), remaining + 1);
            assert!(writer.exists());
        }
        assert_eq!(f.engine.db.query_recordings("cam", 0.0, 200.0)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn sweep_stops_on_first_failed_insert_then_recovers_in_batches() -> Result<()> {
        let f = Fixture::new()?;
        let lease = f.engine.staging.claim("cam").unwrap();
        let db = &f.engine.db;
        for i in 0..BATCH + 2 {
            fs::write(
                f.dir.join(format!("cam_1700000000000_seg_{i}.mp4")),
                segment(),
            )?;
        }
        db.execute_batch("CREATE TRIGGER reject_segment BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
        f.engine
            .sweep_staging_dir("cam", &f.dir, &policy(), &lease)
            .await;
        let pending = fs::read_dir(&f.dir)?
            .filter_map(Result::ok)
            .filter(|e| crate::publication::retry_timing(&e.path()).is_some())
            .count();
        assert_eq!(pending, 1);
        db.execute_batch("DROP TRIGGER reject_segment")?;
        for expected in [BATCH, BATCH + 2] {
            f.engine
                .sweep_staging_dir("cam", &f.dir, &policy(), &lease)
                .await;
            assert_eq!(db.query_recordings("cam", 0.0, 2e9)?.len(), expected);
        }
        Ok(())
    }

    fn segment() -> Vec<u8> {
        let mut bytes = b"\x00\x00\x00\x24moov\x00\x00\x00\x1cmvhd".to_vec();
        bytes.extend_from_slice(&[0; 12]);
        bytes.extend_from_slice(&1000u32.to_be_bytes());
        bytes.extend_from_slice(&9000u32.to_be_bytes());
        bytes
    }
}
