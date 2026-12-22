//! The staging entry owns the bytes until SQLite accepts the recording. Publish
//! a second name (or an exclusive copy across filesystems), then unlink staging.
//! On rejection, withdraw only the new name. The next staging sweep retries
//! the original retention decision even after the activity ledger has expired.
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use ninjanvr_db::{NinjaDatabase, RecordingRow};
use tracing::warn;

use super::{create_new_file_nofollow, open_regular_file_nofollow};

pub(super) fn retry_timing(path: &Path) -> Option<(f64, f64)> {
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
    .then_some((start, duration))
}

fn withdraw(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        warn!(
            "Failed to withdraw unpublished segment {}: {err}",
            path.display()
        );
    }
}

pub(super) fn publish(
    db: &NinjaDatabase,
    staged: &Path,
    destination: &Path,
    row: &RecordingRow,
) -> Result<()> {
    if let Err(err) = fs::hard_link(staged, destination) {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(err.into());
        }
        let (mut source, meta) = open_regular_file_nofollow(staged)?;
        let mut target = create_new_file_nofollow(destination)?;
        let copied = std::io::copy(&mut source, &mut target).and_then(|n| {
            if n != meta.len() {
                return Err(std::io::Error::other("incomplete segment copy"));
            }
            target.sync_all()
        });
        if let Err(err) = copied {
            drop(target);
            withdraw(destination);
            return Err(err.into());
        }
    }
    if let Err(err) = db.insert_recording(row) {
        withdraw(destination);
        if retry_timing(staged).is_none() {
            let pending = staged.with_file_name(format!(
                ".pending_{}_{}_{:032x}.mp4",
                row.start_time,
                row.duration,
                rand::random::<u128>()
            ));
            if let Err(rename_err) = fs::rename(staged, pending) {
                warn!("Keeping original staged segment after retry rename failed: {rename_err}");
            }
        }
        return Err(err).context("recording insert failed, segment retained in staging");
    }
    fs::remove_file(staged).context("recording inserted but staging unlink failed")
}
