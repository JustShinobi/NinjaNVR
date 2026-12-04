import { describe, expect, test } from "bun:test";
import {
  LIVE_DECODE_HIDDEN_TAB_GRACE_MS,
  LIVE_DECODE_OFFSCREEN_GRACE_MS,
  createLiveDecodeGuard,
  type LiveDecodeGuardSignals,
  type LiveDecodeGuardTimers,
} from "../utils/liveDecodeGuard";

interface PendingTimer {
  at: number;
  cb: () => void;
}

function createFakeClock() {
  let nowMs = 1_000;
  let nextId = 1;
  const pending = new Map<number, PendingTimer>();
  const timers: LiveDecodeGuardTimers = {
    setTimeout: (cb, ms) => {
      const id = nextId++;
      pending.set(id, { at: nowMs + ms, cb });
      return id;
    },
    clearTimeout: (id) => {
      pending.delete(id);
    },
    now: () => nowMs,
  };
  const advance = (ms: number) => {
    const target = nowMs + ms;
    for (;;) {
      let nextId: number | null = null;
      let nextTimer: PendingTimer | null = null;
      for (const [id, timer] of pending.entries()) {
        if (timer.at <= target && (nextTimer === null || timer.at < nextTimer.at)) {
          nextId = id;
          nextTimer = timer;
        }
      }
      if (nextId === null || nextTimer === null) break;
      pending.delete(nextId);
      nowMs = nextTimer.at;
      nextTimer.cb();
    }
    nowMs = target;
  };
  return { timers, advance, pending };
}

const visible: LiveDecodeGuardSignals = {
  inViewport: true,
  documentVisible: true,
  pinned: false,
};

function setup(initialSignals: LiveDecodeGuardSignals = visible, initiallySuspended = false) {
  const clock = createFakeClock();
  const calls: string[] = [];
  const guard = createLiveDecodeGuard({
    initialSignals,
    initiallySuspended,
    timers: clock.timers,
    onSuspend: () => calls.push("suspend"),
    onResume: () => calls.push("resume"),
  });
  return { clock, calls, guard };
}

describe("createLiveDecodeGuard", () => {
  test("visible tiles keep decoding indefinitely", () => {
    const { clock, calls } = setup();
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS * 10);
    expect(calls).toEqual([]);
    expect(clock.pending.size).toBe(0);
  });

  test("invalid grace overrides fall back to the defaults", () => {
    for (const offscreenGraceMs of [Number.NaN, -5, Number.POSITIVE_INFINITY]) {
      const clock = createFakeClock();
      const calls: string[] = [];
      const guard = createLiveDecodeGuard({
        initialSignals: visible,
        offscreenGraceMs,
        timers: clock.timers,
        onSuspend: () => calls.push("suspend"),
        onResume: () => calls.push("resume"),
      });
      guard.update({ inViewport: false });
      clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS - 1);
      expect(calls).toEqual([]);
      clock.advance(1);
      expect(calls).toEqual(["suspend"]);
    }
  });

  test("custom grace overrides are honoured", () => {
    const clock = createFakeClock();
    const calls: string[] = [];
    const guard = createLiveDecodeGuard({
      initialSignals: visible,
      offscreenGraceMs: 0,
      timers: clock.timers,
      onSuspend: () => calls.push("suspend"),
      onResume: () => calls.push("resume"),
    });
    guard.update({ inViewport: false });
    clock.advance(0);
    expect(calls).toEqual(["suspend"]);
  });

  test("a tile that leaves the viewport is suspended only after the off-screen grace", () => {
    const { clock, calls, guard } = setup();
    guard.update({ inViewport: false });
    clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS - 1);
    expect(calls).toEqual([]);
    clock.advance(1);
    expect(calls).toEqual(["suspend"]);
    expect(guard.isSuspended()).toBe(true);
  });

  test("a short scroll out and back in never suspends (no reconnect churn)", () => {
    const { clock, calls, guard } = setup();
    guard.update({ inViewport: false });
    clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS / 2);
    guard.update({ inViewport: true });
    clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS * 4);
    expect(calls).toEqual([]);
    expect(clock.pending.size).toBe(0);
  });

  test("a parked tile resumes immediately when it scrolls back into view", () => {
    const { clock, calls, guard } = setup();
    guard.update({ inViewport: false });
    clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS);
    guard.update({ inViewport: true });
    expect(calls).toEqual(["suspend", "resume"]);
    expect(guard.isSuspended()).toBe(false);
  });

  test("a background tab suspends after the hidden-tab grace and resumes on return", () => {
    const { clock, calls, guard } = setup();
    guard.update({ documentVisible: false });
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS - 1);
    expect(calls).toEqual([]);
    clock.advance(1);
    expect(calls).toEqual(["suspend"]);
    guard.update({ documentVisible: true });
    expect(calls).toEqual(["suspend", "resume"]);
  });

  test("grace is measured from when each condition began, earliest deadline wins", () => {
    const { clock, calls, guard } = setup();
    guard.update({ documentVisible: false });
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS - 1_000);
    guard.update({ inViewport: false });
    // The hidden-tab deadline (1s away) is earlier than the fresh off-screen one (3s away).
    clock.advance(1_000);
    expect(calls).toEqual(["suspend"]);
  });

  test("clearing the shorter condition falls back to the longer one's deadline", () => {
    const { clock, calls, guard } = setup();
    guard.update({ inViewport: false, documentVisible: false });
    clock.advance(LIVE_DECODE_OFFSCREEN_GRACE_MS - 1);
    // Back in view while the tab is still hidden: the hidden-tab grace now governs.
    guard.update({ inViewport: true });
    clock.advance(1);
    expect(calls).toEqual([]);
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS - LIVE_DECODE_OFFSCREEN_GRACE_MS);
    expect(calls).toEqual(["suspend"]);
  });

  test("pinned tiles (audible / push-to-talk) never suspend, and pinning a parked tile resumes it", () => {
    const { clock, calls, guard } = setup();
    guard.update({ pinned: true, inViewport: false, documentVisible: false });
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS * 2);
    expect(calls).toEqual([]);
    guard.update({ pinned: false });
    clock.advance(0);
    // Off-screen since well before unpinning: the grace already elapsed.
    expect(calls).toEqual(["suspend"]);
    guard.update({ pinned: true });
    expect(calls).toEqual(["suspend", "resume"]);
  });

  test("initially parked guard stays parked off-screen and resumes once visible", () => {
    const { clock, calls, guard } = setup({ ...visible, inViewport: false }, true);
    expect(guard.isSuspended()).toBe(true);
    guard.update({ inViewport: false });
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS);
    expect(calls).toEqual([]);
    guard.update({ inViewport: true });
    expect(calls).toEqual(["resume"]);
  });

  test("initially parked guard with visible signals resumes at creation", () => {
    const { calls, guard } = setup(visible, true);
    expect(calls).toEqual(["resume"]);
    expect(guard.isSuspended()).toBe(false);
  });

  test("dispose() cancels the pending suspend and ignores later updates", () => {
    const { clock, calls, guard } = setup();
    guard.update({ inViewport: false });
    guard.dispose();
    clock.advance(LIVE_DECODE_HIDDEN_TAB_GRACE_MS);
    guard.update({ inViewport: true });
    expect(calls).toEqual([]);
    expect(clock.pending.size).toBe(0);
  });
});
