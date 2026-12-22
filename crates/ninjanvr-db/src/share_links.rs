//! Guest share-link persistence (`share_link` table).
//!
//! Serving checks are fail-closed: non-finite timestamps are rejected before
//! any SQL runs, and rows whose `revoked` or `expires_at` columns carry a
//! non-numeric SQLite storage class (legacy or corrupted rows) are treated as
//! inactive. The view limit (`access_count` / `max_views`, with the same
//! storage-class guard) is enforced by `record_share_link_access`,
//! `has_active_share_links_for_target`, and the cleanup-target listing;
//! `is_share_link_active`, `touch_share_link_last_accessed`, and
//! `has_recently_accessed_share_links_for_target` check only revocation and
//! expiry so an already-granted playback session can finish.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{DbValidationError, NinjaDatabase, value_to_f64};

impl NinjaDatabase {
    fn map_share_link_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
        Ok(json!({
            "id": r.get::<_, String>(0)?,
            "kind": r.get::<_, String>(1)?,
            "target_id": r.get::<_, String>(2)?,
            "camera": r.get::<_, Option<String>>(3).ok().flatten(),
            "created_by": r.get::<_, String>(4)?,
            "created_at": value_to_f64(&r.get_ref(5)?).unwrap_or(0.0),
            "expires_at": value_to_f64(&r.get_ref(6)?).unwrap_or(0.0),
            "revoked": r.get::<_, i64>(7).unwrap_or(1) != 0,
            "access_count": r.get::<_, i64>(8).unwrap_or(0),
            "last_accessed_at": value_to_f64(&r.get_ref(9)?),
            "max_views": r.get::<_, Option<i64>>(10).ok().flatten(),
        }))
    }

    // Direct SQL column mapping for share_links row insertion
    #[expect(clippy::too_many_arguments)]
    pub fn insert_share_link(
        &self,
        id: &str,
        kind: &str,
        target_id: &str,
        camera: Option<&str>,
        created_by: &str,
        created_at: f64,
        expires_at: f64,
    ) -> Result<Value> {
        self.insert_share_link_with_options(
            id, kind, target_id, camera, created_by, created_at, expires_at, None,
        )
    }

    // Direct SQL column mapping for share_links row insertion with optional max_views
    #[expect(clippy::too_many_arguments)]
    pub fn insert_share_link_with_options(
        &self,
        id: &str,
        kind: &str,
        target_id: &str,
        camera: Option<&str>,
        created_by: &str,
        created_at: f64,
        expires_at: f64,
        max_views: Option<u64>,
    ) -> Result<Value> {
        if !created_at.is_finite() || !expires_at.is_finite() {
            return Err(DbValidationError::NonFiniteShareTimestamps.into());
        }
        let max_views_i64 = max_views.map(|v| v.min(i64::MAX as u64) as i64);
        let conn = self.lock_conn();
        conn.execute(
            r#"
            INSERT OR REPLACE INTO share_link (
                id, kind, target_id, camera, created_by, created_at, expires_at,
                revoked, access_count, last_accessed_at, max_views
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, NULL, ?8)
            "#,
            params![
                id,
                kind,
                target_id,
                camera,
                created_by,
                created_at,
                expires_at,
                max_views_i64
            ],
        )?;
        Ok(json!({
            "id": id,
            "kind": kind,
            "target_id": target_id,
            "camera": camera,
            "created_by": created_by,
            "created_at": created_at,
            "expires_at": expires_at,
            "revoked": false,
            "access_count": 0,
            "last_accessed_at": Value::Null,
            "max_views": max_views_i64
        }))
    }

    pub fn get_share_link(&self, id: &str) -> Result<Option<Value>> {
        let conn = self.read_conn();
        let row = conn
            .query_row(
                r#"
                SELECT id, kind, target_id, camera, created_by, created_at, expires_at,
                       revoked, access_count, last_accessed_at, max_views
                FROM share_link
                WHERE id = ?1
                "#,
                params![id],
                Self::map_share_link_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_share_links(&self) -> Result<Vec<Value>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            r#"
            SELECT id, kind, target_id, camera, created_by, created_at, expires_at,
                   revoked, access_count, last_accessed_at, max_views
            FROM share_link
            ORDER BY created_at DESC
            LIMIT 500
            "#,
        )?;
        let rows = stmt.query_map([], Self::map_share_link_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_share_link_access(&self, id: &str, accessed_at: f64) -> Result<bool> {
        if !accessed_at.is_finite() {
            return Ok(false);
        }
        let conn = self.lock_conn();
        let updated = conn.execute(
            r#"
            UPDATE share_link
            SET access_count = access_count + 1,
                -- Requests can finish out of order. Preserve the playback grace window.
                last_accessed_at = CASE
                    WHEN typeof(last_accessed_at) NOT IN ('real', 'integer')
                      OR last_accessed_at >= 1.0e300
                      OR last_accessed_at < ?2 THEN ?2
                    ELSE last_accessed_at
                END
            WHERE id = ?1
              AND typeof(revoked) = 'integer' AND revoked = 0
              AND typeof(expires_at) IN ('real', 'integer') AND expires_at < 1.0e300 AND expires_at > ?2
              AND typeof(access_count) = 'integer' AND access_count >= 0
              AND (max_views IS NULL OR (typeof(max_views) = 'integer' AND max_views > 0 AND access_count < max_views))
            "#,
            params![id, accessed_at],
        )?;
        Ok(updated > 0)
    }

    pub fn touch_share_link_last_accessed(&self, id: &str, accessed_at: f64) -> Result<bool> {
        if !accessed_at.is_finite() {
            return Ok(false);
        }
        let conn = self.lock_conn();
        let updated = conn.execute(
            r#"
            UPDATE share_link
            SET last_accessed_at = CASE
                WHEN typeof(last_accessed_at) NOT IN ('real', 'integer')
                  OR last_accessed_at >= 1.0e300
                  OR last_accessed_at < ?2 THEN ?2
                ELSE last_accessed_at
            END
            WHERE id = ?1
              AND typeof(revoked) = 'integer' AND revoked = 0
              AND typeof(expires_at) IN ('real', 'integer') AND expires_at < 1.0e300 AND expires_at > ?2
            "#,
            params![id, accessed_at],
        )?;
        Ok(updated > 0)
    }

    pub fn prune_expired_share_links(&self, before_ts: f64) -> Result<usize> {
        if !before_ts.is_finite() {
            return Ok(0);
        }
        let conn = self.lock_conn();
        let deleted = conn.execute(
            "DELETE FROM share_link WHERE expires_at <= ?1",
            params![before_ts],
        )?;
        Ok(deleted)
    }

    pub fn list_expired_or_revoked_share_link_targets(
        &self,
        before_ts: f64,
    ) -> Result<Vec<String>> {
        if !before_ts.is_finite() {
            return Ok(Vec::new());
        }
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            r#"
            SELECT DISTINCT target_id
            FROM share_link
            WHERE typeof(revoked) != 'integer'
               OR revoked != 0
               OR typeof(expires_at) NOT IN ('real', 'integer')
               OR expires_at >= 1.0e300
               OR expires_at <= ?1
               OR typeof(access_count) != 'integer'
               OR access_count < 0
               OR (
                 max_views IS NOT NULL
                 AND (typeof(max_views) != 'integer' OR max_views <= 0 OR access_count >= max_views)
               )
            LIMIT 5000
            "#,
        )?;
        let rows = stmt.query_map(params![before_ts], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn has_active_share_links_for_target(&self, target_id: &str, now_ts: f64) -> Result<bool> {
        if !now_ts.is_finite() {
            return Ok(false);
        }
        let conn = self.read_conn();
        let count: i64 = conn.query_row(
            r#"
            SELECT COUNT(*)
            FROM share_link
            WHERE target_id = ?1
              AND typeof(revoked) = 'integer' AND revoked = 0
              AND typeof(expires_at) IN ('real', 'integer') AND expires_at < 1.0e300 AND expires_at > ?2
              AND typeof(access_count) = 'integer' AND access_count >= 0
              AND (max_views IS NULL OR (typeof(max_views) = 'integer' AND max_views > 0 AND access_count < max_views))
            "#,
            params![target_id, now_ts],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn has_recently_accessed_share_links_for_target(
        &self,
        target_id: &str,
        now_ts: f64,
        grace_sec: f64,
    ) -> Result<bool> {
        if !now_ts.is_finite() || !grace_sec.is_finite() || grace_sec <= 0.0 {
            return Ok(false);
        }
        let conn = self.read_conn();
        let count: i64 = conn.query_row(
            r#"
            SELECT COUNT(*)
            FROM share_link
            WHERE target_id = ?1
              AND typeof(revoked) = 'integer' AND revoked = 0
              AND typeof(expires_at) IN ('real', 'integer') AND expires_at < 1.0e300 AND expires_at > ?2
              AND typeof(last_accessed_at) IN ('real', 'integer') AND last_accessed_at < 1.0e300
              AND last_accessed_at + ?3 > ?2
            "#,
            params![target_id, now_ts, grace_sec],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn revoke_share_link(&self, id: &str) -> Result<bool> {
        let conn = self.lock_conn();
        let updated = conn.execute(
            "UPDATE share_link SET revoked = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(updated > 0)
    }

    pub fn revoke_share_links_for_target(
        &self,
        kind: Option<&str>,
        target_id: &str,
    ) -> Result<usize> {
        let conn = self.lock_conn();
        let updated = match kind {
            Some(k) => conn.execute(
                "UPDATE share_link SET revoked = 1 WHERE kind = ?1 AND target_id = ?2",
                params![k, target_id],
            )?,
            None => conn.execute(
                "UPDATE share_link SET revoked = 1 WHERE target_id = ?1",
                params![target_id],
            )?,
        };
        Ok(updated)
    }

    pub fn revoke_share_links_by_creator(&self, created_by: &str) -> Result<usize> {
        let trimmed = created_by.trim();
        let base = if trimmed
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ext:"))
        {
            trimmed[4..].trim()
        } else {
            trimmed
        };
        let ext_creator = format!("ext:{base}");
        let conn = self.lock_conn();
        let updated = conn.execute(
            "UPDATE share_link SET revoked = 1 WHERE created_by = ?1 COLLATE NOCASE OR created_by = ?2 COLLATE NOCASE",
            params![base, ext_creator],
        )?;
        Ok(updated)
    }

    pub fn is_share_link_revoked(&self, id: &str) -> Result<bool> {
        let conn = self.read_conn();
        let revoked: Option<i64> = conn
            .query_row(
                "SELECT revoked FROM share_link WHERE id = ?1",
                params![id],
                |r| Ok(r.get::<_, i64>(0).unwrap_or(1)),
            )
            .optional()?;
        Ok(revoked.unwrap_or(0) != 0)
    }

    pub fn is_share_link_active(&self, id: &str, now_ts: f64) -> Result<bool> {
        if !now_ts.is_finite() {
            return Ok(false);
        }
        let conn = self.read_conn();
        let count: i64 = conn.query_row(
            r#"
            SELECT COUNT(*)
            FROM share_link
            WHERE id = ?1
              AND typeof(revoked) = 'integer' AND revoked = 0
              AND typeof(expires_at) IN ('real', 'integer') AND expires_at < 1.0e300 AND expires_at > ?2
            "#,
            params![id, now_ts],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_000.0;

    fn mem_db() -> NinjaDatabase {
        NinjaDatabase::open(":memory:").unwrap()
    }

    fn insert(db: &NinjaDatabase, id: &str, target: &str, expires_at: f64, max_views: Option<u64>) {
        db.insert_share_link_with_options(
            id, "export", target, None, "operator", NOW, expires_at, max_views,
        )
        .unwrap();
    }

    fn row_count(db: &NinjaDatabase) -> i64 {
        db.with_read_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM share_link", [], |r| r.get(0))?))
            .unwrap()
    }

    /// Removes the database file and its WAL/SHM sidecars when the test ends,
    /// including on panic, so failed runs do not leak files into the temp dir.
    struct TempDbPath(std::path::PathBuf);

    impl Drop for TempDbPath {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut p = self.0.clone().into_os_string();
                p.push(suffix);
                let _ = std::fs::remove_file(p);
            }
        }
    }

    #[test]
    fn non_finite_insert_timestamps_return_typed_error_and_persist_nothing() {
        let db = mem_db();
        for (created_at, expires_at) in [
            (f64::NAN, NOW + 10.0),
            (NOW, f64::NAN),
            (f64::INFINITY, NOW + 10.0),
            (NOW, f64::NEG_INFINITY),
        ] {
            let err = db
                .insert_share_link("sl_bad", "export", "t", None, "op", created_at, expires_at)
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<DbValidationError>(),
                Some(&DbValidationError::NonFiniteShareTimestamps)
            );
        }
        assert_eq!(row_count(&db), 0);
        assert!(db.get_share_link("sl_bad").unwrap().is_none());
    }

    #[test]
    fn max_views_above_i64_range_is_clamped_instead_of_wrapping_negative() {
        let db = mem_db();
        let created = db
            .insert_share_link_with_options(
                "sl_huge",
                "export",
                "t",
                None,
                "op",
                NOW,
                NOW + 60.0,
                Some(u64::MAX),
            )
            .unwrap();
        assert_eq!(created["max_views"], i64::MAX);
        assert_eq!(
            db.get_share_link("sl_huge").unwrap().unwrap()["max_views"],
            i64::MAX
        );
        // A wrapped (negative) max_views would make the link permanently exhausted.
        assert!(db.record_share_link_access("sl_huge", NOW + 1.0).unwrap());
        assert!(
            db.has_active_share_links_for_target("t", NOW + 1.0)
                .unwrap()
        );
    }

    #[test]
    fn zero_max_views_link_is_never_servable_and_is_reported_as_cleanup_target() {
        let db = mem_db();
        insert(&db, "sl_zero", "t_zero", NOW + 60.0, Some(0));
        assert!(!db.record_share_link_access("sl_zero", NOW + 1.0).unwrap());
        assert!(
            !db.has_active_share_links_for_target("t_zero", NOW + 1.0)
                .unwrap()
        );
        assert_eq!(
            db.list_expired_or_revoked_share_link_targets(NOW + 1.0)
                .unwrap(),
            vec!["t_zero".to_string()]
        );
        assert_eq!(
            db.get_share_link("sl_zero").unwrap().unwrap()["access_count"],
            0
        );
    }

    #[test]
    fn max_views_exhausts_exactly_at_the_limit_without_overcounting() {
        let db = mem_db();
        insert(&db, "sl_three", "t_three", NOW + 60.0, Some(3));
        for i in 1..=3 {
            assert!(
                db.record_share_link_access("sl_three", NOW + f64::from(i))
                    .unwrap()
            );
        }
        for i in 4..=6 {
            assert!(
                !db.record_share_link_access("sl_three", NOW + f64::from(i))
                    .unwrap()
            );
        }
        let row = db.get_share_link("sl_three").unwrap().unwrap();
        assert_eq!(row["access_count"], 3);
        // Rejected accesses must not move last_accessed_at either.
        assert_eq!(row["last_accessed_at"], NOW + 3.0);
        assert!(
            !db.has_active_share_links_for_target("t_three", NOW + 7.0)
                .unwrap()
        );
        assert!(
            db.list_expired_or_revoked_share_link_targets(NOW + 7.0)
                .unwrap()
                .contains(&"t_three".to_string())
        );
    }

    #[test]
    fn expiry_boundary_is_exclusive_for_serving_and_inclusive_for_pruning() {
        let db = mem_db();
        let exp = NOW + 30.0;
        insert(&db, "sl_edge", "t_edge", exp, None);

        // One ULP before expiry the link is still live.
        let just_before = f64::from_bits(exp.to_bits() - 1);
        assert!(db.is_share_link_active("sl_edge", just_before).unwrap());

        // At exactly `expires_at` every serving path treats the link as expired.
        assert!(!db.is_share_link_active("sl_edge", exp).unwrap());
        assert!(!db.has_active_share_links_for_target("t_edge", exp).unwrap());
        assert!(!db.record_share_link_access("sl_edge", exp).unwrap());
        assert!(!db.touch_share_link_last_accessed("sl_edge", exp).unwrap());
        assert_eq!(
            db.list_expired_or_revoked_share_link_targets(exp).unwrap(),
            vec!["t_edge".to_string()]
        );

        // Pruning just before expiry keeps the row; pruning at expiry removes it.
        assert_eq!(db.prune_expired_share_links(just_before).unwrap(), 0);
        assert_eq!(db.prune_expired_share_links(exp).unwrap(), 1);
        assert!(db.get_share_link("sl_edge").unwrap().is_none());
    }

    #[test]
    fn non_finite_query_timestamps_fail_closed_without_touching_rows() {
        let db = mem_db();
        insert(&db, "sl_live", "t_live", NOW + 60.0, Some(5));
        for ts in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!db.is_share_link_active("sl_live", ts).unwrap());
            assert!(!db.has_active_share_links_for_target("t_live", ts).unwrap());
            assert!(!db.record_share_link_access("sl_live", ts).unwrap());
            assert!(!db.touch_share_link_last_accessed("sl_live", ts).unwrap());
            assert!(
                !db.has_recently_accessed_share_links_for_target("t_live", ts, 60.0)
                    .unwrap()
            );
            assert!(
                db.list_expired_or_revoked_share_link_targets(ts)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(db.prune_expired_share_links(ts).unwrap(), 0);
        }
        let row = db.get_share_link("sl_live").unwrap().unwrap();
        assert_eq!(row["access_count"], 0);
        assert!(row["last_accessed_at"].is_null());
        assert_eq!(row_count(&db), 1);
    }

    #[test]
    fn grace_window_rejects_non_positive_or_non_finite_durations() {
        let db = mem_db();
        insert(&db, "sl_g", "t_g", NOW + 600.0, None);
        assert!(
            db.touch_share_link_last_accessed("sl_g", NOW + 10.0)
                .unwrap()
        );
        for grace in [0.0, -0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                !db.has_recently_accessed_share_links_for_target("t_g", NOW + 11.0, grace)
                    .unwrap(),
                "grace {grace} must not keep the target alive"
            );
        }
        assert!(
            db.has_recently_accessed_share_links_for_target("t_g", NOW + 11.0, 5.0)
                .unwrap()
        );
        // The grace window is exclusive at its upper edge.
        assert!(
            !db.has_recently_accessed_share_links_for_target("t_g", NOW + 15.0, 5.0)
                .unwrap()
        );
    }

    #[test]
    fn out_of_order_views_preserve_playback_grace_after_exhaustion() -> Result<()> {
        let db = mem_db();
        insert(&db, "sl_late", "clip", NOW + 1800.0, Some(2));

        // The earlier request finishes last and consumes the remaining view.
        assert!(db.record_share_link_access("sl_late", NOW + 20.0)?);
        assert!(db.record_share_link_access("sl_late", NOW + 10.0)?);
        assert!(!db.record_share_link_access("sl_late", NOW + 30.0)?);
        let row = db.get_share_link("sl_late")?.unwrap();
        assert_eq!(row["access_count"], 2);
        assert_eq!(row["last_accessed_at"], NOW + 20.0);

        assert!(!db.has_active_share_links_for_target("clip", NOW + 910.0)?);
        assert!(db.has_recently_accessed_share_links_for_target("clip", NOW + 910.0, 900.0)?);
        assert!(!db.has_recently_accessed_share_links_for_target("clip", NOW + 920.0, 900.0)?);
        Ok(())
    }

    #[test]
    fn touch_is_monotonic_and_does_not_consume_views() {
        let db = mem_db();
        insert(&db, "sl_t", "t_t", NOW + 600.0, Some(1));
        assert!(
            db.touch_share_link_last_accessed("sl_t", NOW + 50.0)
                .unwrap()
        );
        // An out-of-order (older) touch still matches the row but must not rewind the clock.
        assert!(
            db.touch_share_link_last_accessed("sl_t", NOW + 20.0)
                .unwrap()
        );
        let row = db.get_share_link("sl_t").unwrap().unwrap();
        assert_eq!(row["last_accessed_at"], NOW + 50.0);
        assert_eq!(row["access_count"], 0);
        // The single view is still available after touches.
        assert!(db.record_share_link_access("sl_t", NOW + 60.0).unwrap());
        assert!(!db.record_share_link_access("sl_t", NOW + 61.0).unwrap());
    }

    #[test]
    fn numeric_text_bound_by_external_writers_is_coerced_by_column_affinity() {
        let db = mem_db();
        // Writers that bind values as TEXT (manual SQL, import tools) rely on
        // REAL/INTEGER column affinity converting well-formed numerals on write,
        // so these rows must stay servable.
        db.execute_batch(
            "INSERT INTO share_link (id, kind, target_id, created_by, created_at, expires_at, revoked, access_count, max_views)
             VALUES ('sl_legacy', 'event', 't_legacy', 'op', '1000', '5000', '0', '1', '3');",
        )
        .unwrap();
        let types: (String, String, String, String) = db
            .with_read_conn(|c| {
                Ok(c.query_row(
                    "SELECT typeof(expires_at), typeof(revoked), typeof(access_count), typeof(max_views)
                     FROM share_link WHERE id = 'sl_legacy'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            types,
            (
                "real".to_string(),
                "integer".to_string(),
                "integer".to_string(),
                "integer".to_string()
            )
        );
        assert!(db.is_share_link_active("sl_legacy", NOW).unwrap());
        assert!(!db.is_share_link_revoked("sl_legacy").unwrap());
        assert!(db.record_share_link_access("sl_legacy", NOW).unwrap());
        assert_eq!(
            db.get_share_link("sl_legacy").unwrap().unwrap()["access_count"],
            2
        );
    }

    #[test]
    fn overflowing_real_literal_is_stored_as_infinity_and_treated_as_inactive() {
        let db = mem_db();
        insert(&db, "sl_inf", "t_inf", NOW + 60.0, None);
        // SQLite parses 1e999 as +Inf; a "never expires" sentinel must not bypass expiry.
        db.execute_batch("UPDATE share_link SET expires_at = 1e999 WHERE id = 'sl_inf';")
            .unwrap();
        assert!(!db.is_share_link_active("sl_inf", NOW).unwrap());
        assert!(!db.record_share_link_access("sl_inf", NOW).unwrap());
        assert!(!db.has_active_share_links_for_target("t_inf", NOW).unwrap());
        assert_eq!(
            db.list_expired_or_revoked_share_link_targets(NOW).unwrap(),
            vec!["t_inf".to_string()]
        );
    }

    #[test]
    fn sql_metacharacters_in_ids_are_bound_literally() {
        let db = mem_db();
        insert(&db, "sl_1", "t_a", NOW + 60.0, None);
        insert(&db, "sl_2", "t_b", NOW + 60.0, None);
        for hostile in ["sl_%", "sl__", "%", "' OR '1'='1", "sl_1' --", "sl_1\0"] {
            assert!(db.get_share_link(hostile).unwrap().is_none(), "{hostile:?}");
            assert!(!db.revoke_share_link(hostile).unwrap(), "{hostile:?}");
            assert!(
                !db.is_share_link_active(hostile, NOW).unwrap(),
                "{hostile:?}"
            );
            assert_eq!(db.revoke_share_links_for_target(None, hostile).unwrap(), 0);
        }
        assert!(db.is_share_link_active("sl_1", NOW).unwrap());
        assert!(db.is_share_link_active("sl_2", NOW).unwrap());
    }

    #[test]
    fn revoke_by_creator_with_blank_or_prefix_only_input_does_not_hit_real_creators() {
        let db = mem_db();
        for (id, creator) in [("sl_a", "alice"), ("sl_b", "ext:alice"), ("sl_c", "bob")] {
            db.insert_share_link(id, "event", "t", None, creator, NOW, NOW + 60.0)
                .unwrap();
        }
        for blank in ["", "   ", "ext:", "EXT:  ", "  ExT:"] {
            assert_eq!(
                db.revoke_share_links_by_creator(blank).unwrap(),
                0,
                "{blank:?}"
            );
        }
        assert_eq!(db.revoke_share_links_by_creator("  EXT:Alice ").unwrap(), 2);
        assert!(db.is_share_link_revoked("sl_a").unwrap());
        assert!(db.is_share_link_revoked("sl_b").unwrap());
        assert!(!db.is_share_link_revoked("sl_c").unwrap());
    }

    #[test]
    fn missing_link_is_not_revoked_but_non_integer_revoked_column_fails_closed() {
        let db = mem_db();
        assert!(!db.is_share_link_revoked("sl_missing").unwrap());
        insert(&db, "sl_blob", "t_blob", NOW + 60.0, None);
        // A BLOB cannot be coerced by INTEGER affinity, so it survives as a
        // non-integer storage class, like rows written by pre-schema clients.
        db.execute_batch("UPDATE share_link SET revoked = x'00' WHERE id = 'sl_blob';")
            .unwrap();
        assert!(db.is_share_link_revoked("sl_blob").unwrap());
        assert!(!db.is_share_link_active("sl_blob", NOW).unwrap());
        assert!(!db.record_share_link_access("sl_blob", NOW).unwrap());
        assert_eq!(
            db.get_share_link("sl_blob").unwrap().unwrap()["revoked"],
            true
        );
    }

    #[test]
    fn reinsert_with_same_id_resets_counters_and_revocation() {
        let db = mem_db();
        insert(&db, "sl_r", "t_r", NOW + 60.0, Some(1));
        assert!(db.record_share_link_access("sl_r", NOW + 1.0).unwrap());
        assert!(db.revoke_share_link("sl_r").unwrap());
        insert(&db, "sl_r", "t_r2", NOW + 120.0, Some(2));
        let row = db.get_share_link("sl_r").unwrap().unwrap();
        assert_eq!(row["target_id"], "t_r2");
        assert_eq!(row["revoked"], false);
        assert_eq!(row["access_count"], 0);
        assert!(row["last_accessed_at"].is_null());
        assert_eq!(row_count(&db), 1);
    }

    #[test]
    fn file_backed_read_pool_observes_writes_from_the_writer_connection() {
        let path = TempDbPath(std::env::temp_dir().join(format!(
            "ninjanvr_share_links_pool_{}.db",
            rand::random::<u64>()
        )));
        let db = NinjaDatabase::open(&path.0).unwrap();
        assert!(db.read_pool_size() > 0);

        // Check out every pooled WAL reader at once (the pool is LIFO, so
        // sequential public calls would keep reusing a single connection) and
        // assert each one observes the state committed by the writer.
        let assert_all_readers_see = |access_count: i64, revoked: i64| {
            let readers: Vec<_> = (0..db.read_pool_size()).map(|_| db.read_conn()).collect();
            for reader in &readers {
                let row: (i64, i64) = reader
                    .query_row(
                        "SELECT access_count, revoked FROM share_link WHERE id = 'sl_p'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(row, (access_count, revoked));
            }
        };

        insert(&db, "sl_p", "t_p", NOW + 60.0, Some(2));
        assert_all_readers_see(0, 0);
        assert!(db.is_share_link_active("sl_p", NOW).unwrap());

        assert!(db.record_share_link_access("sl_p", NOW + 1.0).unwrap());
        assert!(db.record_share_link_access("sl_p", NOW + 2.0).unwrap());
        assert_all_readers_see(2, 0);
        assert!(
            !db.has_active_share_links_for_target("t_p", NOW + 3.0)
                .unwrap()
        );

        assert!(db.revoke_share_link("sl_p").unwrap());
        assert_all_readers_see(2, 1);
        assert!(db.is_share_link_revoked("sl_p").unwrap());
    }
}
