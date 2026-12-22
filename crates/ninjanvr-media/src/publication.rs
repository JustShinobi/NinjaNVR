//! The staging entry owns the bytes until SQLite accepts the recording. Publish
//! a second name (or an exclusive copy across filesystems), then unlink staging.
//! On rejection, withdraw only the new name. The next staging sweep retries
//! the original retention decision even after the activity ledger has expired.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ninjanvr_db::{NinjaDatabase, RecordingRow};
use tracing::warn;

use super::{create_new_file_nofollow, open_regular_file_nofollow};

pub(super) fn retry_timing(path: &Path) -> Option<(f64, f64)> {
    let (start, duration, _) = parse_pending(path)?;
    Some((start, duration))
}

fn parse_pending(path: &Path) -> Option<(f64, f64, &str)> {
    let name = path.file_stem()?.to_str()?.strip_prefix(".pending_")?;
    let mut fields = name.split('_');
    let start = fields.next()?.parse::<f64>().ok()?;
    let duration = fields.next()?.parse::<f64>().ok()?;
    let nonce = fields.next()?;
    (start.is_finite()
        && start > 0.0
        && (0.5..=60.0).contains(&duration)
        && nonce.len() == 32
        && nonce.bytes().all(|b| b.is_ascii_hexdigit())
        && fields.next().is_none())
    .then_some((start, duration, nonce))
}

fn withdraw(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        warn!(
            "Failed to withdraw unpublished segment {}: {err}",
            path.display()
        );
    }
}

#[derive(Debug)]
pub(super) struct InsertRejected;

impl std::fmt::Display for InsertRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("recording insert failed, segment retained in staging")
    }
}

pub(super) fn occupied(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn verify(actual: &fs::Metadata, expected: &fs::Metadata) -> io::Result<()> {
    if !actual.is_file() || actual.len() != expected.len() {
        return Err(io::Error::other("staged file changed after probe"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
            return Err(io::Error::other("staged inode changed after probe"));
        }
    }
    Ok(())
}

pub(super) struct Pending<'a> {
    path: PathBuf,
    expected: &'a fs::Metadata,
    pub id: String,
}

impl<'a> Pending<'a> {
    // Assign the durable retry identity before exposing any destination.
    // Even if both cleanup operations fail, the next sweep checks this ID.
    pub fn prepare(
        staged: &Path,
        expected: &'a fs::Metadata,
        start: f64,
        duration: f64,
    ) -> Result<Self> {
        verify(&fs::symlink_metadata(staged)?, expected)?;
        let (path, nonce) = if let Some((_, _, nonce)) = parse_pending(staged) {
            (staged.to_owned(), nonce.to_owned())
        } else {
            let nonce = format!("{:032x}", rand::random::<u128>());
            let pending = staged.with_file_name(format!(".pending_{start}_{duration}_{nonce}.mp4"));
            fs::rename(staged, &pending)?;
            (pending, nonce)
        };
        Ok(Self {
            path,
            expected,
            id: format!("{start:.1}-{nonce}"),
        })
    }

    pub fn finish(&self) -> Result<()> {
        self.finish_with(|path| fs::remove_file(path))
    }

    fn finish_with(&self, remove: impl FnOnce(&Path) -> io::Result<()>) -> Result<()> {
        match remove(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => {
                warn!("Deferring cleanup of committed segment: {err}");
                fs::rename(&self.path, self.path.with_extension("committed"))
                    .context("failed to retire committed staging name")
            }
        }
    }

    pub fn publish(
        &self,
        db: &NinjaDatabase,
        destination: &Path,
        row: &RecordingRow,
    ) -> Result<()> {
        verify(&fs::symlink_metadata(&self.path)?, self.expected)?;
        match fs::hard_link(&self.path, destination) {
            Ok(()) => {
                // A swap between lstat and link must never reach the catalog.
                if let Err(err) =
                    fs::symlink_metadata(destination).and_then(|m| verify(&m, self.expected))
                {
                    withdraw(destination);
                    return Err(err.into());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(err.into()),
            Err(_) => {
                let (mut source, meta) = open_regular_file_nofollow(&self.path)?;
                verify(&meta, self.expected)?;
                let mut target = create_new_file_nofollow(destination)?;
                let copied = io::copy(&mut source, &mut target).and_then(|n| {
                    if n != meta.len() {
                        return Err(io::Error::other("incomplete segment copy"));
                    }
                    target.sync_all()
                });
                if let Err(err) = copied {
                    drop(target);
                    withdraw(destination);
                    return Err(err.into());
                }
            }
        }
        if let Err(err) = db.insert_recording(row) {
            withdraw(destination);
            return Err(err).context(InsertRejected);
        }
        self.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TempPathGuard, random_suffix};

    #[test]
    fn committed_staging_cleanup_accepts_missing_and_retires_failed_unlink() -> Result<()> {
        let path = std::env::temp_dir().join(format!("cleanup-{}.mp4", random_suffix()));
        let _original = TempPathGuard(path.clone());
        fs::write(&path, b"data")?;
        let metadata = fs::symlink_metadata(&path)?;
        let pending = Pending::prepare(&path, &metadata, 100.0, 9.0)?;
        let _cleanup = TempPathGuard(pending.path.clone());
        let retired = pending.path.with_extension("committed");
        let _retired = TempPathGuard(retired.clone());
        pending.finish_with(|_| Err(io::ErrorKind::PermissionDenied.into()))?;
        assert!(!occupied(&pending.path)?);
        assert_eq!(fs::read(retired)?, b"data");
        pending.finish()?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn publish_rejects_swapped_inode_and_symlink_and_detects_dangling_collision() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("nofollow-{}", random_suffix()));
        fs::create_dir(&root)?;
        let db = NinjaDatabase::open(root.join("catalog.db"))?;
        let path = root.join("staged.mp4");
        let destination = root.join("final.mp4");
        fs::write(&path, b"real")?;
        let metadata = fs::symlink_metadata(&path)?;
        let pending = Pending::prepare(&path, &metadata, 100.0, 9.0)?;
        let row = RecordingRow {
            id: pending.id.clone(),
            camera: "cam".into(),
            path: "final.mp4".into(),
            start_time: 100.0,
            end_time: 109.0,
            duration: 9.0,
            motion: 0,
            objects: 0,
            dbfs: 0,
            segment_size: 1.0,
            regions: 0,
            motion_heatmap: None,
        };
        fs::rename(&pending.path, &path)?;
        fs::write(&pending.path, b"fake")?;
        assert!(pending.publish(&db, &destination, &row).is_err());
        fs::remove_file(&pending.path)?;
        symlink(&path, &pending.path)?;
        assert!(pending.publish(&db, &destination, &row).is_err());
        assert!(!occupied(&destination)?);
        assert!(!db.recording_exists(&row.id, "cam")?);
        symlink(root.join("missing"), &destination)?;
        assert!(occupied(&destination)?);
        assert_eq!(fs::read(path)?, b"real");
        drop(db);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
