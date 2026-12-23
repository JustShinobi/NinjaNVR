//! Destructive reconciliation needs positive evidence of absence. A failed playback
//! resolution can also mean an inaccessible mount or a containment rejection.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path};

use anyhow::Result;
use ninjanvr_db::{NinjaDatabase, strip_media_root};

fn readable_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && fs::read_dir(path).is_ok_and(|mut entries| entries.next().transpose().is_ok())
}

/// Require the actual segment directory as well as the root. A disappeared
/// mount can leave an empty, readable directory behind at the mount point.
fn missing_leaf(root: &Path, relative: &Path) -> bool {
    if !matches!(fs::symlink_metadata(root.join(relative)), Err(e) if e.kind() == ErrorKind::NotFound)
        || !readable_directory(root)
    {
        return false;
    }
    let Some(parent) = relative.parent() else {
        return false;
    };
    let mut dir = root.to_path_buf();
    for part in parent.components() {
        dir.push(part);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return false;
        }
    }
    readable_directory(&dir)
        && matches!(fs::symlink_metadata(root.join(relative)), Err(e) if e.kind() == ErrorKind::NotFound)
}

// Migration can recreate empty directories while the archive is offline.
// Require a populated segment directory even for already-migrated rows.
fn missing_cold_leaf(root: &Path, relative: &Path) -> bool {
    missing_leaf(root, relative)
        && relative.parent().is_some_and(|parent| {
            fs::read_dir(root.join(parent))
                .is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_))))
        })
}

fn safe_relative_mp4(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
        && path.components().all(|part| {
            matches!(part, Component::Normal(name) if name.to_str().is_some_and(|s| !s.starts_with('.')))
        })
}

pub(super) fn confirmed_missing(media: &Path, cold: Option<&Path>, db_path: &str) -> bool {
    let path = Path::new(db_path);
    let hot = media.join("recordings");
    if let Some(root) = cold
        && let Ok(relative) = path.strip_prefix(root)
    {
        return safe_relative_mp4(relative) && missing_cold_leaf(root, relative);
    }
    let Some(relative) = strip_media_root(db_path)
        .and_then(|p| p.strip_prefix("recordings/"))
        .map(Path::new)
        .or_else(|| path.strip_prefix(&hot).ok())
    else {
        return false;
    };
    if !safe_relative_mp4(relative) || !missing_leaf(&hot, relative) {
        return false;
    }
    cold.is_none_or(|root| {
        let layouts = [relative.to_path_buf(), Path::new("recordings").join(relative)];
        layouts.iter().all(|rel| matches!(fs::symlink_metadata(root.join(rel)), Err(e) if e.kind() == ErrorKind::NotFound))
            && layouts.iter().any(|rel| missing_cold_leaf(root, rel))
    })
}

/// Keep ambiguous entries. SQLite rechecks both ID and path after the I/O pass.
pub fn prune_missing_recordings(
    db: &NinjaDatabase,
    media: &Path,
    cold: Option<&Path>,
) -> Result<usize> {
    db.prune_missing_recording_files(|path| !confirmed_missing(media, cold, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{migrate_hot_segments_to_cold, random_suffix};
    use ninjanvr_db::RecordingRow;

    fn recording(id: &str) -> RecordingRow {
        RecordingRow {
            id: id.to_owned(),
            camera: "cam".into(),
            path: format!("/media/ninjanvr/recordings/cam/{id}.mp4"),
            start_time: 1000.0,
            end_time: 1010.0,
            duration: 10.0,
            motion: 0,
            objects: 0,
            dbfs: 0,
            segment_size: 1.0,
            regions: 0,
            motion_heatmap: None,
        }
    }

    #[test]
    fn stale_hot_candidate_cannot_remove_migrated_recording() -> Result<()> {
        let root = std::env::temp_dir().join(format!("tier-cas-{}", random_suffix()));
        let cold = root.join("cold");
        fs::create_dir_all(root.join("recordings/cam"))?;
        let db = NinjaDatabase::open(root.join("catalog.db"))?;
        let rec = recording("moved");
        db.insert_recording(&rec)?;
        fs::write(root.join("recordings/cam/moved.mp4"), b"segment")?;
        let stale = db.list_recordings_for_tier_migration(2000.0, "/media/%/recordings/%", 1)?;
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 1);
        let seq = db.recordings_vod_invalidation_seq();
        assert!(!db.delete_recording_if_path_matches(&stale[0].0, &stale[0].1)?);
        assert_eq!(db.recordings_vod_invalidation_seq(), seq);
        let rows = db.query_recordings("cam", 900.0, 1100.0)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, cold.join("cam/moved.mp4").to_string_lossy());
        drop(db);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn prune_preserves_migrated_recording_while_cold_directory_is_empty() -> Result<()> {
        let root = std::env::temp_dir().join(format!("cold-prune-{}", random_suffix()));
        let cold = root.join("cold");
        let offline = root.join("offline");
        fs::create_dir_all(root.join("recordings/cam"))?;
        let db = NinjaDatabase::open(root.join("catalog.db"))?;
        db.insert_recording(&recording("moved"))?;
        fs::write(root.join("recordings/cam/moved.mp4"), b"segment")?;
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 1);

        // Simulate an absent volume with a recreated, readable segment directory.
        fs::rename(&cold, &offline)?;
        fs::create_dir_all(cold.join("cam"))?;
        let prune = || prune_missing_recordings(&db, &root, Some(&cold));
        let seq = db.recordings_vod_invalidation_seq();
        assert_eq!(prune()?, 0);
        assert_eq!(db.recordings_vod_invalidation_seq(), seq);

        fs::remove_dir(cold.join("cam"))?;
        fs::remove_dir(&cold)?;
        fs::rename(&offline, &cold)?;
        assert_eq!(prune()?, 0);
        let rows = db.query_recordings("cam", 900.0, 1100.0)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(fs::read(&rows[0].path)?, b"segment");

        // A populated directory still allows confirmed orphans to be pruned.
        fs::rename(cold.join("cam/moved.mp4"), cold.join("cam/other.mp4"))?;
        assert_eq!(prune()?, 1);
        drop(db);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn prune_and_migration_require_healthy_storage_and_confirmed_absence() -> Result<()> {
        let root = std::env::temp_dir().join(format!("storage-health-{}", random_suffix()));
        let hot = root.join("recordings");
        let cold = root.join("cold");
        fs::create_dir_all(&root)?;
        let db = NinjaDatabase::open(root.join("catalog.db"))?;
        for id in ["missing", "archived", "present"] {
            db.insert_recording(&recording(id))?;
        }
        let prune = || prune_missing_recordings(&db, &root, Some(&cold));
        assert_eq!(prune_missing_recordings(&db, &root, None)?, 0);
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 0);
        fs::create_dir(&hot)?;
        assert_eq!(prune()?, 0);
        fs::write(hot.join("cam"), b"not a directory")?;
        assert_eq!(prune()?, 0);
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 0);
        assert_eq!(db.query_recordings("cam", 900.0, 1100.0)?.len(), 3);
        fs::remove_file(hot.join("cam"))?;
        fs::create_dir(hot.join("cam"))?;
        fs::remove_dir(&cold)?;
        // Migration creates cold_dir even when its volume is absent.
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 0);
        assert_eq!(prune()?, 0);
        assert_eq!(db.query_recordings("cam", 900.0, 1100.0)?.len(), 3);
        fs::write(hot.join("cam/present.mp4"), b"segment")?;
        fs::remove_dir(&cold)?;
        assert_eq!(prune()?, 0);
        fs::create_dir_all(cold.join("cam"))?;
        fs::write(cold.join("cam/archived.mp4"), b"segment")?;
        assert_eq!(prune()?, 1);
        assert_eq!(prune()?, 0);
        let rows = db.query_recordings("cam", 900.0, 1100.0)?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.id != "missing"));
        db.insert_recording(&recording("missing"))?;
        assert_eq!(migrate_hot_segments_to_cold(&db, &root, &cold, 2000.0)?, 1);
        let rows = db.query_recordings("cam", 900.0, 1100.0)?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.id != "missing"));
        drop(db);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
