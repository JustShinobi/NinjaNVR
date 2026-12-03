/**
 * Viewport / tab-visibility guard for live MSE tiles.
 *
 * Dense video walls keep every `<LiveMsePlayer>` mounted (persistent stage: stable keys, no
 * unmount when a camera moves between grid, hero and dock). Mounted is not the same as decoding:
 * a tile scrolled out of the viewport, hidden by the dock overflow (`display: none`) or sitting in
 * a background tab should not hold a go2rtc WebSocket and an MSE decoder open. This guard turns
 * those visibility signals into debounced `suspend` / `resume` calls so short scrolls or quick tab
 * switches do not cause reconnect churn, while a tile that comes back into view resumes at once.
 */

/** Grace before a tile that left the viewport stops decoding (absorbs scroll jitter). */
export const LIVE_DECODE_OFFSCREEN_GRACE_MS = 3_000;
/** Grace before a background tab stops decoding (absorbs quick tab switches). */
export const LIVE_DECODE_HIDDEN_TAB_GRACE_MS = 30_000;
/** Pre-warm band so a tile reconnects slightly before it scrolls into view. */
export const LIVE_DECODE_VIEWPORT_ROOT_MARGIN = "200px 0px";

export interface LiveDecodeGuardSignals {
  /** Tile intersects the (margin-extended) viewport. */
  inViewport: boolean;
  /** `document.visibilityState !== "hidden"`. */
  documentVisible: boolean;
  /** Operator depends on this tile even when unseen (audible audio, push-to-talk in progress). */
  pinned: boolean;
}

export interface LiveDecodeGuardGrace {
  offscreenGraceMs: number;
  hiddenTabGraceMs: number;
}

function sanitizeGraceMs(value: number | undefined, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? Math.floor(value)
    : fallback;
}

/**
 * Returns `null` when the tile must keep decoding, otherwise the delay (ms) after which it should
 * be suspended. When several reasons apply, the shortest grace wins.
 */
export function resolveLiveDecodeSuspendDelayMs(
  signals: LiveDecodeGuardSignals,
  grace: Partial<LiveDecodeGuardGrace> = {}
): number | null {
  if (signals.pinned) return null;
  const offscreenGraceMs = sanitizeGraceMs(
    grace.offscreenGraceMs,
    LIVE_DECODE_OFFSCREEN_GRACE_MS
  );
  const hiddenTabGraceMs = sanitizeGraceMs(
    grace.hiddenTabGraceMs,
    LIVE_DECODE_HIDDEN_TAB_GRACE_MS
  );
  let delay: number | null = null;
  if (!signals.inViewport) delay = offscreenGraceMs;
  if (!signals.documentVisible) {
    delay = delay === null ? hiddenTabGraceMs : Math.min(delay, hiddenTabGraceMs);
  }
  return delay;
}

export interface LiveDecodeGuardTimers {
  setTimeout: (cb: () => void, ms: number) => number;
  clearTimeout: (id: number) => void;
  now: () => number;
}

export interface LiveDecodeGuardOptions extends Partial<LiveDecodeGuardGrace> {
  initialSignals: LiveDecodeGuardSignals;
  /**
   * Start parked (no decoding) until the first evaluation proves the tile is visible. Used when an
   * `IntersectionObserver` will report the initial intersection, so off-screen tiles of a dense
   * grid never open a stream at mount.
   */
  initiallySuspended?: boolean;
  onSuspend: () => void;
  onResume: () => void;
  timers?: LiveDecodeGuardTimers;
}

export interface LiveDecodeGuard {
  update: (next: Partial<LiveDecodeGuardSignals>) => void;
  isSuspended: () => boolean;
  getSignals: () => LiveDecodeGuardSignals;
  dispose: () => void;
}

const defaultTimers: LiveDecodeGuardTimers = {
  setTimeout: (cb, ms) => globalThis.setTimeout(cb, ms) as unknown as number,
  clearTimeout: (id) => globalThis.clearTimeout(id),
  now: () => Date.now(),
};

export function createLiveDecodeGuard(options: LiveDecodeGuardOptions): LiveDecodeGuard {
  const timers = options.timers ?? defaultTimers;
  const offscreenGraceMs = sanitizeGraceMs(
    options.offscreenGraceMs,
    LIVE_DECODE_OFFSCREEN_GRACE_MS
  );
  const hiddenTabGraceMs = sanitizeGraceMs(
    options.hiddenTabGraceMs,
    LIVE_DECODE_HIDDEN_TAB_GRACE_MS
  );
  let signals: LiveDecodeGuardSignals = { ...options.initialSignals };
  let suspended = Boolean(options.initiallySuspended);
  let disposed = false;
  let pendingTimer: number | null = null;
  let pendingDeadline = 0;
  // When each suspend condition began, so the grace is measured from its own start.
  let offscreenSince: number | null = signals.inViewport ? null : timers.now();
  let hiddenSince: number | null = signals.documentVisible ? null : timers.now();

  const clearPending = () => {
    if (pendingTimer !== null) {
      timers.clearTimeout(pendingTimer);
      pendingTimer = null;
    }
  };

  const resolveDeadline = (): number | null => {
    if (signals.pinned) return null;
    let deadline: number | null = null;
    if (offscreenSince !== null) {
      deadline = offscreenSince + offscreenGraceMs;
    }
    if (hiddenSince !== null) {
      const hiddenDeadline = hiddenSince + hiddenTabGraceMs;
      deadline = deadline === null ? hiddenDeadline : Math.min(deadline, hiddenDeadline);
    }
    return deadline;
  };

  const evaluate = () => {
    if (disposed) return;
    const deadline = resolveDeadline();
    if (deadline === null) {
      clearPending();
      if (suspended) {
        suspended = false;
        options.onResume();
      }
      return;
    }
    if (suspended) return;
    if (pendingTimer !== null && pendingDeadline === deadline) return;
    clearPending();
    pendingDeadline = deadline;
    pendingTimer = timers.setTimeout(() => {
      pendingTimer = null;
      evaluateExpiry();
    }, Math.max(0, deadline - timers.now()));
  };

  const evaluateExpiry = () => {
    if (disposed || suspended) return;
    const deadline = resolveDeadline();
    if (deadline === null) return;
    if (deadline > timers.now()) {
      evaluate();
      return;
    }
    suspended = true;
    options.onSuspend();
  };

  evaluate();

  return {
    update: (next) => {
      if (disposed) return;
      const now = timers.now();
      const merged = { ...signals, ...next };
      if (merged.inViewport !== signals.inViewport) {
        offscreenSince = merged.inViewport ? null : now;
      }
      if (merged.documentVisible !== signals.documentVisible) {
        hiddenSince = merged.documentVisible ? null : now;
      }
      signals = merged;
      evaluate();
    },
    isSuspended: () => suspended,
    getSignals: () => ({ ...signals }),
    dispose: () => {
      disposed = true;
      clearPending();
    },
  };
}
