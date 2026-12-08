export interface DesktopServerProfileView {
  id: string;
  name: string;
  url: string;
  trusted_tls_sha256: string | null;
  has_api_token: boolean;
  has_session_cookies: boolean;
}

export type DesktopInstallMode = "portable" | "nsis_installer";

export type DesktopUpdatePhase =
  | "idle"
  | "checking"
  | "up_to_date"
  | "available"
  | "downloading"
  | "verifying"
  | "installing"
  | "restarting"
  | "error";

export interface AvailableReleaseView {
  tag_name: string;
  version: string;
  prerelease: boolean;
  published_at: string | null;
  html_url: string | null;
  asset_name: string;
  asset_size_bytes: number;
  release_notes_excerpt: string | null;
}

export interface DesktopUpdateSnapshot {
  install_mode: DesktopInstallMode;
  current_version: string;
  include_prereleases: boolean;
  phase: DesktopUpdatePhase;
  available: AvailableReleaseView | null;
  downloaded_bytes: number;
  total_bytes: number | null;
  last_checked_epoch_ms: number | null;
  error: string | null;
}

export interface DesktopStatusPayload {
  desktop: boolean;
  version: string;
  active_profile_id: string | null;
  active_profile: DesktopServerProfileView | null;
  profiles: DesktopServerProfileView[];
  minimize_to_tray: boolean;
  prevent_display_sleep: boolean;
  always_on_top: boolean;
  fullscreen: boolean;
  sso_in_progress: boolean;
  sso_completed_seq: number;
  open_modal_seq: number;
  update: DesktopUpdateSnapshot;
}

export interface DesktopProbeResult {
  reachable: boolean;
  normalized_url: string;
  server_version?: string | null;
  auth_enabled?: boolean;
  oidc_enabled?: boolean;
  untrusted_tls?: {
    sha256_fingerprint: string;
    subject: string;
  } | null;
  error?: string | null;
}

export interface SaveDesktopProfileInput {
  id?: string | null;
  name: string;
  url: string;
  api_token?: string | null;
  clear_api_token?: boolean;
  trusted_tls_sha256?: string | null;
  activate?: boolean;
}

export type DesktopWindowAction =
  | { action: "toggle_fullscreen" }
  | { action: "set_always_on_top"; enabled: boolean }
  | { action: "set_prevent_display_sleep"; enabled: boolean }
  | { action: "set_minimize_to_tray"; enabled: boolean }
  | { action: "set_update_include_prereleases"; enabled: boolean }
  | { action: "spawn_wall_window" };

declare global {
  interface Window {
    __NINJANVR_DESKTOP__?: boolean;
  }
}

export function isDesktopShellRuntime(): boolean {
  return typeof window !== "undefined" && window.__NINJANVR_DESKTOP__ === true;
}

/**
 * Normalizes a candidate NinjaNVR server URL into a canonical `http(s)://host[:port]` origin,
 * rejecting credentials (`user:pass@`), non-HTTP(S) schemes, or malformed hosts.
 */
export function normalizeDesktopServerUrl(rawInput: string): string | null {
  const trimmed = rawInput.trim();
  if (!trimmed) return null;
  const withScheme = /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(trimmed)
    ? trimmed
    : `https://${trimmed}`;
  let parsed: URL;
  try {
    parsed = new URL(withScheme);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return null;
  }
  if (parsed.username || parsed.password || !parsed.hostname) {
    return null;
  }
  return `${parsed.protocol}//${parsed.host}`;
}

export function formatFingerprintBlocks(hexFingerprint: string): string {
  const clean = hexFingerprint.replace(/[^0-9a-fA-F]/g, "").toUpperCase();
  if (!clean) return "";
  const pairs: string[] = [];
  for (let i = 0; i < clean.length; i += 2) {
    pairs.push(clean.slice(i, i + 2));
  }
  return pairs.join(":");
}

async function desktopJsonRequest<T>(
  path: string,
  init?: RequestInit
): Promise<T> {
  const res = await fetch(path, {
    ...init,
    credentials: "include",
    headers: {
      "Content-Type": "application/json",
      ...(init?.headers ?? {}),
    },
  });
  const payload = (await res.json().catch(() => null)) as
    | (T & { message?: string })
    | null;
  if (!res.ok || !payload) {
    const msg =
      (payload && typeof payload.message === "string" && payload.message) ||
      `HTTP ${res.status} (${path})`;
    throw new Error(msg);
  }
  return payload;
}

export async function fetchDesktopStatus(): Promise<DesktopStatusPayload | null> {
  if (!isDesktopShellRuntime()) return null;
  try {
    return await desktopJsonRequest<DesktopStatusPayload>("/__desktop/status", {
      method: "GET",
    });
  } catch {
    return null;
  }
}

export async function probeDesktopServer(
  url: string,
  trustedTlsSha256?: string | null,
  apiToken?: string | null
): Promise<DesktopProbeResult> {
  return desktopJsonRequest<DesktopProbeResult>("/__desktop/probe", {
    method: "POST",
    body: JSON.stringify({
      url,
      trusted_tls_sha256: trustedTlsSha256 ?? null,
      api_token: apiToken ?? null,
    }),
  });
}

export async function saveDesktopProfile(
  input: SaveDesktopProfileInput
): Promise<DesktopStatusPayload> {
  return desktopJsonRequest<DesktopStatusPayload>("/__desktop/profiles", {
    method: "POST",
    body: JSON.stringify(input),
  });
}

export async function activateDesktopProfile(
  profileId: string
): Promise<DesktopStatusPayload> {
  return desktopJsonRequest<DesktopStatusPayload>(
    `/__desktop/profiles/${encodeURIComponent(profileId)}/activate`,
    { method: "POST", body: "{}" }
  );
}

export async function deleteDesktopProfile(
  profileId: string
): Promise<DesktopStatusPayload> {
  return desktopJsonRequest<DesktopStatusPayload>(
    `/__desktop/profiles/${encodeURIComponent(profileId)}`,
    { method: "DELETE" }
  );
}

export async function invokeDesktopWindowAction(
  payload: DesktopWindowAction
): Promise<DesktopStatusPayload> {
  return desktopJsonRequest<DesktopStatusPayload>("/__desktop/window", {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function startDesktopSsoLogin(): Promise<{ started: boolean }> {
  return desktopJsonRequest<{ started: boolean }>("/__desktop/auth/sso-start", {
    method: "POST",
    body: "{}",
  });
}

export async function checkDesktopUpdate(
  includePrereleases?: boolean
): Promise<DesktopStatusPayload> {
  const body =
    typeof includePrereleases === "boolean"
      ? JSON.stringify({ include_prereleases: includePrereleases })
      : "{}";
  return desktopJsonRequest<DesktopStatusPayload>("/__desktop/update/check", {
    method: "POST",
    body,
  });
}

export async function installDesktopUpdate(): Promise<DesktopStatusPayload> {
  return desktopJsonRequest<DesktopStatusPayload>("/__desktop/update/install", {
    method: "POST",
    body: "{}",
  });
}

export function formatUpdateByteProgress(
  downloadedBytes: number,
  totalBytes: number | null
): { ratio: number | null; label: string } {
  const safeDown = Math.max(0, downloadedBytes);
  const toMb = (b: number) => `${(b / (1024 * 1024)).toFixed(1)} MB`;
  if (totalBytes && totalBytes > 0) {
    const clampedRatio = Math.min(1, Math.max(0, safeDown / totalBytes));
    const pct = Math.round(clampedRatio * 100);
    return {
      ratio: clampedRatio,
      label: `${pct}% (${toMb(safeDown)} / ${toMb(totalBytes)})`,
    };
  }
  return {
    ratio: null,
    label: toMb(safeDown),
  };
}

const DESKTOP_EVENTS_BROADCAST_CHANNEL = "ninjanvr-desktop-events";
const DESKTOP_SSE_LEADER_LOCK = "ninjanvr-desktop-sse-leader";

function openDirectDesktopSse(
  onPayload: (payload: DesktopStatusPayload) => void
): () => void {
  const es = new EventSource("/__desktop/events", { withCredentials: true });
  const handler = (ev: MessageEvent) => {
    try {
      const parsed = JSON.parse(String(ev.data)) as DesktopStatusPayload;
      if (parsed && parsed.desktop) {
        onPayload(parsed);
      }
    } catch {
      // Ignore malformed SSE keep-alive or transient payload
    }
  };
  es.addEventListener("status", handler as EventListener);
  return () => {
    es.removeEventListener("status", handler as EventListener);
    es.close();
  };
}

export function subscribeDesktopEvents(
  onStatus: (payload: DesktopStatusPayload) => void
): () => void {
  if (!isDesktopShellRuntime() || typeof EventSource === "undefined") {
    return () => {};
  }

  const hasWebLocks =
    typeof navigator !== "undefined" &&
    typeof navigator.locks?.request === "function";
  const hasBroadcast = typeof BroadcastChannel !== "undefined";

  if (!hasWebLocks || !hasBroadcast) {
    return openDirectDesktopSse(onStatus);
  }

  let disposed = false;
  let closeLeaderSse: (() => void) | null = null;
  let releaseLeaderLock: (() => void) | null = null;
  const abortCtrl = new AbortController();
  const channel = new BroadcastChannel(DESKTOP_EVENTS_BROADCAST_CHANNEL);
  channel.onmessage = (ev: MessageEvent<DesktopStatusPayload>) => {
    if (!disposed && ev.data && ev.data.desktop) {
      onStatus(ev.data);
    }
  };

  void navigator.locks
    .request(
      DESKTOP_SSE_LEADER_LOCK,
      { mode: "exclusive", signal: abortCtrl.signal },
      async () => {
        if (disposed) return;
        closeLeaderSse = openDirectDesktopSse((payload) => {
          if (disposed) return;
          onStatus(payload);
          try {
            channel.postMessage(payload);
          } catch {
            // Ignore closed channel during teardown
          }
        });
        await new Promise<void>((resolve) => {
          if (disposed) {
            resolve();
            return;
          }
          releaseLeaderLock = resolve;
        });
        closeLeaderSse?.();
        closeLeaderSse = null;
      }
    )
    .catch(() => {
      // Aborted while waiting as follower window; nothing to do.
    });

  return () => {
    disposed = true;
    abortCtrl.abort();
    closeLeaderSse?.();
    closeLeaderSse = null;
    releaseLeaderLock?.();
    releaseLeaderLock = null;
    channel.close();
  };
}


