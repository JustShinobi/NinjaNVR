import type { ReviewItem } from "../types/nvr";
import { normalizeFaceProfileName, type BatchAssignFaceItem } from "./forensicTriage";

/**
 * What a face-name submission from Review or Explore should do, decided once from the raw input
 * and the current multi-selection so both workspaces share the same branching rules.
 */
export type FaceAssignmentIntent =
  | { kind: "invalid" }
  | { kind: "batch-assign"; name: string }
  | { kind: "batch-clear" }
  | { kind: "single"; name: string | null };

export function resolveFaceAssignmentIntent(
  raw: string | null | undefined,
  batchSelectionCount: number
): FaceAssignmentIntent {
  const hasInput = typeof raw === "string" && raw.trim().length > 0;
  const name = hasInput ? normalizeFaceProfileName(raw) : "";
  if (hasInput && !name) return { kind: "invalid" };
  if (batchSelectionCount > 0) {
    return name ? { kind: "batch-assign", name } : { kind: "batch-clear" };
  }
  return { kind: "single", name: name || null };
}

/** Batch targets: the multi-selection when present, otherwise the focused item (if any). */
export function resolveFaceBatchTargetIds(
  selectedIds: ReadonlyArray<string>,
  focusedId: string | null | undefined
): string[] {
  if (selectedIds.length > 0) return [...selectedIds];
  return focusedId ? [focusedId] : [];
}

/** Trimmed, non-empty detection event ids of a review, falling back to the review id itself. */
export function reviewDetectionEventIds(
  review: Pick<ReviewItem, "data"> | null | undefined,
  fallbackId: string
): string[] {
  const dets = (review?.data?.detections || [])
    .map((d) => (d || "").trim())
    .filter((d) => d.length > 0);
  return dets.length > 0 ? dets : [fallbackId];
}

/** Maps selected review ids onto batch items whose primary event is the first detection. */
export function buildReviewFaceBatchItems(
  reviewIds: ReadonlyArray<string>,
  reviews: ReadonlyArray<Pick<ReviewItem, "id" | "data">>
): BatchAssignFaceItem[] {
  const byId = new Map(reviews.map((r) => [r.id, r] as const));
  return reviewIds.map((rid) => {
    const dets = reviewDetectionEventIds(byId.get(rid), rid);
    return { id: rid, primaryEventId: dets[0], detectionEventIds: dets };
  });
}
