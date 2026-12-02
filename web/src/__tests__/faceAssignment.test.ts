import { describe, expect, test } from "bun:test";
import {
  buildReviewFaceBatchItems,
  resolveFaceAssignmentIntent,
  resolveFaceBatchTargetIds,
  reviewDetectionEventIds,
} from "../utils/faceAssignment";
import type { ReviewItem } from "../types/nvr";

function review(id: string, detections?: string[]): Pick<ReviewItem, "id" | "data"> {
  return { id, data: detections ? { detections } : {} } as Pick<ReviewItem, "id" | "data">;
}

describe("faceAssignment", () => {
  test("resolveFaceAssignmentIntent branches on input validity and batch selection", () => {
    expect(resolveFaceAssignmentIntent("  Erik ", 0)).toEqual({ kind: "single", name: "Erik" });
    expect(resolveFaceAssignmentIntent("Erik", 3)).toEqual({ kind: "batch-assign", name: "Erik" });
    expect(resolveFaceAssignmentIntent(null, 0)).toEqual({ kind: "single", name: null });
    expect(resolveFaceAssignmentIntent("", 0)).toEqual({ kind: "single", name: null });
    expect(resolveFaceAssignmentIntent(undefined, 2)).toEqual({ kind: "batch-clear" });
    expect(resolveFaceAssignmentIntent("   ", 2)).toEqual({ kind: "batch-clear" });
    for (const bad of ["unknown", "UNKNOWN", "../escape", "a/b", "!!!"]) {
      expect(resolveFaceAssignmentIntent(bad, 0)).toEqual({ kind: "invalid" });
      expect(resolveFaceAssignmentIntent(bad, 5)).toEqual({ kind: "invalid" });
    }
  });

  test("resolveFaceBatchTargetIds prefers the multi-selection and falls back to the focused item", () => {
    const selected = ["a", "b"];
    const targets = resolveFaceBatchTargetIds(selected, "focus");
    expect(targets).toEqual(["a", "b"]);
    expect(targets).not.toBe(selected);
    expect(resolveFaceBatchTargetIds([], "focus")).toEqual(["focus"]);
    expect(resolveFaceBatchTargetIds([], null)).toEqual([]);
    expect(resolveFaceBatchTargetIds([], undefined)).toEqual([]);
  });

  test("reviewDetectionEventIds trims detections and falls back to the review id", () => {
    expect(reviewDetectionEventIds(review("rev_1", [" det_1 ", "", "det_2"]), "rev_1")).toEqual([
      "det_1",
      "det_2",
    ]);
    expect(reviewDetectionEventIds(review("rev_1", ["  "]), "rev_1")).toEqual(["rev_1"]);
    expect(reviewDetectionEventIds(review("rev_1"), "rev_1")).toEqual(["rev_1"]);
    expect(reviewDetectionEventIds(undefined, "rev_x")).toEqual(["rev_x"]);
  });

  test("buildReviewFaceBatchItems keeps selection order and uses the first detection as primary", () => {
    const reviews = [review("rev_a", ["det_a1", "det_a2"]), review("rev_b")];
    expect(buildReviewFaceBatchItems(["rev_b", "rev_a", "rev_missing"], reviews)).toEqual([
      { id: "rev_b", primaryEventId: "rev_b", detectionEventIds: ["rev_b"] },
      { id: "rev_a", primaryEventId: "det_a1", detectionEventIds: ["det_a1", "det_a2"] },
      { id: "rev_missing", primaryEventId: "rev_missing", detectionEventIds: ["rev_missing"] },
    ]);
  });
});
