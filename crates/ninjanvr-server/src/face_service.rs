#![forbid(unsafe_code)]
//! Pure face-recognition domain rules shared by the HTTP adapters in `face_gallery.rs`.
//!
//! This module owns every decision that does not need a database, detector, or filesystem:
//!
//! - **Enrollment request parsing** ([`parse_face_enrollment_request`]): profile-name
//!   sanitization, JSON vs. raw-bytes bodies, `data:` URL / base64 decoding, event-id validation,
//!   and the choice of sample source (inline image, event snapshot, or placeholder).
//! - **Batch assignment planning** ([`plan_face_batch_assignment`]): strict event-id validation,
//!   order-preserving de-duplication (so repeating an id is idempotent), and a hard batch cap.
//! - **Auto-assignment policy** ([`event_is_auto_assignable`], [`resolve_auto_assignment`]): which
//!   historical events may be labelled by gallery backfill, and whether a gallery match clears the
//!   effective similarity threshold.
//!
//! `FaceIdentityCatalog` (in `face_gallery.rs`) composes these rules with the database, detector,
//! and media directory; the axum handlers only translate HTTP to and from these types.

use std::fmt;

use base64::Engine;
use ninjanvr_infer::{
    FaceMatchResult, effective_face_similarity_threshold, sanitize_face_profile_name,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::is_safe_id;

/// Maximum number of event ids accepted by one batch assignment request.
pub const MAX_FACE_BATCH_ITEMS: usize = 100;
/// Maximum length of a single event id accepted by face enrollment endpoints. Matches the
/// 64-character sample file stem used by the gallery, so two distinct ids can never be truncated
/// onto the same `<event_id>.jpg` sample.
pub const MAX_FACE_EVENT_ID_LEN: usize = 64;

/// Validation failure for face enrollment / assignment input. Every variant maps to HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaceServiceError {
    InvalidProfileName,
    InvalidEventId,
    InvalidPayload,
    InvalidImageEncoding,
    EmptyBatch,
    BatchTooLarge { max: usize, requested: usize },
}

impl fmt::Display for FaceServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProfileName => f.write_str("Invalid face profile name"),
            Self::InvalidEventId => f.write_str("Invalid event_id"),
            Self::InvalidPayload => f.write_str("Invalid JSON face enrollment payload"),
            Self::InvalidImageEncoding => f.write_str("image_base64 is not valid base64"),
            Self::EmptyBatch => f.write_str("event_ids must contain at least one event id"),
            Self::BatchTooLarge { max, requested } => write!(
                f,
                "Batch face assignment accepts at most {max} events (got {requested})"
            ),
        }
    }
}

impl std::error::Error for FaceServiceError {}

/// JSON body accepted by `POST /api/faces/{name}/enroll`.
#[derive(Debug, Deserialize, Default)]
pub struct FaceEnrollBody {
    #[serde(default, alias = "eventId")]
    pub event_id: Option<String>,
    #[serde(default, alias = "imageBase64", alias = "image")]
    pub image_base64: Option<String>,
    #[serde(default, alias = "assignSubLabel")]
    pub assign_sub_label: Option<bool>,
    #[serde(default, alias = "backfillEvents")]
    pub backfill_events: Option<bool>,
}

/// JSON body accepted by `POST /api/faces/{name}/enroll_batch`.
#[derive(Debug, Deserialize, Default)]
pub struct FaceBatchEnrollBody {
    #[serde(default, alias = "eventIds")]
    pub event_ids: Vec<String>,
    #[serde(default, alias = "backfillEvents")]
    pub backfill_events: Option<bool>,
}

/// Where the bytes of a face sample come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaceSampleSource {
    /// Caller uploaded the image (raw body or decoded `image_base64`).
    Inline(Vec<u8>),
    /// Crop the face from the stored (privacy-redacted) snapshot of this event.
    EventSnapshot(String),
    /// No image supplied: enroll a deterministic placeholder sample for the profile.
    Placeholder,
}

/// Validated single-sample enrollment request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceEnrollmentPlan {
    pub profile_name: String,
    pub sample_id: String,
    pub source: FaceSampleSource,
    pub event_to_assign: Option<String>,
    pub backfill_events: bool,
}

/// Validated, de-duplicated batch assignment request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceBatchPlan {
    pub profile_name: String,
    pub event_ids: Vec<String>,
    pub duplicates_dropped: usize,
    pub backfill_events: bool,
}

/// Per-event result of a batch assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FaceBatchItemStatus {
    /// Sample enrolled into the gallery and sub-label assigned.
    Enrolled,
    /// Sub-label assigned, but no sample was enrolled (no stored snapshot/thumbnail, or the
    /// gallery refused the image).
    LabeledOnly,
    /// Event does not exist; nothing was changed.
    MissingEvent,
    /// Event exists but persisting the sub-label failed; no sample was enrolled.
    Failed,
}

impl FaceBatchItemStatus {
    pub const fn is_assigned(self) -> bool {
        matches!(self, Self::Enrolled | Self::LabeledOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FaceBatchItemOutcome {
    pub event_id: String,
    pub status: FaceBatchItemStatus,
}

/// Aggregate result of [`crate::FaceIdentityCatalog::enroll_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceBatchOutcome {
    pub canonical_name: String,
    pub items: Vec<FaceBatchItemOutcome>,
    pub sample_count: usize,
    pub backfilled_events: usize,
}

impl FaceBatchOutcome {
    /// Event ids whose sub-label now equals [`Self::canonical_name`].
    pub fn assigned_event_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.status.is_assigned())
            .map(|item| item.event_id.clone())
            .collect()
    }

    pub fn event_ids_with(&self, status: FaceBatchItemStatus) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.status == status)
            .map(|item| item.event_id.clone())
            .collect()
    }
}

/// A gallery match that is strong enough to label a historical event automatically.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceAutoAssignment {
    pub sub_label: String,
    pub score: f64,
}

/// Sanitizes a face profile name from a URL path segment or form input.
pub fn validate_face_profile_name(raw: &str) -> Result<String, FaceServiceError> {
    sanitize_face_profile_name(raw).ok_or(FaceServiceError::InvalidProfileName)
}

/// Trims and validates an event id used as a face sample id / assignment target.
pub fn validate_face_event_id(raw: &str) -> Result<String, FaceServiceError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_FACE_EVENT_ID_LEN || !is_safe_id(trimmed) {
        return Err(FaceServiceError::InvalidEventId);
    }
    Ok(trimmed.to_string())
}

/// Deterministic sample bytes used when an enrollment request carries no image.
pub fn placeholder_face_sample(profile_name: &str) -> Vec<u8> {
    format!("face-profile:{profile_name}").into_bytes()
}

/// Decodes `image_base64`, accepting both bare base64 and `data:<mime>;base64,<payload>` URLs.
/// ASCII whitespace (e.g. MIME line wrapping) is ignored.
pub fn decode_face_image_base64(raw: &str) -> Result<Vec<u8>, FaceServiceError> {
    let trimmed = raw.trim();
    let payload = trimmed
        .split_once(";base64,")
        .map_or(trimmed, |(_, data)| data);
    let compact: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return Err(FaceServiceError::InvalidImageEncoding);
    }
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|_| FaceServiceError::InvalidImageEncoding)
}

/// Parses the body of `POST /api/faces/{name}/enroll` into a [`FaceEnrollmentPlan`].
///
/// - empty body → placeholder sample, no assignment;
/// - body starting with `{` → [`FaceEnrollBody`] JSON;
/// - anything else → the raw body is the image sample.
pub fn parse_face_enrollment_request(
    raw_name: &str,
    body: &[u8],
    now_unix: u64,
) -> Result<FaceEnrollmentPlan, FaceServiceError> {
    let profile_name = validate_face_profile_name(raw_name)?;
    let mut plan = FaceEnrollmentPlan {
        profile_name,
        sample_id: format!("enroll_{now_unix}"),
        source: FaceSampleSource::Placeholder,
        event_to_assign: None,
        backfill_events: false,
    };
    if body.is_empty() {
        return Ok(plan);
    }
    let first_non_ws = body.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first_non_ws != Some(b'{') {
        plan.source = FaceSampleSource::Inline(body.to_vec());
        return Ok(plan);
    }

    let parsed: FaceEnrollBody =
        serde_json::from_slice(body).map_err(|_| FaceServiceError::InvalidPayload)?;
    plan.backfill_events = parsed.backfill_events.unwrap_or(false);

    let event_id = match parsed.event_id.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => Some(validate_face_event_id(raw)?),
        _ => None,
    };
    if let Some(ref ev_id) = event_id {
        plan.sample_id.clone_from(ev_id);
        if parsed.assign_sub_label.unwrap_or(true) {
            plan.event_to_assign = Some(ev_id.clone());
        }
    }

    plan.source = match parsed.image_base64.as_deref().map(str::trim) {
        Some(b64) if !b64.is_empty() => FaceSampleSource::Inline(decode_face_image_base64(b64)?),
        _ => event_id.map_or(
            FaceSampleSource::Placeholder,
            FaceSampleSource::EventSnapshot,
        ),
    };
    Ok(plan)
}

/// Validates and de-duplicates a batch assignment request.
///
/// Any invalid event id rejects the whole batch (no partial writes). Repeated ids are collapsed
/// in first-seen order, so submitting the same selection twice is idempotent: each event's
/// sample is stored as `<event_id>.jpg`, which overwrites instead of duplicating.
pub fn plan_face_batch_assignment(
    raw_name: &str,
    raw_event_ids: &[String],
    backfill_events: bool,
) -> Result<FaceBatchPlan, FaceServiceError> {
    let profile_name = validate_face_profile_name(raw_name)?;
    if raw_event_ids.len() > MAX_FACE_BATCH_ITEMS {
        return Err(FaceServiceError::BatchTooLarge {
            max: MAX_FACE_BATCH_ITEMS,
            requested: raw_event_ids.len(),
        });
    }
    let mut event_ids: Vec<String> = Vec::with_capacity(raw_event_ids.len());
    let mut duplicates_dropped = 0usize;
    for raw in raw_event_ids {
        let id = validate_face_event_id(raw)?;
        if event_ids.contains(&id) {
            duplicates_dropped += 1;
        } else {
            event_ids.push(id);
        }
    }
    if event_ids.is_empty() {
        return Err(FaceServiceError::EmptyBatch);
    }
    Ok(FaceBatchPlan {
        profile_name,
        event_ids,
        duplicates_dropped,
        backfill_events,
    })
}

/// Returns the operator-meaningful sub-label already stored on an event (top-level or `data`),
/// ignoring blanks and the `unknown` placeholder.
pub fn existing_event_sub_label(ev: &Value) -> Option<&str> {
    ev["sub_label"]
        .as_str()
        .or_else(|| ev["data"]["sub_label"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
}

/// Gallery backfill only labels events that have no meaningful identity yet, so a manual or
/// earlier assignment is never overwritten by a similarity match.
pub fn event_is_auto_assignable(ev: &Value) -> bool {
    existing_event_sub_label(ev).is_none()
}

/// Decides whether a gallery match may label an event automatically: it must be a known profile
/// with a finite score at or above the effective similarity threshold.
pub fn resolve_auto_assignment(
    face_match: Option<&FaceMatchResult>,
    configured_threshold: f32,
) -> Option<FaceAutoAssignment> {
    let m = face_match?;
    let threshold = effective_face_similarity_threshold(configured_threshold);
    if !m.is_known || !m.score.is_finite() || m.score < threshold {
        return None;
    }
    let sub_label = sanitize_face_profile_name(&m.sub_label)?;
    Some(FaceAutoAssignment {
        sub_label,
        score: f64::from(m.score),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ninjanvr_infer::DEFAULT_FACE_SIMILARITY_THRESHOLD;
    use serde_json::json;

    fn ids(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| (*s).to_string()).collect()
    }

    fn known(name: &str, score: f32) -> FaceMatchResult {
        FaceMatchResult {
            sub_label: name.to_string(),
            score,
            is_known: true,
        }
    }

    #[test]
    fn enrollment_request_parses_every_body_shape() {
        let empty = parse_face_enrollment_request(" Alice ", b"", 42).unwrap();
        assert_eq!(empty.profile_name, "Alice");
        assert_eq!(empty.sample_id, "enroll_42");
        assert_eq!(empty.source, FaceSampleSource::Placeholder);
        assert_eq!(empty.event_to_assign, None);
        assert!(!empty.backfill_events);

        let raw = parse_face_enrollment_request("Alice", b"\xff\xd8jpeg", 1).unwrap();
        assert_eq!(
            raw.source,
            FaceSampleSource::Inline(b"\xff\xd8jpeg".to_vec())
        );

        let from_event = parse_face_enrollment_request(
            "Alice",
            br#"  {"event_id":" ev_1 ","backfill_events":true}"#,
            1,
        )
        .unwrap();
        assert_eq!(from_event.sample_id, "ev_1");
        assert_eq!(from_event.event_to_assign.as_deref(), Some("ev_1"));
        assert_eq!(
            from_event.source,
            FaceSampleSource::EventSnapshot("ev_1".into())
        );
        assert!(from_event.backfill_events);

        let no_assign = parse_face_enrollment_request(
            "Alice",
            br#"{"eventId":"ev_2","assignSubLabel":false}"#,
            1,
        )
        .unwrap();
        assert_eq!(no_assign.sample_id, "ev_2");
        assert_eq!(no_assign.event_to_assign, None);

        let data_url = parse_face_enrollment_request(
            "Alice",
            br#"{"image":"data:image/jpeg;base64,aGVs\nbG8="}"#,
            1,
        )
        .unwrap();
        assert_eq!(data_url.source, FaceSampleSource::Inline(b"hello".to_vec()));
        assert_eq!(data_url.sample_id, "enroll_1");
    }

    #[test]
    fn enrollment_request_rejects_invalid_input() {
        for bad_name in [
            "", "   ", "unknown", "UNKNOWN", "../etc", ".hidden", "a/b", "!!!",
        ] {
            assert_eq!(
                parse_face_enrollment_request(bad_name, b"", 1),
                Err(FaceServiceError::InvalidProfileName),
                "{bad_name:?} must be rejected"
            );
        }
        assert_eq!(
            parse_face_enrollment_request("Alice", b"{not json", 1),
            Err(FaceServiceError::InvalidPayload)
        );
        assert_eq!(
            parse_face_enrollment_request("Alice", br#"{"event_id":"../../etc/passwd"}"#, 1),
            Err(FaceServiceError::InvalidEventId)
        );
        let too_long = format!(
            r#"{{"event_id":"{}"}}"#,
            "a".repeat(MAX_FACE_EVENT_ID_LEN + 1)
        );
        assert_eq!(
            parse_face_enrollment_request("Alice", too_long.as_bytes(), 1),
            Err(FaceServiceError::InvalidEventId)
        );
        assert_eq!(
            parse_face_enrollment_request("Alice", br#"{"image_base64":"%%%not-base64%%%"}"#, 1),
            Err(FaceServiceError::InvalidImageEncoding)
        );
        assert_eq!(
            parse_face_enrollment_request(
                "Alice",
                br#"{"image_base64":"data:image/png;base64,"}"#,
                1
            ),
            Err(FaceServiceError::InvalidImageEncoding)
        );
    }

    #[test]
    fn batch_plan_deduplicates_in_order_and_is_idempotent() {
        let plan = plan_face_batch_assignment(
            "bob",
            &ids(&["ev_b", " ev_a ", "ev_b", "ev_a", "ev_c"]),
            true,
        )
        .unwrap();
        assert_eq!(plan.profile_name, "bob");
        assert_eq!(plan.event_ids, ids(&["ev_b", "ev_a", "ev_c"]));
        assert_eq!(plan.duplicates_dropped, 2);
        assert!(plan.backfill_events);

        let replay = plan_face_batch_assignment("bob", &plan.event_ids, true).unwrap();
        assert_eq!(replay.event_ids, plan.event_ids);
        assert_eq!(replay.duplicates_dropped, 0);
    }

    #[test]
    fn batch_plan_rejects_invalid_input_without_partial_acceptance() {
        assert_eq!(
            plan_face_batch_assignment("bob", &[], false),
            Err(FaceServiceError::EmptyBatch)
        );
        assert_eq!(
            plan_face_batch_assignment("unknown", &ids(&["ev_1"]), false),
            Err(FaceServiceError::InvalidProfileName)
        );
        assert_eq!(
            plan_face_batch_assignment("bob", &ids(&["ev_1", "ev/2"]), false),
            Err(FaceServiceError::InvalidEventId)
        );
        assert_eq!(
            plan_face_batch_assignment("bob", &ids(&["ev_1", "  "]), false),
            Err(FaceServiceError::InvalidEventId)
        );
        let oversized: Vec<String> = (0..=MAX_FACE_BATCH_ITEMS)
            .map(|i| format!("ev_{i}"))
            .collect();
        assert_eq!(
            plan_face_batch_assignment("bob", &oversized, false),
            Err(FaceServiceError::BatchTooLarge {
                max: MAX_FACE_BATCH_ITEMS,
                requested: MAX_FACE_BATCH_ITEMS + 1,
            })
        );
        let at_cap: Vec<String> = (0..MAX_FACE_BATCH_ITEMS)
            .map(|i| format!("ev_{i}"))
            .collect();
        assert_eq!(
            plan_face_batch_assignment("bob", &at_cap, false)
                .unwrap()
                .event_ids
                .len(),
            MAX_FACE_BATCH_ITEMS
        );
    }

    #[test]
    fn auto_assignment_respects_similarity_threshold_boundaries() {
        // At the threshold matches; just below does not.
        assert_eq!(
            resolve_auto_assignment(Some(&known("Alice", 0.75)), 0.75).map(|a| a.sub_label),
            Some("Alice".to_string())
        );
        assert!(resolve_auto_assignment(Some(&known("Alice", 0.7499)), 0.75).is_none());

        // Non-finite / non-positive configured thresholds fall back to the infer default.
        for configured in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
            assert_eq!(
                effective_face_similarity_threshold(configured),
                DEFAULT_FACE_SIMILARITY_THRESHOLD
            );
            assert!(
                resolve_auto_assignment(
                    Some(&known("Alice", DEFAULT_FACE_SIMILARITY_THRESHOLD - 0.01)),
                    configured
                )
                .is_none()
            );
            assert!(
                resolve_auto_assignment(
                    Some(&known("Alice", DEFAULT_FACE_SIMILARITY_THRESHOLD)),
                    configured
                )
                .is_some()
            );
        }

        // Unknown, NaN-scored, or unsanitizable matches never auto-assign.
        let unknown = FaceMatchResult {
            sub_label: "unknown".into(),
            score: 0.99,
            is_known: false,
        };
        assert!(resolve_auto_assignment(Some(&unknown), 0.5).is_none());
        assert!(resolve_auto_assignment(Some(&known("Alice", f32::NAN)), 0.5).is_none());
        assert!(resolve_auto_assignment(Some(&known("../x", 0.99)), 0.5).is_none());
        assert!(resolve_auto_assignment(None, 0.5).is_none());

        let hit = resolve_auto_assignment(Some(&known("Alice", 0.9)), 0.5).unwrap();
        assert!((hit.score - 0.9).abs() < 1e-6);
    }

    #[test]
    fn only_unlabelled_events_are_auto_assignable() {
        assert!(event_is_auto_assignable(&json!({ "sub_label": null })));
        assert!(event_is_auto_assignable(&json!({ "sub_label": "  " })));
        assert!(event_is_auto_assignable(&json!({ "sub_label": "Unknown" })));
        assert!(event_is_auto_assignable(
            &json!({ "data": { "sub_label": "unknown" } })
        ));
        assert!(!event_is_auto_assignable(&json!({ "sub_label": "Alice" })));
        assert!(!event_is_auto_assignable(
            &json!({ "data": { "sub_label": " Bob " } })
        ));
        assert_eq!(
            existing_event_sub_label(&json!({ "data": { "sub_label": " Bob " } })),
            Some("Bob")
        );
    }

    #[test]
    fn batch_outcome_partitions_items_by_status() {
        let outcome = FaceBatchOutcome {
            canonical_name: "Alice".into(),
            items: vec![
                FaceBatchItemOutcome {
                    event_id: "a".into(),
                    status: FaceBatchItemStatus::Enrolled,
                },
                FaceBatchItemOutcome {
                    event_id: "b".into(),
                    status: FaceBatchItemStatus::LabeledOnly,
                },
                FaceBatchItemOutcome {
                    event_id: "c".into(),
                    status: FaceBatchItemStatus::MissingEvent,
                },
            ],
            sample_count: 1,
            backfilled_events: 0,
        };
        assert_eq!(outcome.assigned_event_ids(), ids(&["a", "b"]));
        assert_eq!(
            outcome.event_ids_with(FaceBatchItemStatus::MissingEvent),
            ids(&["c"])
        );
        assert_eq!(
            serde_json::to_value(FaceBatchItemStatus::LabeledOnly).unwrap(),
            json!("labeled_only")
        );
    }
}
