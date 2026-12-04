#![forbid(unsafe_code)]
//! Media filesystem containment primitives.
//!
//! Every handler that turns a request-derived identifier or database path into a file under
//! `media_dir` (share clips, VOD segments, exports, dataset samples, face crops, snapshots)
//! goes through this module. It owns the invariants that keep those paths contained:
//!
//! - **Identifier allow-list:** `is_safe_id` admits only ASCII alphanumerics, `_`, `-` and
//!   `.`, and rejects empty, dot-leading and `..`-bearing identifiers.
//! - **Path containment:** [`ensure_path_within_media_dir`] rejects `..` components, a symlinked
//!   leaf, a leaf whose canonical inode differs from its lexical inode, any path that canonicalises
//!   outside `media_dir`, and any path with a hidden (`.`-leading) component.
//! - **No-follow I/O:** reads open with `O_NOFOLLOW` and are size-bounded; writes go through a
//!   `create_new` + `O_NOFOLLOW` temporary file and an atomic rename that refuses symlink or
//!   directory targets; removals never follow symlinks or remove directories.

use std::path::{Component, Path, PathBuf};

/// Returns `true` when `id` is safe to embed as a single path component under `media_dir`.
pub(crate) fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Verifies that `candidate` resolves to a non-symlink entry strictly inside the already
/// canonicalised `media_dir_canon`, returning its canonical path.
pub(crate) fn ensure_path_within_canon_media_dir(
    media_dir_canon: &Path,
    candidate: &Path,
) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let lmeta = std::fs::symlink_metadata(candidate).ok()?;
    if lmeta.file_type().is_symlink() {
        return None;
    }
    let candidate_canon = std::fs::canonicalize(candidate).ok()?;
    let cmeta = std::fs::symlink_metadata(&candidate_canon).ok()?;
    if cmeta.file_type().is_symlink() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.dev() != cmeta.dev() || lmeta.ino() != cmeta.ino() {
            return None;
        }
    }
    let rel = candidate_canon.strip_prefix(media_dir_canon).ok()?;
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|c| c.as_os_str().to_str().is_none_or(|s| s.starts_with('.')))
    {
        return None;
    }
    Some(candidate_canon)
}

/// Verifies that `candidate` resolves to a non-symlink entry strictly inside `media_dir`,
/// returning its canonical path.
pub fn ensure_path_within_media_dir(media_dir: &Path, candidate: &Path) -> Option<PathBuf> {
    let media_dir_canon = std::fs::canonicalize(media_dir).ok()?;
    ensure_path_within_canon_media_dir(&media_dir_canon, candidate)
}

/// Creates (if needed) and returns the canonical path of a direct, non-symlink subdirectory
/// `subdir` of a non-symlink `media_dir`.
pub(crate) fn ensure_safe_media_subdir(media_dir: &Path, subdir: &str) -> Option<PathBuf> {
    if subdir.is_empty() || subdir.contains("..") || subdir.contains(['/', '\\']) {
        return None;
    }
    if std::fs::symlink_metadata(media_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let dir_path = media_dir.join(subdir);
    if !dir_path.exists() {
        std::fs::create_dir_all(&dir_path).ok()?;
    }
    let meta = std::fs::symlink_metadata(&dir_path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return None;
    }
    let media_canon = std::fs::canonicalize(media_dir).ok()?;
    let dir_canon = std::fs::canonicalize(&dir_path).ok()?;
    if !dir_canon.starts_with(&media_canon) || dir_canon == media_canon {
        return None;
    }
    Some(dir_canon)
}

/// Returns `true` when `path` is a non-empty regular file that is not itself a symlink.
pub(crate) fn is_regular_non_symlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && m.len() > 0)
}

/// Opens `path` read-only with `O_NOFOLLOW`, failing unless it is a regular file.
pub(crate) fn open_regular_non_symlink_readonly(
    path: &Path,
) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    ninjanvr_config::open_regular_file_nofollow(path)
}

/// Reads at most `max_bytes` from a regular, non-symlink file, returning `None` when the file
/// is missing, a symlink, not regular, or larger than `max_bytes`.
pub(crate) fn read_bounded_non_symlink_bytes_sync(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let (mut file, fmeta) = open_regular_non_symlink_readonly(path).ok()?;
    if fmeta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(fmeta.len()).unwrap_or_default());
    (&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

/// Async wrapper around [`read_bounded_non_symlink_bytes_sync`] that runs on the blocking pool.
pub(crate) async fn read_bounded_non_symlink_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_bounded_non_symlink_bytes_sync(&path_owned, max_bytes))
        .await
        .ok()
        .flatten()
}

/// Reads a small (at most 4 KiB) UTF-8 sidecar file without following symlinks.
pub(crate) fn read_non_symlink_string(path: &Path) -> Option<String> {
    let bytes = read_bounded_non_symlink_bytes_sync(path, 4096)?;
    String::from_utf8(bytes).ok()
}

/// Returns `true` when `filename` is a single, non-traversing path component.
fn is_plain_child_name(filename: &str) -> bool {
    !filename.is_empty() && !filename.contains("..") && !filename.contains(['/', '\\'])
}

/// Atomically writes `contents` to `dir/filename` without following symlinks.
///
/// A pre-existing symlink at the target is unlinked (never followed); a directory at the target
/// aborts the write. Returns `true` on success.
pub(crate) fn write_atomic_non_symlink_file(dir: &Path, filename: &str, contents: &[u8]) -> bool {
    use std::io::Write;
    if !is_plain_child_name(filename) {
        return false;
    }
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return false;
    }
    let target_path = dir.join(filename);
    if let Ok(target_meta) = std::fs::symlink_metadata(&target_path)
        && (target_meta.file_type().is_symlink() || target_meta.file_type().is_dir())
    {
        let _ = std::fs::remove_file(&target_path);
        if std::fs::symlink_metadata(&target_path).is_ok() {
            return false;
        }
    }
    let nonce: u64 = rand::random();
    let tmp_path = dir.join(format!(".{filename}.{nonce:016x}.tmp"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::libc::O_NOFOLLOW);
    }
    let Ok(mut tmp_file) = opts.open(&tmp_path) else {
        return false;
    };
    if tmp_file.write_all(contents).is_err() {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }
    drop(tmp_file);
    if let Ok(target_meta) = std::fs::symlink_metadata(&target_path)
        && (target_meta.file_type().is_symlink() || target_meta.file_type().is_dir())
    {
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }
    let ok = std::fs::rename(&tmp_path, &target_path).is_ok();
    let _ = std::fs::remove_file(&tmp_path);
    ok
}

/// Removes the non-directory entry `dir/filename` (unlinking a symlink rather than its target)
/// when `dir` is a real, non-symlink directory.
pub(crate) fn remove_non_symlink_dir_child(dir: &Path, filename: &str) {
    if !is_plain_child_name(filename) {
        return;
    }
    if std::fs::symlink_metadata(dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        let p = dir.join(filename);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_dir()) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Self-cleaning scratch directory (the crate has no `tempfile` dev-dependency).
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn media_root() -> (ScratchDir, PathBuf) {
        let nonce: u64 = rand::random();
        let root = std::env::temp_dir().join(format!("ninjanvr-media-fs-{nonce:016x}"));
        let media = root.join("media");
        std::fs::create_dir_all(media.join("exports")).expect("create exports");
        (ScratchDir(root), media)
    }

    #[test]
    fn safe_id_allow_list_rejects_traversal_hidden_and_separators() {
        for ok in ["cam1_100_200", "export-1.mp4", "a", "A_b-c.d"] {
            assert!(is_safe_id(ok), "{ok} should be accepted");
        }
        for bad in [
            "", ".hidden", "..", "a..b", "a/b", "a\\b", "cam 1", "cam%2F", "ü", "a\0b",
        ] {
            assert!(!is_safe_id(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn containment_accepts_regular_file_inside_media_dir() {
        let (_tmp, media) = media_root();
        let file = media.join("exports").join("clip.mp4");
        std::fs::write(&file, b"x").expect("write");
        let canon = ensure_path_within_media_dir(&media, &file).expect("contained");
        assert_eq!(canon, std::fs::canonicalize(&file).expect("canon"));
    }

    #[test]
    fn containment_rejects_parent_components_missing_and_root_itself() {
        let (_tmp, media) = media_root();
        let outside = media.parent().expect("parent").join("secret.txt");
        std::fs::write(&outside, b"s").expect("write");
        let traversal = media
            .join("exports")
            .join("..")
            .join("..")
            .join("secret.txt");
        assert!(ensure_path_within_media_dir(&media, &traversal).is_none());
        assert!(ensure_path_within_media_dir(&media, &outside).is_none());
        assert!(ensure_path_within_media_dir(&media, &media.join("missing.mp4")).is_none());
        assert!(ensure_path_within_media_dir(&media, &media).is_none());
        assert!(ensure_path_within_media_dir(&media, Path::new("")).is_none());
    }

    #[test]
    fn containment_rejects_hidden_components() {
        let (_tmp, media) = media_root();
        std::fs::create_dir_all(media.join(".staging")).expect("mkdir");
        let hidden = media.join(".staging").join("clip.mp4");
        std::fs::write(&hidden, b"x").expect("write");
        let hidden_leaf = media.join("exports").join(".tmp.mp4");
        std::fs::write(&hidden_leaf, b"x").expect("write");
        assert!(ensure_path_within_media_dir(&media, &hidden).is_none());
        assert!(ensure_path_within_media_dir(&media, &hidden_leaf).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn containment_rejects_symlinked_leaf_and_symlinked_directory_escape() {
        let (tmp, media) = media_root();
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).expect("mkdir");
        let outside_file = outside_dir.join("passwd");
        std::fs::write(&outside_file, b"root").expect("write");

        let leaf_link = media.join("exports").join("leak.mp4");
        std::os::unix::fs::symlink(&outside_file, &leaf_link).expect("symlink");
        assert!(ensure_path_within_media_dir(&media, &leaf_link).is_none());

        let inside_target = media.join("exports").join("real.mp4");
        std::fs::write(&inside_target, b"x").expect("write");
        let inside_link = media.join("exports").join("alias.mp4");
        std::os::unix::fs::symlink(&inside_target, &inside_link).expect("symlink");
        assert!(
            ensure_path_within_media_dir(&media, &inside_link).is_none(),
            "even an in-tree symlinked leaf must be refused"
        );

        let dir_link = media.join("escape");
        std::os::unix::fs::symlink(&outside_dir, &dir_link).expect("symlink");
        assert!(ensure_path_within_media_dir(&media, &dir_link.join("passwd")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn safe_subdir_creates_directory_and_refuses_symlinked_or_traversing_names() {
        let (tmp, media) = media_root();
        let created = ensure_safe_media_subdir(&media, "clips").expect("created");
        assert!(created.is_dir());
        for bad in ["", "..", "a/b", "a\\b", "../exports"] {
            assert!(ensure_safe_media_subdir(&media, bad).is_none(), "{bad:?}");
        }
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::os::unix::fs::symlink(&outside, media.join("linked")).expect("symlink");
        assert!(ensure_safe_media_subdir(&media, "linked").is_none());
        let media_link = tmp.path().join("media-link");
        std::os::unix::fs::symlink(&media, &media_link).expect("symlink");
        assert!(ensure_safe_media_subdir(&media_link, "exports").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn bounded_reads_enforce_limit_and_refuse_symlinks() {
        let (tmp, media) = media_root();
        let file = media.join("exports").join("small.txt");
        std::fs::write(&file, b"hello").expect("write");
        assert_eq!(
            read_bounded_non_symlink_bytes_sync(&file, 5).as_deref(),
            Some(&b"hello"[..])
        );
        assert!(read_bounded_non_symlink_bytes_sync(&file, 4).is_none());
        assert_eq!(read_non_symlink_string(&file).as_deref(), Some("hello"));

        let big = media.join("exports").join("big.txt");
        std::fs::write(&big, vec![b'a'; 4097]).expect("write");
        assert!(read_non_symlink_string(&big).is_none());

        let outside = tmp.path().join("secret");
        std::fs::write(&outside, b"secret").expect("write");
        let link = media.join("exports").join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");
        assert!(read_bounded_non_symlink_bytes_sync(&link, 1024).is_none());
        assert!(read_non_symlink_string(&link).is_none());
        assert!(read_bounded_non_symlink_bytes_sync(&media, 1024).is_none());
    }

    #[tokio::test]
    async fn async_bounded_read_matches_sync_contract() {
        let (_tmp, media) = media_root();
        let file = media.join("exports").join("a.bin");
        std::fs::write(&file, b"abc").expect("write");
        assert_eq!(
            read_bounded_non_symlink_bytes(&file, 3).await.as_deref(),
            Some(&b"abc"[..])
        );
        assert!(read_bounded_non_symlink_bytes(&file, 2).await.is_none());
        assert!(
            read_bounded_non_symlink_bytes(&media.join("missing"), 10)
                .await
                .is_none()
        );
    }

    #[test]
    fn regular_file_probe_requires_non_empty_regular_file() {
        let (_tmp, media) = media_root();
        let empty = media.join("exports").join("empty.mp4");
        std::fs::write(&empty, b"").expect("write");
        let full = media.join("exports").join("full.mp4");
        std::fs::write(&full, b"x").expect("write");
        assert!(!is_regular_non_symlink_file(&empty));
        assert!(is_regular_non_symlink_file(&full));
        assert!(!is_regular_non_symlink_file(&media.join("exports")));
        assert!(!is_regular_non_symlink_file(&media.join("nope")));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_replaces_symlink_without_touching_its_target() {
        let (tmp, media) = media_root();
        let dir = media.join("exports");
        let outside = tmp.path().join("victim.txt");
        std::fs::write(&outside, b"original").expect("write");
        std::os::unix::fs::symlink(&outside, dir.join("clip.mask_hash")).expect("symlink");

        assert!(write_atomic_non_symlink_file(
            &dir,
            "clip.mask_hash",
            b"abc"
        ));
        assert_eq!(std::fs::read(&outside).expect("read"), b"original");
        let meta = std::fs::symlink_metadata(dir.join("clip.mask_hash")).expect("meta");
        assert!(meta.file_type().is_file());
        assert_eq!(
            std::fs::read(dir.join("clip.mask_hash")).expect("read"),
            b"abc"
        );

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files must not leak");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_refuses_bad_names_directory_targets_and_symlinked_dirs() {
        let (tmp, media) = media_root();
        let dir = media.join("exports");
        for bad in ["", "..", "a/b", "a\\b", "..x"] {
            assert!(!write_atomic_non_symlink_file(&dir, bad, b"x"), "{bad:?}");
        }
        std::fs::create_dir_all(dir.join("occupied")).expect("mkdir");
        assert!(!write_atomic_non_symlink_file(&dir, "occupied", b"x"));
        assert!(dir.join("occupied").is_dir());

        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir");
        let dir_link = media.join("linkdir");
        std::os::unix::fs::symlink(&outside, &dir_link).expect("symlink");
        assert!(!write_atomic_non_symlink_file(&dir_link, "f.txt", b"x"));
        assert!(!outside.join("f.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_child_unlinks_symlink_not_target_and_never_removes_directories() {
        let (tmp, media) = media_root();
        let dir = media.join("exports");
        let outside = tmp.path().join("keep.txt");
        std::fs::write(&outside, b"keep").expect("write");
        std::os::unix::fs::symlink(&outside, dir.join("link.mp4")).expect("symlink");
        std::fs::write(dir.join("file.mp4"), b"x").expect("write");
        std::fs::create_dir_all(dir.join("sub")).expect("mkdir");

        remove_non_symlink_dir_child(&dir, "link.mp4");
        remove_non_symlink_dir_child(&dir, "file.mp4");
        remove_non_symlink_dir_child(&dir, "sub");
        remove_non_symlink_dir_child(&dir, "../exports");

        assert!(std::fs::symlink_metadata(dir.join("link.mp4")).is_err());
        assert!(outside.exists());
        assert!(!dir.join("file.mp4").exists());
        assert!(dir.join("sub").is_dir());
        assert!(dir.is_dir());

        let outside_dir = tmp.path().join("outside-dir");
        std::fs::create_dir_all(&outside_dir).expect("mkdir");
        std::fs::write(outside_dir.join("victim.mp4"), b"v").expect("write");
        let dir_link = media.join("linked-dir");
        std::os::unix::fs::symlink(&outside_dir, &dir_link).expect("symlink");
        remove_non_symlink_dir_child(&dir_link, "victim.mp4");
        assert!(outside_dir.join("victim.mp4").exists());
    }
}
