#![forbid(unsafe_code)]
//! Deepened Face Identity Gallery & Sub-Label Catalog (`FaceIdentityCatalog`).
//!
//! ## Design-It-Twice Comparison (`/codebase-design`)
//!
//! - **Design A — Unified `FaceIdentityCatalog` Service + Pure Coordinate Projection (Selected):**
//!   Encapsulates privacy-masked 112x112 RGB face square extraction (`crop_event_face_square_from_bytes`,
//!   `load_event_face_sample_bytes_sync`), persistent sample mirroring and cleanup under
//!   `media_dir/clips/faces/<profile>/` (`mirror_face_sample_to_clips`,
//!   `remove_face_profile_from_clips_mirror`), historical person-event cosine similarity backfill
//!   (`backfill_face_gallery_events`), and camera-scoped profile/sub-label queries behind an
//!   `AppState`-owned `FaceIdentityCatalog`. All high-level mutations (`enroll_profile`,
//!   `delete_profile`, `assign_event_sub_label`, `list_scoped_profiles`) accept narrow
//!   `(db, detector, media_dir)` references so unit tests execute deterministically without
//!   spinning up HTTP servers.
//! - **Design B — Inline Handler Logic in `lib.rs` (Rejected):**
//!   Scatters coordinate projection, `clips/faces` mirror synchronization, and camera-scoped
//!   sub-label filtering across five HTTP route handlers in `lib.rs`, duplicating case-insensitive
//!   profile resolution and preventing isolated unit testing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Json, Response};
use axum_extra::extract::cookie::CookieJar;
use base64::Engine;
use ninjanvr_db::{EventFilter, NinjaDatabase};
use ninjanvr_infer::{AiDetectorEngine, EnrolledFaceProfile};
use ninjanvr_vision::PrivacyMaskPolicy;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dataset_catalog::{
    MAX_DATASET_SAMPLE_FILE_BYTES, event_uses_xywh_norm_boxes, extract_event_box_array,
};
use crate::face_service::{
    FaceBatchEnrollBody, FaceBatchItemOutcome, FaceBatchItemStatus, FaceBatchOutcome,
    FaceBatchPlan, FaceSampleSource, FaceServiceError, event_is_auto_assignable,
    parse_face_enrollment_request, placeholder_face_sample, plan_face_batch_assignment,
    resolve_auto_assignment,
};
use crate::media_redaction::MediaDeliveryGate;
use crate::{
    AppState, caller_can_mutate, decode_bounded_snapshot_rgb, effective_caller_allowed_cameras,
    ensure_clips_artifact_path, is_safe_id, read_bounded_non_symlink_bytes_sync, unix_now,
    verify_cookie_csrf_origin,
};

#[derive(Debug, Deserialize, Default)]
pub struct SubLabelBody {
    #[serde(alias = "subLabel")]
    pub sub_label: Option<String>,
    #[serde(default, alias = "subLabelScore", alias = "score")]
    pub sub_label_score: Option<f64>,
    #[serde(default, alias = "enrollFace")]
    pub enroll_face: Option<bool>,
}

/// Outcome of enrolling a face profile sample through [`FaceIdentityCatalog::enroll_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceEnrollmentOutcome {
    pub canonical_name: String,
    pub sample_count: usize,
    pub embedding_dim: usize,
    pub backfilled_events: usize,
    pub saved_path: PathBuf,
}

/// Outcome of deleting a face profile through [`FaceIdentityCatalog::delete_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceDeletionOutcome {
    pub canonical_name: String,
    pub deleted: bool,
    pub cleared_events: usize,
}

/// Outcome of assigning a sub-label to an event through [`FaceIdentityCatalog::assign_event_sub_label`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubLabelAssignmentOutcome {
    pub canonical_sub_label: Option<String>,
    pub updated: usize,
}

fn scope_face_cameras_filter(allowed: Option<&[String]>) -> Option<Vec<String>> {
    let allow_list = allowed?;
    if allow_list.iter().any(|a| a == "*") {
        return None;
    }
    let safe_allow: Vec<String> = allow_list
        .iter()
        .filter(|a| a.as_str() != "all")
        .cloned()
        .collect();
    Some(if safe_allow.is_empty() {
        vec!["__none__".to_string()]
    } else {
        safe_allow
    })
}

/// Projects a normalized event bounding box (`[x, y, w, h]` or `[x1, y1, x2, y2]`) into pixel
/// coordinates clamped within `(fw, fh)`.
pub fn norm_box_to_pixel_bbox(
    ev: &Value,
    raw: [f64; 4],
    fw: u32,
    fh: u32,
) -> Option<ninjanvr_vision::BoundingBox> {
    norm_box_to_pixel_bbox_in_crop(ev, raw, fw, fh, None)
}

/// Projects a full-frame normalized event bounding box (`[x, y, w, h]` or `[x1, y1, x2, y2]`)
/// into pixel coordinates of an image whose full-frame normalized sub-region is `norm_crop_xywh`
/// (`None` for full-frame images). Returns `None` when the box does not intersect the crop.
pub fn norm_box_to_pixel_bbox_in_crop(
    ev: &Value,
    raw: [f64; 4],
    fw: u32,
    fh: u32,
    norm_crop_xywh: Option<[f64; 4]>,
) -> Option<ninjanvr_vision::BoundingBox> {
    if fw == 0 || fh == 0 || !raw.iter().all(|v| v.is_finite()) || raw.iter().all(|&v| v <= 0.0) {
        return None;
    }
    let use_xywh = event_uses_xywh_norm_boxes(ev) || !(raw[2] > raw[0] && raw[3] > raw[1]);
    let (xmin_n, ymin_n, xmax_n, ymax_n) = if use_xywh {
        let x0 = raw[0].clamp(0.0, 1.0);
        let y0 = raw[1].clamp(0.0, 1.0);
        let w = raw[2].clamp(0.001, (1.0 - x0).max(0.001));
        let h = raw[3].clamp(0.001, (1.0 - y0).max(0.001));
        (x0, y0, (x0 + w).clamp(0.0, 1.0), (y0 + h).clamp(0.0, 1.0))
    } else {
        let x0 = raw[0].min(raw[2]).clamp(0.0, 1.0);
        let y0 = raw[1].min(raw[3]).clamp(0.0, 1.0);
        let x1 = raw[0].max(raw[2]).clamp(0.0, 1.0);
        let y1 = raw[1].max(raw[3]).clamp(0.0, 1.0);
        (x0, y0, x1, y1)
    };
    let (lx0, ly0, lx1, ly1) = match norm_crop_xywh {
        Some([rx, ry, rw, rh])
            if crate::media_redaction::is_valid_norm_crop_xywh([rx, ry, rw, rh]) =>
        {
            let x0 = ((xmin_n - rx) / rw).clamp(0.0, 1.0);
            let y0 = ((ymin_n - ry) / rh).clamp(0.0, 1.0);
            let x1 = ((xmax_n - rx) / rw).clamp(0.0, 1.0);
            let y1 = ((ymax_n - ry) / rh).clamp(0.0, 1.0);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            (x0, y0, x1, y1)
        }
        _ => (xmin_n, ymin_n, xmax_n, ymax_n),
    };
    let x_min = (lx0 * (fw as f64)).round().clamp(0.0, (fw - 1) as f64) as u32;
    let y_min = (ly0 * (fh as f64)).round().clamp(0.0, (fh - 1) as f64) as u32;
    let x_max = (lx1 * (fw as f64))
        .round()
        .clamp((x_min + 1) as f64, fw as f64) as u32;
    let y_max = (ly1 * (fh as f64))
        .round()
        .clamp((y_min + 1) as f64, fh as f64) as u32;
    Some(ninjanvr_vision::BoundingBox::new(
        x_min, y_min, x_max, y_max,
    ))
}

/// Extracts and encodes a 112x112 JPEG face square from `raw_image_bytes` using the event's
/// primary person box and optional `data.face_box` override.
pub fn crop_event_face_square_from_bytes(ev: &Value, raw_image_bytes: &[u8]) -> Option<Vec<u8>> {
    crop_event_face_square_from_bytes_in_crop(ev, raw_image_bytes, None)
}

/// Extracts and encodes a 112x112 JPEG face square from `raw_image_bytes` whose full-frame
/// normalized region is `norm_crop_xywh` (`None` for full-frame snapshots), remapping full-frame
/// person and `data.face_box` coordinates into the cropped thumbnail's local coordinate frame.
pub fn crop_event_face_square_from_bytes_in_crop(
    ev: &Value,
    raw_image_bytes: &[u8],
    norm_crop_xywh: Option<[f64; 4]>,
) -> Option<Vec<u8>> {
    let raw_box = extract_event_box_array(ev);
    if raw_box.iter().all(|&v| v <= 0.0) {
        return None;
    }
    let rgb = decode_bounded_snapshot_rgb(raw_image_bytes)?;
    let fw = rgb.width();
    let fh = rgb.height();
    let person_bbox = norm_box_to_pixel_bbox_in_crop(ev, raw_box, fw, fh, norm_crop_xywh)?;
    let face_attr_bbox = ev["data"]["face_box"]
        .as_array()
        .filter(|a| a.len() >= 4)
        .and_then(|a| {
            Some([
                a[0].as_f64()?,
                a[1].as_f64()?,
                a[2].as_f64()?,
                a[3].as_f64()?,
            ])
        })
        .and_then(|fb| norm_box_to_pixel_bbox_in_crop(ev, fb, fw, fh, norm_crop_xywh));
    let crop_box = ninjanvr_infer::resolve_face_crop_bbox(person_bbox, face_attr_bbox, fw, fh, 1)
        .unwrap_or(person_bbox);
    let square = crate::pipeline::crop_and_scale_rgb_square(&rgb, crop_box, 112);
    ninjanvr_vision::encode_image_jpeg(&square).ok()
}

/// Mirrors a newly enrolled face sample file into `media_dir/clips/faces/<profile>/`.
pub fn mirror_face_sample_to_clips(media_dir: &Path, canonical_name: &str, saved_path: &Path) {
    let Some(safe_profile) = ninjanvr_infer::sanitize_face_profile_name(canonical_name) else {
        return;
    };
    let Some(fname) = saved_path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let Some(bytes) =
        read_bounded_non_symlink_bytes_sync(saved_path, MAX_DATASET_SAMPLE_FILE_BYTES)
    else {
        return;
    };
    let target_dir = media_dir.join("clips").join("faces").join(safe_profile);
    let _ = crate::pipeline::write_contained_media_file(media_dir, &target_dir, fname, &bytes);
}

/// Removes all mirrored sample directories matching `profile_name` (case-insensitively) from
/// `media_dir/clips/faces/`.
pub fn remove_face_profile_from_clips_mirror(media_dir: &Path, profile_name: &str) {
    let Some(clean_name) = ninjanvr_infer::sanitize_face_profile_name(profile_name) else {
        return;
    };
    let mirror_root = media_dir.join("clips").join("faces");
    if !std::fs::symlink_metadata(&mirror_root).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&mirror_root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_dir())
            && let Some(dir_name) = p.file_name().and_then(|s| s.to_str())
            && dir_name.eq_ignore_ascii_case(&clean_name)
            && ensure_clips_artifact_path(media_dir, &p).is_some()
        {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// Loads and privacy-redacts the 112x112 face sample bytes for `event_id` using `db` and `media_dir`,
/// falling back to a deterministic `event-face-sample:<id>` placeholder when the event has no
/// stored snapshot or thumbnail.
pub fn load_event_face_sample_bytes_from_db_sync(
    db: &NinjaDatabase,
    media_dir: &Path,
    privacy_policies: &BTreeMap<String, PrivacyMaskPolicy>,
    event_id: &str,
) -> Vec<u8> {
    load_event_face_image_from_db_sync(db, media_dir, privacy_policies, event_id)
        .unwrap_or_else(|| format!("event-face-sample:{event_id}").into_bytes())
}

/// Loads the privacy-redacted face crop (or redacted full image when no crop box resolves) for
/// `event_id`, or `None` when the event has no stored snapshot or thumbnail to enroll from.
pub fn load_event_face_image_from_db_sync(
    db: &NinjaDatabase,
    media_dir: &Path,
    privacy_policies: &BTreeMap<String, PrivacyMaskPolicy>,
    event_id: &str,
) -> Option<Vec<u8>> {
    if !is_safe_id(event_id) {
        return None;
    }
    let clips_dir = media_dir.join("clips");
    if let Ok(Some(ev)) = db.get_event(event_id) {
        let raw_cam_opt = ev["camera"].as_str();
        let priv_policy = raw_cam_opt.and_then(|cam| privacy_policies.get(cam));
        let mut candidates = Vec::with_capacity(4);
        if let Some(cam) = raw_cam_opt.filter(|c| is_safe_id(c)) {
            candidates.push((
                clips_dir.join(format!("{cam}-{event_id}-clean.webp")),
                false,
            ));
            candidates.push((clips_dir.join(format!("{event_id}-clean.jpg")), true));
            candidates.push((clips_dir.join(format!("{cam}-{event_id}.webp")), false));
            candidates.push((clips_dir.join(format!("{event_id}.jpg")), true));
        } else {
            candidates.push((clips_dir.join(format!("{event_id}-clean.jpg")), true));
            candidates.push((clips_dir.join(format!("{event_id}.jpg")), true));
        }
        for (candidate, is_jpeg) in candidates {
            if let Some(safe_p) = ensure_clips_artifact_path(media_dir, &candidate)
                && let Some(bytes) =
                    read_bounded_non_symlink_bytes_sync(&safe_p, MAX_DATASET_SAMPLE_FILE_BYTES)
                && !bytes.is_empty()
            {
                let out = match priv_policy {
                    Some(policy) => {
                        MediaDeliveryGate::redact_image_bytes_with_policy(&bytes, policy, is_jpeg).0
                    }
                    None => bytes,
                };
                return Some(crop_event_face_square_from_bytes(&ev, &out).unwrap_or(out));
            }
        }
        if let Some(thumb_b64) = ev["thumbnail"].as_str()
            && let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(thumb_b64.trim())
            && !decoded.is_empty()
        {
            let crop_xywh = crate::media_redaction::extract_event_crop_xywh(&ev);
            let out = match priv_policy {
                Some(policy) => {
                    MediaDeliveryGate::redact_image_bytes_with_policy_and_crop(
                        &decoded, policy, crop_xywh, false,
                    )
                    .0
                }
                None => decoded,
            };
            return Some(
                crop_event_face_square_from_bytes_in_crop(&ev, &out, crop_xywh).unwrap_or(out),
            );
        }
    }
    None
}

/// Synchronously loads and privacy-redacts the 112x112 face sample bytes for `event_id`.
pub fn load_event_face_sample_bytes_sync(
    state: &AppState,
    privacy_policies: &BTreeMap<String, PrivacyMaskPolicy>,
    event_id: &str,
) -> Vec<u8> {
    load_event_face_sample_bytes_from_db_sync(
        &state.db,
        &state.media_dir,
        privacy_policies,
        event_id,
    )
}

/// Asynchronously loads and privacy-redacts the 112x112 face sample bytes for `event_id`.
pub async fn load_event_face_sample_bytes(state: &AppState, event_id: &str) -> Vec<u8> {
    if !is_safe_id(event_id) {
        return format!("event-face-sample:{event_id}").into_bytes();
    }
    let policies: BTreeMap<String, PrivacyMaskPolicy> = {
        let cfg = state.config.read().await;
        MediaDeliveryGate::configured_camera_policies(&cfg)
    };
    let state_owned = state.clone();
    let event_id_owned = event_id.to_string();
    let fallback_id = event_id.to_string();
    tokio::task::spawn_blocking(move || {
        load_event_face_sample_bytes_sync(&state_owned, &policies, &event_id_owned)
    })
    .await
    .unwrap_or_else(|_| format!("event-face-sample:{fallback_id}").into_bytes())
}

/// Backfills unlabeled historical `person` events against the enrolled face gallery.
pub fn backfill_face_gallery_events_with_db(
    db: &NinjaDatabase,
    detector: &AiDetectorEngine,
    media_dir: &Path,
    faces_dir: &Path,
    similarity_threshold: f32,
    privacy_policies: &BTreeMap<String, PrivacyMaskPolicy>,
    exclude_event_id: Option<&str>,
) -> usize {
    let candidates = db
        .query_events(&EventFilter {
            labels: Some(vec!["person".to_string()]),
            limit: Some(500),
            ..Default::default()
        })
        .unwrap_or_default();
    let mut matched_count = 0usize;
    for ev in candidates {
        let Some(ev_id) = ev["id"].as_str().filter(|id| is_safe_id(id)) else {
            continue;
        };
        if exclude_event_id.is_some_and(|ex| ex == ev_id) {
            continue;
        };
        if !event_is_auto_assignable(&ev) {
            continue;
        }
        let sample_bytes =
            load_event_face_sample_bytes_from_db_sync(db, media_dir, privacy_policies, ev_id);
        let face_match =
            detector.match_face_crop(faces_dir, &sample_bytes, similarity_threshold, false);
        if let Some(assignment) = resolve_auto_assignment(face_match.as_ref(), similarity_threshold)
            && db
                .set_event_sub_label_with_score(
                    ev_id,
                    Some(&assignment.sub_label),
                    Some(assignment.score),
                )
                .unwrap_or(0)
                > 0
        {
            matched_count += 1;
        }
    }
    matched_count
}

/// Backfills unlabeled historical `person` events using `AppState`.
pub fn backfill_face_gallery_events(
    state: &AppState,
    faces_dir: &Path,
    similarity_threshold: f32,
    privacy_policies: &BTreeMap<String, PrivacyMaskPolicy>,
    exclude_event_id: Option<&str>,
) -> usize {
    backfill_face_gallery_events_with_db(
        &state.db,
        &state.detector,
        &state.media_dir,
        faces_dir,
        similarity_threshold,
        privacy_policies,
        exclude_event_id,
    )
}

/// Deep catalog encapsulating face identity enrollment, deletion, sub-label resolution,
/// `clips/faces` mirror management, and camera-scoped profile listing.
#[derive(Debug, Clone, Default)]
pub struct FaceIdentityCatalog;

impl FaceIdentityCatalog {
    pub const fn new() -> Self {
        Self
    }

    pub fn faces_dir(&self, media_dir: &Path) -> PathBuf {
        media_dir.join("faces")
    }

    /// Resolves `name` case-insensitively against enrolled profiles so `alice` maps onto an
    /// existing `Alice` gallery instead of forking a second identity.
    pub fn resolve_canonical_profile_name(
        &self,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        name: &str,
    ) -> String {
        self.resolve_profile(detector, media_dir, name).0
    }

    /// Returns `(canonical_name, sample_count)` for `name` from a single gallery listing;
    /// unknown profiles resolve to `(name, 0)`.
    fn resolve_profile(
        &self,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        name: &str,
    ) -> (String, usize) {
        detector
            .list_face_profiles(&self.faces_dir(media_dir))
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .map_or_else(|| (name.to_string(), 0), |p| (p.name, p.sample_count))
    }

    /// Resolves `raw_sub_label` against enrolled face profiles (preserving canonical case),
    /// updates `event_id` in `db`, and optionally enrolls `enroll_sample_bytes` into the gallery.
    // Narrow dependency injection (db, detector, media_dir) keeps unit tests deterministic without AppState
    #[expect(clippy::too_many_arguments)]
    pub fn assign_event_sub_label(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        event_id: &str,
        raw_sub_label: Option<&str>,
        score: Option<f64>,
        enroll_sample_bytes: Option<&[u8]>,
    ) -> SubLabelAssignmentOutcome {
        let faces_dir = self.faces_dir(media_dir);
        let canonical = raw_sub_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| self.resolve_canonical_profile_name(detector, media_dir, s));
        let updated = db
            .set_event_sub_label_with_score(event_id, canonical.as_deref(), score)
            .unwrap_or(0);

        if updated > 0
            && let Some(sample_bytes) = enroll_sample_bytes
            && let Some(ref name) = canonical
            && !name.eq_ignore_ascii_case("unknown")
            && let Ok((saved_path, _)) =
                detector.enroll_face_profile(&faces_dir, name, event_id, sample_bytes)
        {
            mirror_face_sample_to_clips(media_dir, name, &saved_path);
        }

        SubLabelAssignmentOutcome {
            canonical_sub_label: canonical,
            updated,
        }
    }

    /// Enrolls a face profile sample, mirrors the sample into `clips/faces/<profile>/`,
    /// optionally assigns the canonical profile name to `event_to_assign`, and optionally
    /// backfills historical person events.
    // Narrow dependency injection (db, detector, media_dir) keeps unit tests deterministic without AppState
    #[expect(clippy::too_many_arguments)]
    pub fn enroll_profile(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        clean_name: &str,
        sample_id: &str,
        payload_bytes: &[u8],
        event_to_assign: Option<&str>,
        backfill_opts: Option<(f32, &BTreeMap<String, PrivacyMaskPolicy>)>,
    ) -> Result<FaceEnrollmentOutcome> {
        let faces_dir = self.faces_dir(media_dir);
        let (saved_path, emb) =
            detector.enroll_face_profile(&faces_dir, clean_name, sample_id, payload_bytes)?;
        let (canonical_name, listed_samples) =
            self.resolve_profile(detector, media_dir, clean_name);
        let sample_count = listed_samples.max(1);

        mirror_face_sample_to_clips(media_dir, &canonical_name, &saved_path);

        if let Some(ev_id) = event_to_assign {
            let _ = db.set_event_sub_label_with_score(ev_id, Some(&canonical_name), Some(1.0));
        }

        let backfilled_events =
            if let Some((similarity_threshold, privacy_policies)) = backfill_opts {
                backfill_face_gallery_events_with_db(
                    db,
                    detector,
                    media_dir,
                    &faces_dir,
                    similarity_threshold,
                    privacy_policies,
                    event_to_assign,
                )
            } else {
                0
            };

        Ok(FaceEnrollmentOutcome {
            canonical_name,
            sample_count,
            embedding_dim: emb.len(),
            backfilled_events,
            saved_path,
        })
    }

    /// Assigns `plan.profile_name` to every event in `plan` and enrolls each event's face crop
    /// (loaded through `load_sample`) as `<event_id>.jpg` in the gallery, then runs at most one
    /// historical backfill for the whole batch.
    ///
    /// Idempotent: re-running the same plan overwrites the same sample files and re-writes the
    /// same sub-labels. Events that do not exist are reported as
    /// [`FaceBatchItemStatus::MissingEvent`] and left untouched. The sub-label is written first
    /// and the sample is enrolled only after it lands, so a failed write never leaves an orphan
    /// sample. When `load_sample` yields no image (no snapshot/thumbnail) or the gallery refuses
    /// it, the event keeps the sub-label as [`FaceBatchItemStatus::LabeledOnly`] instead of
    /// enrolling a placeholder embedding.
    pub fn enroll_batch(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        plan: &FaceBatchPlan,
        load_sample: &dyn Fn(&str) -> Option<Vec<u8>>,
        backfill_opts: Option<(f32, &BTreeMap<String, PrivacyMaskPolicy>)>,
    ) -> FaceBatchOutcome {
        let faces_dir = self.faces_dir(media_dir);
        let canonical_name =
            self.resolve_canonical_profile_name(detector, media_dir, &plan.profile_name);
        let mut items = Vec::with_capacity(plan.event_ids.len());
        for event_id in &plan.event_ids {
            if !matches!(db.get_event(event_id), Ok(Some(_))) {
                items.push(FaceBatchItemOutcome {
                    event_id: event_id.clone(),
                    status: FaceBatchItemStatus::MissingEvent,
                });
                continue;
            }
            let labeled = db
                .set_event_sub_label_with_score(event_id, Some(&canonical_name), Some(1.0))
                .is_ok_and(|n| n > 0);
            let enrolled = labeled
                && load_sample(event_id).is_some_and(|sample_bytes| {
                    detector
                        .enroll_face_profile(&faces_dir, &canonical_name, event_id, &sample_bytes)
                        .map(|(saved_path, _)| {
                            mirror_face_sample_to_clips(media_dir, &canonical_name, &saved_path);
                        })
                        .is_ok()
                });
            let status = match (labeled, enrolled) {
                (true, true) => FaceBatchItemStatus::Enrolled,
                (true, false) => FaceBatchItemStatus::LabeledOnly,
                (false, _) => FaceBatchItemStatus::Failed,
            };
            items.push(FaceBatchItemOutcome {
                event_id: event_id.clone(),
                status,
            });
        }

        let any_enrolled = items
            .iter()
            .any(|i| i.status == FaceBatchItemStatus::Enrolled);
        let backfilled_events = match backfill_opts {
            Some((similarity_threshold, privacy_policies)) if any_enrolled => {
                backfill_face_gallery_events_with_db(
                    db,
                    detector,
                    media_dir,
                    &faces_dir,
                    similarity_threshold,
                    privacy_policies,
                    None,
                )
            }
            _ => 0,
        };

        FaceBatchOutcome {
            sample_count: self.resolve_profile(detector, media_dir, &canonical_name).1,
            canonical_name,
            items,
            backfilled_events,
        }
    }

    /// Deletes a face profile from `faces_dir`, cleans up `clips/faces/<profile>/`, and clears
    /// matching event `sub_label`s in `db`.
    pub fn delete_profile(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        clean_name: &str,
    ) -> FaceDeletionOutcome {
        let faces_dir = self.faces_dir(media_dir);
        let deleted = detector
            .delete_face_profile(&faces_dir, clean_name)
            .unwrap_or(false);
        remove_face_profile_from_clips_mirror(media_dir, clean_name);
        let cleared_events = db.clear_face_profile_sub_labels(clean_name).unwrap_or(0);
        FaceDeletionOutcome {
            canonical_name: clean_name.to_string(),
            deleted,
            cleared_events,
        }
    }

    /// Lists enrolled face profiles filtered by the caller's permitted camera scope.
    pub fn list_scoped_profiles(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        allowed_cameras: Option<&[String]>,
    ) -> Vec<EnrolledFaceProfile> {
        let faces_dir = self.faces_dir(media_dir);
        let mut profiles = detector.list_face_profiles(&faces_dir);
        if let Some(allowed) = allowed_cameras
            && !allowed.iter().any(|a| a == "*")
        {
            let scoped_events = db
                .query_events(&EventFilter {
                    cameras: scope_face_cameras_filter(Some(allowed)),
                    limit: Some(1000),
                    ..Default::default()
                })
                .unwrap_or_default();
            let mut allowed_sub_labels = BTreeSet::new();
            for ev in &scoped_events {
                if let Some(sl) = ev["sub_label"]
                    .as_str()
                    .or_else(|| ev["data"]["sub_label"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    allowed_sub_labels.insert(sl.to_ascii_lowercase());
                }
            }
            for item in db.query_events_summary().unwrap_or_default() {
                if item["camera"]
                    .as_str()
                    .is_some_and(|cam| allowed.iter().any(|a| a == cam))
                    && let Some(sl) = item["sub_label"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    allowed_sub_labels.insert(sl.to_ascii_lowercase());
                }
            }
            profiles.retain_mut(|p| {
                p.sample_files.retain(|fname| {
                    let stem = fname.rsplit_once('.').map_or(fname.as_str(), |(s, _)| s);
                    match db.get_event(stem) {
                        Ok(Some(ev)) => ev["camera"]
                            .as_str()
                            .is_some_and(|cam| allowed.iter().any(|a| a == cam)),
                        _ => false,
                    }
                });
                p.sample_count = p.sample_files.len();
                allowed_sub_labels.contains(&p.name.to_ascii_lowercase())
                    || !p.sample_files.is_empty()
            });
        }
        profiles
    }

    /// Lists distinct sub-labels visible to the caller's permitted camera scope.
    pub fn list_scoped_sub_labels(
        &self,
        db: &NinjaDatabase,
        detector: &AiDetectorEngine,
        media_dir: &Path,
        allowed_cameras: Option<&[String]>,
    ) -> Vec<String> {
        let mut set = BTreeSet::new();
        if let Some(allowed) = allowed_cameras
            && !allowed.iter().any(|a| a == "*")
        {
            let scoped_events = db
                .query_events(&EventFilter {
                    cameras: scope_face_cameras_filter(Some(allowed)),
                    limit: Some(1000),
                    ..Default::default()
                })
                .unwrap_or_default();
            for ev in scoped_events {
                if let Some(sl) = ev["sub_label"]
                    .as_str()
                    .or_else(|| ev["data"]["sub_label"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    set.insert(sl.to_string());
                }
            }
            for item in db.query_events_summary().unwrap_or_default() {
                if item["camera"]
                    .as_str()
                    .is_some_and(|cam| allowed.iter().any(|a| a == cam))
                    && let Some(sl) = item["sub_label"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    set.insert(sl.to_string());
                }
            }
            return set.into_iter().collect();
        }
        if let Ok(db_subs) = db.list_distinct_sub_labels() {
            for s in db_subs {
                set.insert(s);
            }
        }
        let faces_dir = self.faces_dir(media_dir);
        for p in detector.list_face_profiles(&faces_dir) {
            set.insert(p.name);
        }
        set.into_iter().collect()
    }
}

pub async fn api_event_sub_label(
    State(state): State<AppState>,
    jar: CookieJar,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<SubLabelBody>,
) -> Response {
    if !verify_cookie_csrf_origin(&headers, &uri) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "message": "Cross-origin cookie request rejected (Origin/Host mismatch)"
            })),
        )
            .into_response();
    }
    if !caller_can_mutate(&state, &jar, &headers, false).await {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "success": false, "message": "Read-only role cannot modify events" })),
        )
            .into_response();
    }
    let allowed_opt = effective_caller_allowed_cameras(&state, &jar, &headers).await;
    if let Some(ref allowed) = allowed_opt
        && !allowed.iter().any(|a| a == "*")
    {
        let permitted = state
            .db
            .get_event(&id)
            .ok()
            .flatten()
            .and_then(|ev| {
                ev["camera"]
                    .as_str()
                    .map(|cam| allowed.iter().any(|c| c == cam))
            })
            .unwrap_or(false);
        if !permitted {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({ "success": false, "message": "Camera is not permitted for this user" }),
                ),
            )
                .into_response();
        }
    }

    let is_unrestricted = allowed_opt
        .as_ref()
        .is_none_or(|a| a.iter().any(|c| c == "*"));
    let enroll_sample_bytes = if body.enroll_face.unwrap_or(false) && is_unrestricted {
        Some(load_event_face_sample_bytes(&state, &id).await)
    } else {
        None
    };

    let raw_sub = body.sub_label.clone();
    let score_for_sub = body.sub_label_score;
    let state_for_sub = state.clone();
    let id_for_sub = id.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        state_for_sub.face_gallery.assign_event_sub_label(
            &state_for_sub.db,
            &state_for_sub.detector,
            &state_for_sub.media_dir,
            &id_for_sub,
            raw_sub.as_deref(),
            score_for_sub,
            enroll_sample_bytes.as_deref(),
        )
    })
    .await
    .unwrap_or(SubLabelAssignmentOutcome {
        canonical_sub_label: None,
        updated: 0,
    });

    if outcome.updated > 0 {
        crate::track_lifecycle::EventReviewCoordinator::broadcast_event_and_review_updates(
            &state, &id,
        )
        .await;
    }

    Json(json!({
        "success": true,
        "updated": outcome.updated,
        "sub_label": outcome.canonical_sub_label.as_deref(),
        "sub_label_score": body.sub_label_score
    }))
    .into_response()
}

pub async fn api_faces_list(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Json<Value> {
    let allowed_opt = effective_caller_allowed_cameras(&state, &jar, &headers).await;
    let state_for_list = state.clone();
    let root = tokio::task::spawn_blocking(move || {
        let profiles = state_for_list.face_gallery.list_scoped_profiles(
            &state_for_list.db,
            &state_for_list.detector,
            &state_for_list.media_dir,
            allowed_opt.as_deref(),
        );
        let mut faces_map = serde_json::Map::new();
        let mut root = serde_json::Map::new();
        for p in &profiles {
            faces_map.insert(p.name.clone(), json!(p.sample_files));
            if p.name != "profiles" && p.name != "faces" {
                root.insert(p.name.clone(), json!(p.sample_files));
            }
        }
        root.insert("profiles".to_string(), json!(profiles));
        root.insert("faces".to_string(), Value::Object(faces_map));
        root
    })
    .await
    .unwrap_or_default();
    Json(Value::Object(root))
}

pub async fn api_face_enroll(
    State(state): State<AppState>,
    jar: CookieJar,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body_bytes: Bytes,
) -> Response {
    if let Some(rejection) = face_gallery_mutation_guard(&state, &jar, &uri, &headers).await {
        return rejection;
    }
    let plan = match parse_face_enrollment_request(&name, &body_bytes, unix_now()) {
        Ok(plan) => plan,
        Err(err) => return face_service_error_response(&err),
    };
    let payload_bytes: Vec<u8> = match plan.source {
        FaceSampleSource::Inline(bytes) => bytes,
        FaceSampleSource::EventSnapshot(ref ev_id) => {
            load_event_face_sample_bytes(&state, ev_id).await
        }
        FaceSampleSource::Placeholder => placeholder_face_sample(&plan.profile_name),
    };
    let clean_name = plan.profile_name;
    let sample_id = plan.sample_id;
    let event_to_assign = plan.event_to_assign;
    let should_backfill = plan.backfill_events;

    let (similarity_threshold, privacy_policies) = {
        let cfg = state.config.read().await;
        (
            cfg.face_recognition.similarity_threshold,
            MediaDeliveryGate::configured_camera_policies(&cfg),
        )
    };
    let state_for_enroll = state.clone();
    let enroll_res = tokio::task::spawn_blocking(move || {
        let backfill_opts = should_backfill.then_some((similarity_threshold, &privacy_policies));
        state_for_enroll.face_gallery.enroll_profile(
            &state_for_enroll.db,
            &state_for_enroll.detector,
            &state_for_enroll.media_dir,
            &clean_name,
            &sample_id,
            &payload_bytes,
            event_to_assign.as_deref(),
            backfill_opts,
        )
    })
    .await;

    match enroll_res {
        Ok(Ok(outcome)) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "name": outcome.canonical_name,
                "sample_count": outcome.sample_count,
                "embedding_dim": outcome.embedding_dim,
                "backfilled_events": outcome.backfilled_events,
                "path": outcome.saved_path.to_string_lossy()
            })),
        )
            .into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "message": err.to_string() })),
        )
            .into_response(),
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "message": join_err.to_string() })),
        )
            .into_response(),
    }
}

fn face_service_error_response(err: &FaceServiceError) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "success": false, "message": err.to_string() })),
    )
        .into_response()
}

/// Rejects requests that may not mutate the global face gallery: cross-origin cookie
/// requests, non-admin callers, and camera-restricted callers.
async fn face_gallery_mutation_guard(
    state: &AppState,
    jar: &CookieJar,
    uri: &Uri,
    headers: &HeaderMap,
) -> Option<Response> {
    if !verify_cookie_csrf_origin(headers, uri) {
        return Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "success": false,
                    "message": "Cross-origin cookie request rejected (Origin/Host mismatch)"
                })),
            )
                .into_response(),
        );
    }
    if !caller_can_mutate(state, jar, headers, true).await {
        return Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "success": false, "message": "Admin role required" })),
            )
                .into_response(),
        );
    }
    if let Some(allowed) = effective_caller_allowed_cameras(state, jar, headers).await
        && !allowed.iter().any(|a| a == "*")
    {
        return Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "success": false, "message": "Camera-restricted users cannot modify global face gallery" })),
            )
                .into_response(),
        );
    }
    None
}

/// `POST /api/faces/{name}/enroll_batch` — assigns `name` to up to
/// [`crate::face_service::MAX_FACE_BATCH_ITEMS`] events and enrolls each event's face crop in one
/// request, running gallery backfill at most once.
pub async fn api_face_enroll_batch(
    State(state): State<AppState>,
    jar: CookieJar,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    body_bytes: Bytes,
) -> Response {
    if let Some(rejection) = face_gallery_mutation_guard(&state, &jar, &uri, &headers).await {
        return rejection;
    }
    let Ok(body) = serde_json::from_slice::<FaceBatchEnrollBody>(&body_bytes) else {
        return face_service_error_response(&FaceServiceError::InvalidPayload);
    };
    let plan = match plan_face_batch_assignment(
        &name,
        &body.event_ids,
        body.backfill_events.unwrap_or(false),
    ) {
        Ok(plan) => plan,
        Err(err) => return face_service_error_response(&err),
    };

    let (similarity_threshold, privacy_policies) = {
        let cfg = state.config.read().await;
        (
            cfg.face_recognition.similarity_threshold,
            MediaDeliveryGate::configured_camera_policies(&cfg),
        )
    };
    let state_for_batch = state.clone();
    let plan_for_batch = plan.clone();
    let batch_res = tokio::task::spawn_blocking(move || {
        let load_sample = |event_id: &str| {
            load_event_face_image_from_db_sync(
                &state_for_batch.db,
                &state_for_batch.media_dir,
                &privacy_policies,
                event_id,
            )
        };
        let backfill_opts = plan_for_batch
            .backfill_events
            .then_some((similarity_threshold, &privacy_policies));
        state_for_batch.face_gallery.enroll_batch(
            &state_for_batch.db,
            &state_for_batch.detector,
            &state_for_batch.media_dir,
            &plan_for_batch,
            &load_sample,
            backfill_opts,
        )
    })
    .await;
    let outcome = match batch_res {
        Ok(outcome) => outcome,
        Err(join_err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "message": join_err.to_string() })),
            )
                .into_response();
        }
    };

    let assigned = outcome.assigned_event_ids();
    // Live-update subscribers after responding: up to MAX_FACE_BATCH_ITEMS sequential
    // event/review broadcasts must not add to the request latency.
    let state_for_broadcast = state.clone();
    let broadcast_ids = assigned.clone();
    tokio::spawn(async move {
        for event_id in &broadcast_ids {
            crate::track_lifecycle::EventReviewCoordinator::broadcast_event_and_review_updates(
                &state_for_broadcast,
                event_id,
            )
            .await;
        }
    });

    Json(json!({
        "success": !assigned.is_empty(),
        "name": outcome.canonical_name,
        "sample_count": outcome.sample_count,
        "backfilled_events": outcome.backfilled_events,
        "duplicates_dropped": plan.duplicates_dropped,
        "assigned_event_ids": assigned,
        "enrolled_event_ids": outcome.event_ids_with(FaceBatchItemStatus::Enrolled),
        "labeled_only_event_ids": outcome.event_ids_with(FaceBatchItemStatus::LabeledOnly),
        "missing_event_ids": outcome.event_ids_with(FaceBatchItemStatus::MissingEvent),
        "failed_event_ids": outcome.event_ids_with(FaceBatchItemStatus::Failed),
        "items": outcome.items,
    }))
    .into_response()
}

pub async fn api_face_delete(
    State(state): State<AppState>,
    jar: CookieJar,
    uri: Uri,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if !verify_cookie_csrf_origin(&headers, &uri) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "message": "Cross-origin cookie request rejected (Origin/Host mismatch)"
            })),
        )
            .into_response();
    }
    if !caller_can_mutate(&state, &jar, &headers, true).await {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "success": false, "message": "Admin role required" })),
        )
            .into_response();
    }
    if let Some(allowed) = effective_caller_allowed_cameras(&state, &jar, &headers).await
        && !allowed.iter().any(|a| a == "*")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "success": false, "message": "Camera-restricted users cannot delete global face profiles" })),
        )
            .into_response();
    }
    let Some(clean_name) = ninjanvr_infer::sanitize_face_profile_name(&name) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "message": "Invalid face profile name" })),
        )
            .into_response();
    };
    let state_for_del = state.clone();
    let clean_for_del = clean_name.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        state_for_del.face_gallery.delete_profile(
            &state_for_del.db,
            &state_for_del.detector,
            &state_for_del.media_dir,
            &clean_for_del,
        )
    })
    .await
    .unwrap_or(FaceDeletionOutcome {
        canonical_name: clean_name.clone(),
        deleted: false,
        cleared_events: 0,
    });
    Json(json!({
        "success": true,
        "name": outcome.canonical_name,
        "deleted": outcome.deleted,
        "cleared_events": outcome.cleared_events
    }))
    .into_response()
}

pub async fn api_sub_labels(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Json<Value> {
    let allowed_opt = effective_caller_allowed_cameras(&state, &jar, &headers).await;
    let state_for_subs = state.clone();
    let list = tokio::task::spawn_blocking(move || {
        state_for_subs.face_gallery.list_scoped_sub_labels(
            &state_for_subs.db,
            &state_for_subs.detector,
            &state_for_subs.media_dir,
            allowed_opt.as_deref(),
        )
    })
    .await
    .unwrap_or_default();
    Json(json!(list))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use ninjanvr_config::NinjaConfig;
    use ninjanvr_db::EventDto;
    use ninjanvr_vision::{encode_image_jpeg, encode_image_webp};

    fn make_quadrant_test_image(w: u32, h: u32) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let px = match (x >= w / 2, y >= h / 2) {
                    (false, false) => Rgb([230, 30, 30]), // top-left: red
                    (true, false) => Rgb([30, 230, 30]),  // top-right: green
                    (false, true) => Rgb([30, 30, 230]),  // bottom-left: blue
                    (true, true) => Rgb([230, 230, 30]),  // bottom-right: yellow
                };
                img.put_pixel(x, y, px);
            }
        }
        img
    }

    #[test]
    fn crop_event_face_square_projects_person_and_face_box_with_boundary_clamping() {
        let src_rgb = make_quadrant_test_image(200, 200);
        let jpg_bytes = encode_image_jpeg(&src_rgb).expect("synthetic JPEG should encode");
        let webp_bytes = encode_image_webp(&src_rgb).expect("synthetic WebP should encode");

        // 1. All-zero or missing event box returns None
        let empty_ev = json!({ "box": [0.0, 0.0, 0.0, 0.0], "data": {} });
        assert!(crop_event_face_square_from_bytes(&empty_ev, &jpg_bytes).is_none());

        // 2. Person box in top-left quadrant (red) produces a 112x112 JPEG dominated by red
        let person_ev = json!({
            "box": [0.05, 0.05, 0.45, 0.45],
            "data": { "box": [0.05, 0.05, 0.45, 0.45] }
        });
        let cropped_jpg = crop_event_face_square_from_bytes(&person_ev, &jpg_bytes)
            .expect("person box crop from JPEG should succeed");
        let decoded_person = image::load_from_memory(&cropped_jpg)
            .expect("cropped JPEG should decode")
            .to_rgb8();
        assert_eq!(decoded_person.dimensions(), (112, 112));
        let center_p = decoded_person.get_pixel(56, 56);
        assert!(
            center_p[0] > 150 && center_p[1] < 80 && center_p[2] < 80,
            "expected red top-left quadrant pixel, got {center_p:?}"
        );

        // 3. Explicit data.face_box override inside bottom-right quadrant (yellow) overrides person box
        let face_override_ev = json!({
            "box": [0.05, 0.05, 0.95, 0.95],
            "data": {
                "box": [0.05, 0.05, 0.95, 0.95],
                "face_box": [0.60, 0.60, 0.90, 0.90]
            }
        });
        let cropped_from_webp = crop_event_face_square_from_bytes(&face_override_ev, &webp_bytes)
            .expect("face_box override crop from WebP should succeed");
        let decoded_face = image::load_from_memory(&cropped_from_webp)
            .expect("cropped JPEG from WebP source should decode")
            .to_rgb8();
        assert_eq!(decoded_face.dimensions(), (112, 112));
        let center_f = decoded_face.get_pixel(56, 56);
        assert!(
            center_f[0] > 150 && center_f[1] > 150 && center_f[2] < 80,
            "expected yellow bottom-right face_box pixel, got {center_f:?}"
        );

        // 4. Out-of-bounds and xywh provenance coordinates clamp safely within frame dimensions
        let clamped_ev = json!({
            "data": {
                "provenance": { "norm_bbox": [-0.5, -0.2, 2.5, 1.8] }
            }
        });
        let bbox = norm_box_to_pixel_bbox(&clamped_ev, [-0.5, -0.2, 2.5, 1.8], 200, 100)
            .expect("clamped bbox should resolve");
        assert_eq!(bbox.x_min, 0);
        assert_eq!(bbox.y_min, 0);
        assert_eq!(bbox.x_max, 200);
        assert_eq!(bbox.y_max, 100);
        assert!(norm_box_to_pixel_bbox(&clamped_ev, [0.1, 0.1, 0.5, 0.5], 0, 100).is_none());
    }

    #[test]
    fn clips_mirror_lifecycle_and_path_traversal_rejection() {
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr_face_mirror_test_{nonce:016x}"));
        let media_dir = tmp_dir.join("media");
        std::fs::create_dir_all(&media_dir).unwrap();

        let sample_src = tmp_dir.join("ev_100.jpg");
        std::fs::write(&sample_src, b"FAKE_JPEG_FACE_BYTES").unwrap();

        // 1. Valid profile name mirrors into media_dir/clips/faces/Alice/ev_100.jpg
        mirror_face_sample_to_clips(&media_dir, "Alice", &sample_src);
        let mirrored_file = media_dir.join("clips/faces/Alice/ev_100.jpg");
        assert!(mirrored_file.is_file());
        assert_eq!(
            std::fs::read(&mirrored_file).unwrap(),
            b"FAKE_JPEG_FACE_BYTES"
        );

        // 2. Traversal profile names ("../escape", "unknown", "") are rejected without creating files
        let outside_sentinel = tmp_dir.join("escape");
        mirror_face_sample_to_clips(&media_dir, "../escape", &sample_src);
        mirror_face_sample_to_clips(&media_dir, "unknown", &sample_src);
        assert!(!outside_sentinel.exists());
        assert!(!media_dir.join("clips/faces/unknown").exists());

        // 3. remove_face_profile_from_clips_mirror removes Alice case-insensitively and ignores traversal
        remove_face_profile_from_clips_mirror(&media_dir, "../escape");
        assert!(mirrored_file.is_file(), "Alice mirror must remain intact");

        remove_face_profile_from_clips_mirror(&media_dir, "alice");
        assert!(
            !media_dir.join("clips/faces/Alice").exists(),
            "case-insensitive profile removal must delete clips/faces/Alice"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn face_identity_catalog_enroll_assign_and_delete_clears_event_sub_labels() {
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr_face_catalog_test_{nonce:016x}"));
        let media_dir = tmp_dir.join("media");
        std::fs::create_dir_all(&media_dir).unwrap();

        let db_path = tmp_dir.join("ninjanvr.db");
        let db = NinjaDatabase::open(&db_path).expect("temp database should open");
        let cfg_path = tmp_dir.join("config.yml");
        std::fs::write(
            &cfg_path,
            format!(
                "version: 0.18-0\ndatabase:\n  path: {}\ncameras: {{}}\n",
                db_path.display()
            ),
        )
        .unwrap();
        let cfg = NinjaConfig::load(&cfg_path).expect("config should load");
        let detector = AiDetectorEngine::new(&cfg);
        let catalog = FaceIdentityCatalog::new();

        // Seed two person events on front_door and backyard
        for (id, cam) in [("ev_face_1", "front_door"), ("ev_face_2", "backyard")] {
            db.upsert_event(&EventDto {
                id: id.to_string(),
                camera: cam.to_string(),
                label: "person".to_string(),
                zones: json!([]),
                start_time: 1_700_000_000.0,
                end_time: Some(1_700_000_005.0),
                has_clip: false,
                has_snapshot: true,
                plus_id: None,
                retain_indefinitely: false,
                sub_label: None,
                top_score: Some(0.93),
                false_positive: Some(false),
                box_coords: Some(json!([0.1, 0.1, 0.5, 0.8])),
                data: json!({ "box": [0.1, 0.1, 0.5, 0.8] }),
                thumbnail: None,
                area: None,
                ratio: None,
                score: Some(0.93),
                stationary: false,
            })
            .unwrap();
        }

        // 1. Enroll profile "Alice" linked to ev_face_1
        let img = make_quadrant_test_image(112, 112);
        let sample_jpg = encode_image_jpeg(&img).unwrap();
        let enrolled = catalog
            .enroll_profile(
                &db,
                &detector,
                &media_dir,
                "Alice",
                "ev_face_1",
                &sample_jpg,
                Some("ev_face_1"),
                None,
            )
            .expect("enroll_profile should succeed");
        assert_eq!(enrolled.canonical_name, "Alice");
        assert_eq!(enrolled.sample_count, 1);
        assert!(enrolled.embedding_dim > 0);
        assert!(enrolled.saved_path.is_file());
        assert!(
            media_dir.join("clips/faces/Alice").is_dir(),
            "enroll_profile must mirror sample into clips/faces/Alice"
        );

        let ev1 = db.get_event("ev_face_1").unwrap().unwrap();
        assert_eq!(ev1["sub_label"].as_str(), Some("Alice"));

        // 2. assign_event_sub_label resolves case-insensitive "alice" -> canonical "Alice" on ev_face_2
        let assigned = catalog.assign_event_sub_label(
            &db,
            &detector,
            &media_dir,
            "ev_face_2",
            Some("alice"),
            Some(0.88),
            None,
        );
        assert_eq!(assigned.updated, 1);
        assert_eq!(assigned.canonical_sub_label.as_deref(), Some("Alice"));
        let ev2 = db.get_event("ev_face_2").unwrap().unwrap();
        assert_eq!(ev2["sub_label"].as_str(), Some("Alice"));

        // 3. Scoped profile & sub_label queries respect camera permissions
        let fd_scope = vec!["front_door".to_string()];
        let scoped_profiles =
            catalog.list_scoped_profiles(&db, &detector, &media_dir, Some(&fd_scope));
        assert_eq!(scoped_profiles.len(), 1);
        assert_eq!(scoped_profiles[0].name, "Alice");
        let scoped_subs =
            catalog.list_scoped_sub_labels(&db, &detector, &media_dir, Some(&fd_scope));
        assert_eq!(scoped_subs, vec!["Alice".to_string()]);

        // 4. Deleting profile "Alice" removes faces dir, clips mirror, and clears sub_labels on both events
        let deleted = catalog.delete_profile(&db, &detector, &media_dir, "Alice");
        assert!(deleted.deleted);
        assert_eq!(deleted.cleared_events, 2);
        assert!(!media_dir.join("clips/faces/Alice").exists());
        assert!(
            db.get_event("ev_face_1").unwrap().unwrap()["sub_label"].is_null(),
            "ev_face_1 sub_label must be cleared after profile deletion"
        );
        assert!(
            db.get_event("ev_face_2").unwrap().unwrap()["sub_label"].is_null(),
            "ev_face_2 sub_label must be cleared after profile deletion"
        );

        // 5. Detect-resolution pixel mask (640x360) scales proportionally onto high-res (1280x720) face snapshot
        let cfg_yaml = r#"
cameras:
  front_door:
    enabled: true
    detect:
      width: 640
      height: 360
    privacy_mask: "0,0,640,360"
"#;
        let cfg = ninjanvr_config::NinjaConfig::from_yaml_str(cfg_yaml, PathBuf::new()).unwrap();
        let policies = MediaDeliveryGate::configured_camera_policies(&cfg);
        let hr_bright = image::RgbImage::from_pixel(1280, 720, image::Rgb([240, 240, 240]));
        let hr_webp = ninjanvr_vision::encode_image_webp(&hr_bright).unwrap();
        std::fs::write(
            media_dir.join("clips/front_door-ev_face_1-clean.webp"),
            &hr_webp,
        )
        .unwrap();

        let redacted_face_bytes =
            load_event_face_sample_bytes_from_db_sync(&db, &media_dir, &policies, "ev_face_1");
        let redacted_face_rgb = decode_bounded_snapshot_rgb(&redacted_face_bytes).unwrap();
        // Bottom-right region of 112x112 face crop (which maps past x=640,y=360 on 1280x720!) must also be redacted
        assert!(
            redacted_face_rgb.get_pixel(100, 100)[0] < 30,
            "640x360 detect-space full-frame pixel mask must cover the entire 1280x720 high-res snapshot"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn seed_person_event(db: &NinjaDatabase, id: &str, camera: &str, sub_label: Option<&str>) {
        db.upsert_event(&EventDto {
            id: id.to_string(),
            camera: camera.to_string(),
            label: "person".to_string(),
            zones: json!([]),
            start_time: 1_700_000_000.0,
            end_time: Some(1_700_000_005.0),
            has_clip: false,
            has_snapshot: true,
            plus_id: None,
            retain_indefinitely: false,
            sub_label: sub_label.map(str::to_string),
            top_score: Some(0.9),
            false_positive: Some(false),
            box_coords: Some(json!([0.1, 0.1, 0.5, 0.8])),
            data: json!({ "box": [0.1, 0.1, 0.5, 0.8] }),
            thumbnail: None,
            area: None,
            ratio: None,
            score: Some(0.9),
            stationary: false,
        })
        .unwrap();
    }

    #[test]
    fn enroll_batch_is_idempotent_resolves_canonical_case_and_skips_missing_events() {
        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr_face_batch_test_{nonce:016x}"));
        let media_dir = tmp_dir.join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let db = NinjaDatabase::open(tmp_dir.join("ninjanvr.db")).unwrap();
        let cfg =
            ninjanvr_config::NinjaConfig::from_yaml_str("cameras: {}\n", PathBuf::new()).unwrap();
        let detector = AiDetectorEngine::new(&cfg);
        let catalog = FaceIdentityCatalog::new();

        seed_person_event(&db, "ev_b1", "front_door", None);
        seed_person_event(&db, "ev_b2", "backyard", Some("Someone"));
        let sample = encode_image_jpeg(&make_quadrant_test_image(112, 112)).unwrap();
        let load_sample = |_: &str| Some(sample.clone());

        // Existing "Carol" profile: a lower-case batch request must reuse its canonical casing.
        catalog
            .enroll_profile(
                &db, &detector, &media_dir, "Carol", "seed", &sample, None, None,
            )
            .unwrap();

        let plan = crate::face_service::plan_face_batch_assignment(
            "carol",
            &[
                "ev_b1".into(),
                "ev_b2".into(),
                "ev_b1".into(),
                "ev_ghost".into(),
            ],
            false,
        )
        .unwrap();
        assert_eq!(plan.duplicates_dropped, 1);

        let first = catalog.enroll_batch(&db, &detector, &media_dir, &plan, &load_sample, None);
        assert_eq!(first.canonical_name, "Carol");
        assert_eq!(
            first.assigned_event_ids(),
            vec!["ev_b1".to_string(), "ev_b2".to_string()]
        );
        assert_eq!(
            first.event_ids_with(FaceBatchItemStatus::MissingEvent),
            vec!["ev_ghost".to_string()]
        );
        assert_eq!(first.sample_count, 3, "seed + ev_b1 + ev_b2");
        assert_eq!(first.backfilled_events, 0);
        assert!(media_dir.join("faces/Carol/ev_b1.jpg").is_file());
        assert!(media_dir.join("clips/faces/Carol/ev_b2.jpg").is_file());
        for id in ["ev_b1", "ev_b2"] {
            let ev = db.get_event(id).unwrap().unwrap();
            assert_eq!(ev["sub_label"].as_str(), Some("Carol"), "{id}");
        }
        assert!(db.get_event("ev_ghost").unwrap().is_none());

        // Replaying the identical batch changes nothing: same samples, same labels.
        let replay = catalog.enroll_batch(&db, &detector, &media_dir, &plan, &load_sample, None);
        assert_eq!(replay.items, first.items);
        assert_eq!(replay.sample_count, first.sample_count);
        let profiles = catalog.list_scoped_profiles(&db, &detector, &media_dir, None);
        assert_eq!(profiles.len(), 1, "no second profile forked by case");
        assert_eq!(profiles[0].sample_count, 3);

        // A crop the gallery refuses (oversized) still assigns the label: LabeledOnly.
        seed_person_event(&db, "ev_b3", "front_door", None);
        let oversized = vec![0u8; 16 * 1024 * 1024 + 1];
        let load_oversized = |_: &str| Some(oversized.clone());
        let labeled_plan =
            crate::face_service::plan_face_batch_assignment("Carol", &["ev_b3".into()], false)
                .unwrap();
        let labeled = catalog.enroll_batch(
            &db,
            &detector,
            &media_dir,
            &labeled_plan,
            &load_oversized,
            None,
        );
        assert_eq!(
            labeled.event_ids_with(FaceBatchItemStatus::LabeledOnly),
            vec!["ev_b3".to_string()]
        );
        assert_eq!(labeled.sample_count, 3, "refused crop adds no sample");
        assert_eq!(
            db.get_event("ev_b3").unwrap().unwrap()["sub_label"].as_str(),
            Some("Carol")
        );
        assert!(!media_dir.join("faces/Carol/ev_b3.jpg").exists());

        // An event with no stored snapshot/thumbnail is labelled but never enrolled as a
        // placeholder embedding, and the production loader reports it as having no image.
        seed_person_event(&db, "ev_b4", "front_door", None);
        let policies = BTreeMap::new();
        assert!(load_event_face_image_from_db_sync(&db, &media_dir, &policies, "ev_b4").is_none());
        let load_real =
            |id: &str| load_event_face_image_from_db_sync(&db, &media_dir, &policies, id);
        let no_image_plan =
            crate::face_service::plan_face_batch_assignment("Carol", &["ev_b4".into()], true)
                .unwrap();
        let no_image = catalog.enroll_batch(
            &db,
            &detector,
            &media_dir,
            &no_image_plan,
            &load_real,
            Some((0.5, &policies)),
        );
        assert_eq!(
            no_image.event_ids_with(FaceBatchItemStatus::LabeledOnly),
            vec!["ev_b4".to_string()]
        );
        assert_eq!(no_image.sample_count, 3, "no placeholder sample enrolled");
        assert_eq!(
            no_image.backfilled_events, 0,
            "nothing enrolled, no backfill"
        );
        assert!(!media_dir.join("faces/Carol/ev_b4.jpg").exists());
        assert_eq!(
            db.get_event("ev_b4").unwrap().unwrap()["sub_label"].as_str(),
            Some("Carol")
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn backfill_only_labels_unlabelled_events_above_threshold() {
        let nonce: u64 = rand::random();
        let tmp_dir =
            std::env::temp_dir().join(format!("ninjanvr_face_backfill_test_{nonce:016x}"));
        let media_dir = tmp_dir.join("media");
        std::fs::create_dir_all(media_dir.join("clips")).unwrap();
        let db = NinjaDatabase::open(tmp_dir.join("ninjanvr.db")).unwrap();
        let cfg =
            ninjanvr_config::NinjaConfig::from_yaml_str("cameras: {}\n", PathBuf::new()).unwrap();
        let detector = AiDetectorEngine::new(&cfg);
        let catalog = FaceIdentityCatalog::new();
        let policies = BTreeMap::new();

        // Every event shares the same snapshot, so its crop is identical to the enrolled sample.
        let frame = encode_image_jpeg(&make_quadrant_test_image(200, 200)).unwrap();
        for (id, sub) in [
            ("ev_src", None),
            ("ev_unlabelled", None),
            ("ev_unknown", Some("unknown")),
            ("ev_manual", Some("Mallory")),
        ] {
            seed_person_event(&db, id, "front_door", sub);
            std::fs::write(media_dir.join(format!("clips/{id}.jpg")), &frame).unwrap();
        }
        let src_sample =
            load_event_face_sample_bytes_from_db_sync(&db, &media_dir, &policies, "ev_src");
        catalog
            .enroll_profile(
                &db,
                &detector,
                &media_dir,
                "Dave",
                "ev_src",
                &src_sample,
                Some("ev_src"),
                None,
            )
            .unwrap();
        let faces_dir = catalog.faces_dir(&media_dir);

        // A threshold above any achievable cosine similarity labels nothing.
        let none = backfill_face_gallery_events_with_db(
            &db, &detector, &media_dir, &faces_dir, 1.01, &policies, None,
        );
        assert_eq!(none, 0);
        assert!(db.get_event("ev_unlabelled").unwrap().unwrap()["sub_label"].is_null());

        // Identical crops clear a normal threshold; manual labels are never overwritten.
        let matched = backfill_face_gallery_events_with_db(
            &db, &detector, &media_dir, &faces_dir, 0.9, &policies, None,
        );
        assert_eq!(matched, 2, "ev_unlabelled + ev_unknown");
        for id in ["ev_unlabelled", "ev_unknown"] {
            assert_eq!(
                db.get_event(id).unwrap().unwrap()["sub_label"].as_str(),
                Some("Dave"),
                "{id}"
            );
        }
        assert_eq!(
            db.get_event("ev_manual").unwrap().unwrap()["sub_label"].as_str(),
            Some("Mallory")
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cropped_thumbnail_fallback_projects_privacy_mask_and_face_box_into_region() {
        let nonce: u64 = rand::random();
        let tmp_dir =
            std::env::temp_dir().join(format!("ninjanvr_face_crop_mask_test_{nonce:016x}"));
        let media_dir = tmp_dir.join("media");
        std::fs::create_dir_all(media_dir.join("clips")).unwrap();
        let db = NinjaDatabase::open(tmp_dir.join("ninjanvr.db")).unwrap();

        // 1. Remapping full-frame box + face_box into a cropped thumbnail's data.region
        //    Thumbnail covers full-frame [0.5..1.0, 0.5..1.0].
        //    face_box [0.75, 0.55, 0.20, 0.20] (xywh) sits in the crop's top-right quadrant
        //    [0.50..0.90, 0.10..0.50], which is pure green in make_quadrant_test_image(100, 100).
        //    Without crop remapping, full-frame coords would land in the bottom-right yellow quadrant!
        let quad_thumb = encode_image_webp(&make_quadrant_test_image(100, 100)).unwrap();
        let cropped_ev = json!({
            "box": [0.55, 0.52, 0.42, 0.44],
            "data": {
                "region": [0.5, 0.5, 0.5, 0.5],
                "box": [0.55, 0.52, 0.42, 0.44],
                "face_box": [0.75, 0.55, 0.20, 0.20]
            }
        });
        let cropped_face = crop_event_face_square_from_bytes_in_crop(
            &cropped_ev,
            &quad_thumb,
            Some([0.5, 0.5, 0.5, 0.5]),
        )
        .expect("cropped thumbnail face extraction should succeed");
        let decoded_face = decode_bounded_snapshot_rgb(&cropped_face).unwrap();
        assert_eq!(decoded_face.dimensions(), (112, 112));
        let center_px = decoded_face.get_pixel(56, 56);
        assert!(
            center_px[1] > 150 && center_px[0] < 80 && center_px[2] < 80,
            "expected green top-right crop quadrant pixel, got {center_px:?}"
        );

        // 2. Privacy mask projection on thumbnail-only event (no disk snapshot):
        //    front_door mask "160,90,480,270" on 640x360 => normalized [0.25..0.75, 0.25..0.75].
        //    With data.region = [0.5, 0.5, 0.5, 0.5], the mask covers crop-local [0.0..0.5, 0.0..0.5].
        //    face_box [0.55, 0.55, 0.40, 0.40] => crop-local [0.10..0.90, 0.10..0.90], so its
        //    top-left quadrant (inside [0.10..0.50, 0.10..0.50]) MUST be redacted while its
        //    bottom-right quadrant (outside [0.50..0.90, 0.50..0.90]) remains bright.
        let cfg_yaml = r#"
cameras:
  front_door:
    enabled: true
    detect:
      width: 640
      height: 360
    privacy_mask: "160,90,480,270"
  "Front Door":
    enabled: true
    detect:
      width: 640
      height: 360
    privacy_mask: "160,90,480,270"
  broken_cam:
    enabled: true
    detect:
      width: 640
      height: 360
    privacy_mask: ["invalid_polygon"]
"#;
        let cfg = ninjanvr_config::NinjaConfig::from_yaml_str(cfg_yaml, PathBuf::new()).unwrap();
        let policies = MediaDeliveryGate::configured_camera_policies(&cfg);

        let bright_thumb = encode_image_webp(&RgbImage::from_pixel(100, 100, Rgb([235, 235, 235])))
            .expect("bright webp should encode");
        let bright_thumb_b64 = base64::engine::general_purpose::STANDARD.encode(&bright_thumb);
        for (ev_id, cam) in [
            ("ev_thumb_mask_1", "front_door"),
            ("ev_thumb_space_cam", "Front Door"),
            ("ev_thumb_broken_1", "broken_cam"),
        ] {
            db.upsert_event(&EventDto {
                id: ev_id.to_string(),
                camera: cam.to_string(),
                label: "person".to_string(),
                zones: json!([]),
                start_time: 1_700_000_000.0,
                end_time: Some(1_700_000_005.0),
                has_clip: false,
                has_snapshot: false,
                plus_id: None,
                retain_indefinitely: false,
                sub_label: None,
                top_score: Some(0.92),
                false_positive: Some(false),
                box_coords: Some(json!([0.52, 0.52, 0.44, 0.44])),
                data: json!({
                    "region": [0.5, 0.5, 0.5, 0.5],
                    "box": [0.52, 0.52, 0.44, 0.44],
                    "face_box": [0.55, 0.55, 0.40, 0.40]
                }),
                thumbnail: Some(bright_thumb_b64.clone()),
                area: None,
                ratio: None,
                score: Some(0.92),
                stationary: false,
            })
            .unwrap();
        }

        for ev_id in ["ev_thumb_mask_1", "ev_thumb_space_cam"] {
            let face_bytes = load_event_face_image_from_db_sync(&db, &media_dir, &policies, ev_id)
                .expect("thumbnail fallback should produce redacted face crop");
            let face_rgb = decode_bounded_snapshot_rgb(&face_bytes).unwrap();
            assert_eq!(face_rgb.dimensions(), (112, 112));
            assert!(
                face_rgb.get_pixel(10, 10)[0] < 30 && face_rgb.get_pixel(30, 30)[0] < 30,
                "{ev_id}: top-left of cropped face intersects [0.25..0.75] privacy mask and must be redacted"
            );
            assert!(
                face_rgb.get_pixel(90, 90)[0] > 200,
                "{ev_id}: bottom-right of cropped face lies outside privacy mask and must remain visible"
            );
        }

        let broken_bytes =
            load_event_face_image_from_db_sync(&db, &media_dir, &policies, "ev_thumb_broken_1")
                .expect("malformed privacy mask must fail closed to dark image");
        let broken_rgb = decode_bounded_snapshot_rgb(&broken_bytes).unwrap();
        assert!(broken_rgb.get_pixel(10, 10)[0] < 30);
        assert!(broken_rgb.get_pixel(90, 90)[0] < 30);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
