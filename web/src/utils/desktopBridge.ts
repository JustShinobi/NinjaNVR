export interface DesktopServerProfileView {
  id: string;
  name: string;
  url: string;
  trusted_tls_sha256: string | null;
  has_api_token: boolean;
  has_session_cookies: boolean;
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

