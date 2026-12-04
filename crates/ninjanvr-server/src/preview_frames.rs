//! Low-res preview frames for the Live event strip flipbook.
//!
//! Frames are sampled from the substream frames the vision pipeline has
//! already decoded, so producing them costs a downscale and a small JPEG
//! encode — no extra decoder, no ffmpeg process, no recording read. This
//! mirrors the preview-frame cache of other NVRs, with an in-memory
//! per-camera time index so event lookups are a range query instead of a
//! directory scan.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Height of a stored preview frame (width keeps the detect aspect ratio).
pub const PREVIEW_FRAME_HEIGHT: u32 = 180;
/// JPEG quality for preview frames (small files, fine for a 166 px card).
pub const PREVIEW_FRAME_JPEG_QUALITY: u8 = 70;
/// How long preview frames are kept; older events fall back to their thumbnail.
pub const PREVIEW_FRAME_RETENTION_SECS: u64 = 3 * 3600;
/// At most this many frames are returned for one review item.
pub const PREVIEW_FRAMES_PER_REVIEW: usize = 16;
/// Write at least one frame this often, even when the scene is idle.
const PREVIEW_KEEPALIVE_SECS: f64 = 30.0;

/// Decides which decoded frames become preview frames.
///
/// While something is happening: at most 1 frame/s (2 frame/s with a moving
/// vehicle, which crosses the frame quickly). While idle: one frame every
/// 30 s so a timeline never has long blank stretches.
#[derive(Debug, Default, Clone, Copy)]
pub struct PreviewFrameSampler {
    last_output: Option<f64>,
}

impl PreviewFrameSampler {
    pub fn should_write(
        &mut self,
        now: f64,
        motion: bool,
        active_objects: bool,
        fast_object: bool,
    ) -> bool {
        if !now.is_finite() {
            return false;
        }
        let Some(last) = self.last_output else {
            self.last_output = Some(now);
            return true;
        };
        let since = now - last;
        if since < 0.0 {
            // Clock went backwards: resynchronise instead of stalling.
            self.last_output = Some(now);
            return true;
        }
        let min_gap = if fast_object { 0.5 } else { 1.0 };
        let write = if active_objects || motion {
            since >= min_gap
        } else {
            since >= PREVIEW_KEEPALIVE_SECS
        };
        if write {
            self.last_output = Some(now);
        }
        write
    }
}

/// Camera ids become directory names: only accept the same safe charset the
/// rest of the server uses for ids.
fn is_safe_camera_dir(camera: &str) -> bool {
    !camera.is_empty()
        && camera.len() <= 64
        && camera != "."
        && camera != ".."
        && camera
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Parses a stored frame file name (`"<unix ms>.jpg"`).
pub fn parse_preview_frame_name(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".jpg")?;
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Picks `limit` entries spread evenly across `items` (first and last kept).
pub fn spread_evenly(items: &[u64], limit: usize) -> Vec<u64> {
    if limit == 0 || items.is_empty() {
        return Vec::new();
    }
    if items.len() <= limit {
        return items.to_vec();
    }
    if limit == 1 {
        return vec![items[items.len() / 2]];
    }
    let last = items.len() - 1;
    (0..limit).map(|i| items[i * last / (limit - 1)]).collect()
}

/// On-disk preview frames (`clips/preview_frames/<camera>/<unix ms>.jpg`) plus
/// an in-memory index of their timestamps per camera.
#[derive(Clone)]
pub struct PreviewFrameStore {
    media_dir: PathBuf,
    root: PathBuf,
    index: Arc<RwLock<HashMap<String, BTreeSet<u64>>>>,
}

impl PreviewFrameStore {
    pub fn new(media_dir: &Path) -> Self {
        // A trailing slash or `/.` would make symlink_metadata follow a symlinked root.
        let media_dir: PathBuf = media_dir.components().collect();
        Self {
            root: media_dir.join("clips").join("preview_frames"),
            media_dir,
            index: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn camera_dir(&self, camera: &str) -> Option<PathBuf> {
        is_safe_camera_dir(camera).then(|| self.root.join(camera))
    }

    /// Path of a stored frame, if the camera id is safe.
    pub fn frame_path(&self, camera: &str, ts_ms: u64) -> Option<PathBuf> {
        Some(self.camera_dir(camera)?.join(format!("{ts_ms}.jpg")))
    }

    /// Writes a frame atomically (temp file + rename) and indexes it.
    pub fn write_frame(&self, camera: &str, ts_ms: u64, jpeg: &[u8]) -> std::io::Result<()> {
        let Some(dir) = self.camera_dir(camera) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsafe camera id",
            ));
        };
        crate::media_lifecycle::write_contained_media_file(
            &self.media_dir,
            &dir,
            &format!("{ts_ms}.jpg"),
            jpeg,
        )?;
        self.insert(camera, ts_ms);
        Ok(())
    }

    pub fn insert(&self, camera: &str, ts_ms: u64) {
        if let Ok(mut idx) = self.index.write() {
            idx.entry(camera.to_string()).or_default().insert(ts_ms);
        }
    }

    pub fn contains(&self, camera: &str, ts_ms: u64) -> bool {
        self.index
            .read()
            .is_ok_and(|idx| idx.get(camera).is_some_and(|set| set.contains(&ts_ms)))
    }

    /// Closest stored frame timestamp to `target_ms` within `±max_delta_ms`.
    pub fn nearest(&self, camera: &str, target_ms: u64, max_delta_ms: u64) -> Option<u64> {
        let idx = self.index.read().ok()?;
        let set = idx.get(camera)?;
        let before = set.range(..=target_ms).next_back().copied();
        let after = set.range(target_ms..).next().copied();
        let best = match (before, after) {
            (Some(b), Some(a)) => {
                if target_ms.saturating_sub(b) <= a.saturating_sub(target_ms) {
                    b
                } else {
                    a
                }
            }
            (Some(b), None) => b,
            (None, Some(a)) => a,
            (None, None) => return None,
        };
        (best.abs_diff(target_ms) <= max_delta_ms).then_some(best)
    }

    /// Frame timestamps within `[start_ms, end_ms]`, spread to at most `limit`.
    pub fn range(&self, camera: &str, start_ms: u64, end_ms: u64, limit: usize) -> Vec<u64> {
        if end_ms < start_ms {
            return Vec::new();
        }
        let hits: Vec<u64> = self
            .index
            .read()
            .map(|idx| {
                idx.get(camera)
                    .map(|set| set.range(start_ms..=end_ms).copied().collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        spread_evenly(&hits, limit)
    }

    /// Rebuilds the index from regular files (startup) and removes stray temp files,
    /// rejecting symlinks at the preview root, camera directory, and frame levels.
    pub fn load_from_disk(&self) -> usize {
        let mut loaded = 0;
        if !std::fs::symlink_metadata(&self.root).is_ok_and(|m| m.file_type().is_dir()) {
            return 0;
        }
        let Ok(cams) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        let mut fresh: HashMap<String, BTreeSet<u64>> = HashMap::new();
        for cam in cams.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(cam.path()) else {
                continue;
            };
            let name = cam.file_name().to_string_lossy().into_owned();
            if !meta.is_dir() || meta.file_type().is_symlink() || !is_safe_camera_dir(&name) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(cam.path()) else {
                continue;
            };
            let set = fresh.entry(name).or_default();
            for f in files.flatten() {
                if !std::fs::symlink_metadata(f.path()).is_ok_and(|m| m.file_type().is_file()) {
                    continue;
                }
                let fname = f.file_name().to_string_lossy().into_owned();
                if fname.starts_with('.') && fname.ends_with(".tmp") {
                    let _ = std::fs::remove_file(f.path());
                } else if let Some(ts) = parse_preview_frame_name(&fname) {
                    set.insert(ts);
                    loaded += 1;
                }
            }
        }
        if let Ok(mut idx) = self.index.write() {
            *idx = fresh;
        }
        loaded
    }

    /// Deletes frames older than `now_ms - retention_ms`. Returns how many went.
    pub fn prune(&self, now_ms: u64, retention_ms: u64) -> usize {
        let cutoff = now_ms.saturating_sub(retention_ms);
        let stale: Vec<(String, Vec<u64>)> = match self.index.write() {
            Ok(mut idx) => idx
                .iter_mut()
                .map(|(cam, set)| {
                    let keep = set.split_off(&cutoff);
                    let old: Vec<u64> = std::mem::replace(set, keep).into_iter().collect();
                    (cam.clone(), old)
                })
                .filter(|(_, old)| !old.is_empty())
                .collect(),
            Err(_) => return 0,
        };
        let mut removed = 0;
        for (cam, old) in stale {
            for ts in old {
                if let Some(path) = self.frame_path(&cam, ts)
                    && std::fs::remove_file(&path).is_ok()
                {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Scans `clips/preview_frames/<camera>/*.jpg` without following symlinks,
    /// returning `camera -> (file_count, total_bytes)`.
    pub fn disk_usage_by_camera(&self) -> HashMap<String, (u64, u64)> {
        let mut out = HashMap::new();
        let Ok(root_meta) = std::fs::symlink_metadata(&self.root) else {
            return out;
        };
        if !root_meta.file_type().is_dir() {
            return out;
        }
        let Ok(cam_entries) = std::fs::read_dir(&self.root) else {
            return out;
        };
        for cam_entry in cam_entries.flatten().take(1024) {
            let cam_path = cam_entry.path();
            let Some(cam_name) = cam_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_safe_camera_dir(cam_name) {
                continue;
            }
            let Ok(cam_meta) = std::fs::symlink_metadata(&cam_path) else {
                continue;
            };
            if !cam_meta.file_type().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&cam_path) else {
                continue;
            };
            let mut count = 0u64;
            let mut bytes = 0u64;
            for f in files.flatten().take(100_000) {
                if let Ok(meta) = std::fs::symlink_metadata(f.path())
                    && meta.file_type().is_file()
                {
                    count += 1;
                    bytes += meta.len();
                }
            }
            if count > 0 || bytes > 0 {
                out.insert(cam_name.to_string(), (count, bytes));
            }
        }
        out
    }

    /// Purges stored preview frames matching `camera_filter` / `scope` and optional `before_ms`,
    /// keeping the in-memory index and on-disk directory synchronized without racing concurrent writes.
    /// Returns `(removed_files, freed_bytes)`.
    pub fn purge_filtered(
        &self,
        scope: &ninjanvr_db::CameraScope,
        camera_filter: Option<&str>,
        before_ms: Option<u64>,
    ) -> (usize, u64) {
        if let Some(cam) = camera_filter
            && !scope.allows(cam)
        {
            return (0, 0);
        }
        let now_dur = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let now_ms = now_dur.as_millis() as u64;
        let effective_cutoff_ms = before_ms.unwrap_or_else(|| now_ms.saturating_add(1));
        let tmp_stale_cutoff_sec = now_dur.as_secs().saturating_sub(60);

        let stale: Vec<(String, Vec<u64>)> = match self.index.write() {
            Ok(mut idx) => idx
                .iter_mut()
                .filter(|(cam, _)| {
                    if let Some(target_cam) = camera_filter {
                        cam.as_str() == target_cam
                    } else {
                        scope.allows(cam)
                    }
                })
                .map(|(cam, set)| {
                    let keep = set.split_off(&effective_cutoff_ms);
                    let old: Vec<u64> = std::mem::replace(set, keep).into_iter().collect();
                    (cam.clone(), old)
                })
                .filter(|(_, old)| !old.is_empty())
                .collect(),
            Err(_) => Vec::new(),
        };

        let mut removed = 0usize;
        let mut freed_bytes = 0u64;
        for (cam, old) in stale {
            for ts in old {
                if let Some(path) = self.frame_path(&cam, ts)
                    && let Ok(meta) = std::fs::symlink_metadata(&path)
                    && meta.file_type().is_file()
                {
                    let len = meta.len();
                    if std::fs::remove_file(&path).is_ok() {
                        removed += 1;
                        freed_bytes += len;
                    }
                }
            }
        }

        // Sweep matching on-disk camera directories for unindexed `.jpg` (< effective_cutoff_ms)
        // or abandoned `.tmp` files (> 60s old), never touching concurrent in-flight writes.
        if std::fs::symlink_metadata(&self.root).is_ok_and(|m| m.file_type().is_dir())
            && let Ok(cam_entries) = std::fs::read_dir(&self.root)
        {
            for cam_entry in cam_entries.flatten().take(1024) {
                let cam_path = cam_entry.path();
                let Some(cam_name) = cam_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_safe_camera_dir(cam_name) {
                    continue;
                }
                if let Some(target_cam) = camera_filter {
                    if cam_name != target_cam {
                        continue;
                    }
                } else if !scope.allows(cam_name) {
                    continue;
                }
                if !std::fs::symlink_metadata(&cam_path).is_ok_and(|m| m.file_type().is_dir()) {
                    continue;
                }
                if let Ok(files) = std::fs::read_dir(&cam_path) {
                    for f in files.flatten().take(100_000) {
                        let fpath = f.path();
                        let Some(fname) = fpath.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        let Ok(meta) = std::fs::symlink_metadata(&fpath) else {
                            continue;
                        };
                        if !meta.file_type().is_file() {
                            continue;
                        }
                        let should_remove = if let Some(ts) = parse_preview_frame_name(fname) {
                            ts < effective_cutoff_ms
                        } else if fname.starts_with('.') && fname.ends_with(".tmp") {
                            meta.modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .is_some_and(|d| d.as_secs() < tmp_stale_cutoff_sec)
                        } else {
                            false
                        };
                        if should_remove {
                            let len = meta.len();
                            if std::fs::remove_file(&fpath).is_ok() {
                                removed += 1;
                                freed_bytes += len;
                            }
                        }
                    }
                }
            }
        }

        (removed, freed_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let n: u64 = rand::random();
        std::env::temp_dir().join(format!("ninjanvr-preview-{tag}-{n:016x}"))
    }

    #[test]
    fn sampler_writes_first_frame_then_throttles_by_activity() {
        let mut s = PreviewFrameSampler::default();
        assert!(
            s.should_write(100.0, false, false, false),
            "first frame is always kept"
        );
        assert!(
            !s.should_write(100.5, true, false, false),
            "motion: at most 1 fps"
        );
        assert!(s.should_write(101.0, true, false, false));
        assert!(
            !s.should_write(101.4, false, true, true),
            "vehicle: at most 2 fps"
        );
        assert!(s.should_write(101.5, false, true, true));
        assert!(
            !s.should_write(120.0, false, false, false),
            "idle: keepalive only"
        );
        assert!(
            s.should_write(131.5, false, false, false),
            "idle keepalive after 30 s"
        );
    }

    #[test]
    fn sampler_resyncs_on_clock_jumps_and_ignores_nan() {
        let mut s = PreviewFrameSampler::default();
        assert!(!s.should_write(f64::NAN, true, true, true));
        assert!(s.should_write(500.0, false, false, false));
        assert!(
            s.should_write(400.0, false, false, false),
            "backwards clock resyncs"
        );
        assert!(!s.should_write(400.2, true, false, false));
    }

    #[test]
    fn frame_names_and_camera_ids_are_strict() {
        assert_eq!(
            parse_preview_frame_name("1793984364123.jpg"),
            Some(1793984364123)
        );
        for bad in [
            "",
            ".jpg",
            "12a.jpg",
            "../1.jpg",
            "1.png",
            "12345678901234567.jpg",
            "-1.jpg",
        ] {
            assert_eq!(parse_preview_frame_name(bad), None, "{bad}");
        }
        let store = PreviewFrameStore::new(Path::new("/media/x"));
        assert!(store.frame_path("sala", 1).is_some());
        for bad in ["", "..", ".", "a/b", "a b", "../etc"] {
            assert!(store.frame_path(bad, 1).is_none(), "{bad}");
        }
    }

    #[test]
    fn spread_evenly_keeps_ends_and_respects_limit() {
        let items: Vec<u64> = (0..100).collect();
        let picked = spread_evenly(&items, 5);
        assert_eq!(picked, vec![0, 24, 49, 74, 99]);
        assert_eq!(spread_evenly(&items[..3], 5), vec![0, 1, 2]);
        assert_eq!(spread_evenly(&items, 1), vec![50]);
        assert!(spread_evenly(&items, 0).is_empty());
        assert!(spread_evenly(&[], 4).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn load_from_disk_rejects_symlinked_root_without_removing_external_temp_files() {
        let media = tmp_root("symlink-root");
        let store = PreviewFrameStore::new(&media);
        let outside = media.join("outside");
        std::fs::create_dir_all(outside.join("sala")).unwrap();
        std::fs::create_dir_all(store.root().parent().unwrap()).unwrap();
        std::fs::write(outside.join("sala/1000.jpg"), b"external frame").unwrap();
        let temp_path = outside.join("sala/.1000.tmp");
        std::fs::write(&temp_path, b"external temp").unwrap();
        std::os::unix::fs::symlink(&outside, store.root()).unwrap();

        assert_eq!(store.load_from_disk(), 0);
        assert!(!store.contains("sala", 1000));
        assert_eq!(std::fs::read(&temp_path).unwrap(), b"external temp");
        std::fs::remove_dir_all(&media).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn load_from_disk_indexes_only_regular_frames_and_preserves_temp_directories() {
        let media = tmp_root("nonregular-frames");
        let store = PreviewFrameStore::new(&media);
        store.write_frame("sala", 1000, b"frame").unwrap();
        let dir = store.root().join("sala");
        std::fs::create_dir(dir.join("2000.jpg")).unwrap();
        std::os::unix::fs::symlink(dir.join("1000.jpg"), dir.join("3000.jpg")).unwrap();
        std::os::unix::fs::symlink(dir.join("missing.jpg"), dir.join("4000.jpg")).unwrap();
        std::fs::create_dir(dir.join(".5000.tmp")).unwrap();
        std::fs::write(dir.join(".6000.tmp"), b"stale temp").unwrap();

        let reloaded = PreviewFrameStore::new(&media);
        assert_eq!(reloaded.load_from_disk(), 1);
        assert_eq!(reloaded.range("sala", 0, u64::MAX, 16), vec![1000]);
        assert!(dir.join(".5000.tmp").is_dir());
        assert!(!dir.join(".6000.tmp").exists());
        std::fs::remove_dir_all(&media).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn write_frame_rejects_symlinks_at_every_directory_level() {
        for (linked_dir, root_name) in [
            ("", "media"),
            ("", "media/"),
            ("", "media/."),
            ("clips", "media"),
            ("clips/preview_frames", "media"),
            ("clips/preview_frames/sala", "media"),
        ] {
            let fixture = tmp_root("symlink-write");
            let media = fixture.join("media");
            let outside = fixture.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            let link = if linked_dir.is_empty() {
                media
            } else {
                media.join(linked_dir)
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let store = PreviewFrameStore::new(&fixture.join(root_name));

            let result = store.write_frame("sala", 1_000, b"jpg");
            let outside_untouched = std::fs::read_dir(&outside).unwrap().next().is_none();
            let indexed = store.contains("sala", 1_000);
            std::fs::remove_dir_all(&fixture).unwrap();

            assert!(
                result.is_err(),
                "accepted symlink at media/{linked_dir} with root {root_name}"
            );
            assert!(outside_untouched, "wrote through media/{linked_dir}");
            assert!(!indexed, "indexed a rejected write at media/{linked_dir}");
        }
    }

    #[test]
    fn store_writes_indexes_ranges_reloads_and_prunes() {
        let media = tmp_root("store");
        let store = PreviewFrameStore::new(&media);
        for ts in [1_000u64, 2_000, 3_000, 9_000] {
            store.write_frame("sala", ts, b"jpg").unwrap();
        }
        store.write_frame("quarto", 2_500, b"jpg").unwrap();
        assert!(store.write_frame("../x", 1, b"jpg").is_err());

        assert_eq!(store.range("sala", 1_500, 3_000, 16), vec![2_000, 3_000]);
        assert_eq!(store.nearest("sala", 1_900, 200), Some(2_000));
        assert_eq!(store.nearest("sala", 2_500, 500), Some(2_000));
        assert_eq!(store.nearest("sala", 5_500, 1_000), None);
        assert_eq!(store.nearest("unknown", 2_000, 1_000), None);
        assert!(store.range("sala", 3_000, 1_000, 16).is_empty());
        assert!(store.range("unknown", 0, u64::MAX, 16).is_empty());
        assert!(store.contains("quarto", 2_500));

        // A fresh store rebuilds its index from disk and drops stray temp files.
        std::fs::write(store.root().join("sala").join(".7.tmp"), b"x").unwrap();
        std::fs::write(
            store.root().join("sala").join(".7.0123456789abcdef.tmp"),
            b"x",
        )
        .unwrap();
        #[cfg(unix)]
        {
            let outside = media.join("outside.txt");
            std::fs::write(&outside, b"DO_NOT_OVERWRITE").unwrap();
            let sym_target = store.root().join("sala").join("5555.jpg");
            std::os::unix::fs::symlink(&outside, &sym_target).unwrap();
            assert!(
                store.write_frame("sala", 5555, b"evil_jpeg").is_err(),
                "write_frame must refuse to overwrite a symlinked frame target"
            );
            assert_eq!(std::fs::read(&outside).unwrap(), b"DO_NOT_OVERWRITE");
            let _ = std::fs::remove_file(&sym_target);
        }
        let reloaded = PreviewFrameStore::new(&media);
        assert_eq!(reloaded.load_from_disk(), 5);
        assert_eq!(
            reloaded.range("sala", 0, u64::MAX, 16),
            vec![1_000, 2_000, 3_000, 9_000]
        );
        assert!(!store.root().join("sala").join(".7.tmp").exists());

        // Pruning removes old files from disk and from the index (cutoff 3_000 is kept).
        assert_eq!(reloaded.prune(10_000, 7_000), 3);
        assert_eq!(reloaded.range("sala", 0, u64::MAX, 16), vec![3_000, 9_000]);
        assert!(!reloaded.contains("quarto", 2_500));
        assert!(!store.frame_path("sala", 1_000).unwrap().exists());
        assert!(store.frame_path("sala", 9_000).unwrap().exists());
        let _ = std::fs::remove_dir_all(&media);
    }
}
