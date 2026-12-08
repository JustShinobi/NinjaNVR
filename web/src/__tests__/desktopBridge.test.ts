import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, test } from "bun:test";
import { DesktopConnectionModal } from "../components/DesktopConnectionModal";
import { en } from "../i18n/en";
import { pt } from "../i18n/pt";
import {
  DesktopStatusPayload,
  formatFingerprintBlocks,
  formatUpdateByteProgress,
  isDesktopShellRuntime,
  normalizeDesktopServerUrl,
  subscribeDesktopEvents,
} from "../utils/desktopBridge";

describe("desktopBridge utilities & i18n parity", () => {
  test("normalizeDesktopServerUrl canonicalizes valid origins and rejects unsafe URLs", () => {
    expect(normalizeDesktopServerUrl("https://nvr.example.com:8971/api/config?x=1#y")).toBe(
      "https://nvr.example.com:8971"
    );
    expect(normalizeDesktopServerUrl("  nvr.example.com:8971/  ")).toBe(
      "https://nvr.example.com:8971"
    );
    expect(normalizeDesktopServerUrl("http://localhost:5000")).toBe(
      "http://localhost:5000"
    );
    expect(normalizeDesktopServerUrl("http://[::1]:8971/live")).toBe(
      "http://[::1]:8971"
    );
    expect(normalizeDesktopServerUrl("")).toBeNull();
    expect(normalizeDesktopServerUrl("   ")).toBeNull();
    expect(normalizeDesktopServerUrl("javascript:alert(1)")).toBeNull();
    expect(normalizeDesktopServerUrl("ftp://nvr.example.com")).toBeNull();
    expect(normalizeDesktopServerUrl("https://admin:secret@nvr.example.com")).toBeNull();
  });

  test("formatFingerprintBlocks formats hex SHA-256 into colon-delimited uppercase pairs", () => {
    expect(formatFingerprintBlocks("a1b2c3d4:e5f6")).toBe("A1:B2:C3:D4:E5:F6");
    expect(formatFingerprintBlocks("")).toBe("");
  });

  test("isDesktopShellRuntime defaults to false outside Tauri WebView", () => {
    expect(isDesktopShellRuntime()).toBe(false);
    const unsub = subscribeDesktopEvents(() => {});
    expect(typeof unsub).toBe("function");
    unsub();
  });

  test("formatUpdateByteProgress computes clamped percentage and megabyte labels", () => {
    const half = formatUpdateByteProgress(15 * 1024 * 1024, 30 * 1024 * 1024);
    expect(half.ratio).toBeCloseTo(0.5, 4);
    expect(half.label).toBe("50% (15.0 MB / 30.0 MB)");

    const over = formatUpdateByteProgress(40 * 1024 * 1024, 30 * 1024 * 1024);
    expect(over.ratio).toBe(1);

    const unknownTotal = formatUpdateByteProgress(5 * 1024 * 1024, null);
    expect(unknownTotal.ratio).toBeNull();
    expect(unknownTotal.label).toBe("5.0 MB");
  });

  test("desktop i18n keys match across English and Portuguese dictionaries", () => {
    expect(Object.keys(pt.desktop).sort()).toEqual(Object.keys(en.desktop).sort());
    for (const key of Object.keys(en.desktop) as Array<keyof typeof en.desktop>) {
      expect(en.desktop[key].trim().length).toBeGreaterThan(0);
      expect(pt.desktop[key].trim().length).toBeGreaterThan(0);
    }
  });

  test("DesktopConnectionModal renders self-update states, progress bar, and isolated single alert", () => {
    const baseStatus: DesktopStatusPayload = {
      desktop: true,
      version: "2.3.0-rc.23",
      active_profile_id: "srv_1",
      active_profile: {
        id: "srv_1",
        name: "HQ",
        url: "https://nvr.example.com:8971",
        trusted_tls_sha256: null,
        has_api_token: false,
        has_session_cookies: true,
      },
      profiles: [],
      minimize_to_tray: true,
      prevent_display_sleep: true,
      always_on_top: false,
      fullscreen: false,
      sso_in_progress: false,
      sso_completed_seq: 0,
      open_modal_seq: 0,
      update: {
        install_mode: "portable",
        current_version: "2.3.0-rc.23",
        include_prereleases: true,
        phase: "available",
        available: {
          tag_name: "v2.3.0-rc.24",
          version: "2.3.0-rc.24",
          prerelease: true,
          published_at: "2026-12-08T21:00:00Z",
          html_url: "https://github.com/JustShinobi/NinjaNVR/releases/tag/v2.3.0-rc.24",
          asset_name: "NinjaNVR-Console-2.3.0-rc.24-windows-x64-portable.exe",
          asset_size_bytes: 31457280,
          release_notes_excerpt: "### Features\n- Self-update support",
        },
        downloaded_bytes: 0,
        total_bytes: null,
        last_checked_epoch_ms: 1700000000000,
        error: null,
      },
    };

    const availableHtml = renderToStaticMarkup(
      React.createElement(DesktopConnectionModal, {
        status: baseStatus,
        open: true,
        onboardingRequired: false,
        onClose: () => {},
        onStatusChange: () => {},
      })
    );
    expect(availableHtml).toContain('data-testid="desktop-self-update-section"');
    expect(availableHtml).toContain('data-testid="desktop-install-update-btn"');
    expect(availableHtml).toContain("v2.3.0-rc.24");
    expect(availableHtml).toContain("PORTABLE");

    const downloadingHtml = renderToStaticMarkup(
      React.createElement(DesktopConnectionModal, {
        status: {
          ...baseStatus,
          update: {
            ...baseStatus.update,
            phase: "downloading",
            downloaded_bytes: 15728640,
            total_bytes: 31457280,
          },
        },
        open: true,
        onboardingRequired: false,
        onClose: () => {},
        onStatusChange: () => {},
      })
    );
    expect(downloadingHtml).toContain("50% (15.0 MB / 30.0 MB)");
    expect(downloadingHtml).toContain("scaleX(0.5000)");
    expect(downloadingHtml).not.toContain('data-testid="desktop-install-update-btn"');

    const errorHtml = renderToStaticMarkup(
      React.createElement(DesktopConnectionModal, {
        status: {
          ...baseStatus,
          update: {
            ...baseStatus.update,
            install_mode: "nsis_installer",
            phase: "error",
            error: "Checksum verification failed: SHA-256 mismatch",
          },
        },
        open: true,
        onboardingRequired: false,
        onClose: () => {},
        onStatusChange: () => {},
      })
    );
    expect(errorHtml).toContain("NSIS INSTALLER");
    expect(errorHtml).toContain("Checksum verification failed: SHA-256 mismatch");
    expect(errorHtml.match(/role="alert"/g)?.length).toBe(1);
  });

  test("subscribeDesktopEvents elects a single SSE leader and fans out once per window via BroadcastChannel", async () => {
    const g = globalThis as unknown as Record<string, unknown>;
    const prevWindow = g.window;
    const prevEventSource = g.EventSource;
    const prevNavigator = g.navigator;

    const createdSources: Array<{
      emitStatus: (payload: unknown) => void;
      closed: boolean;
    }> = [];

    class MockEventSource {
      closed = false;
      private listeners = new Map<string, Set<(ev: MessageEvent) => void>>();

      constructor(_url: string) {
        createdSources.push({
          emitStatus: (payload: unknown) => {
            const ev = { data: JSON.stringify(payload) } as MessageEvent;
            for (const fn of this.listeners.get("status") ?? []) {
              fn(ev);
            }
          },
          closed: false,
        });
      }

      addEventListener(type: string, fn: (ev: MessageEvent) => void) {
        let set = this.listeners.get(type);
        if (!set) {
          set = new Set();
          this.listeners.set(type, set);
        }
        set.add(fn);
      }

      removeEventListener(type: string, fn: (ev: MessageEvent) => void) {
        this.listeners.get(type)?.delete(fn);
      }

      close() {
        this.closed = true;
      }
    }

    let lockHeld = false;
    const lockQueue: Array<() => void> = [];
    const mockLocks = {
      request: (
        _name: string,
        opts: { signal?: AbortSignal },
        cb: () => Promise<void>
      ) =>
        new Promise<void>((resolve, reject) => {
          const run = () => {
            if (opts.signal?.aborted) {
              reject(new Error("AbortError"));
              return;
            }
            lockHeld = true;
            cb()
              .then(resolve, reject)
              .finally(() => {
                lockHeld = false;
                const next = lockQueue.shift();
                next?.();
              });
          };
          if (!lockHeld) {
            run();
          } else {
            lockQueue.push(run);
          }
        }),
    };

    try {
      g.window = { __NINJANVR_DESKTOP__: true };
      g.EventSource = MockEventSource;
      Object.defineProperty(globalThis, "navigator", {
        value: { locks: mockLocks },
        configurable: true,
      });

      let leaderCalls = 0;
      let followerCalls = 0;
      const unsubLeader = subscribeDesktopEvents(() => {
        leaderCalls += 1;
      });
      const unsubFollower = subscribeDesktopEvents(() => {
        followerCalls += 1;
      });

      await new Promise((r) => setTimeout(r, 15));
      expect(createdSources.length).toBe(1);

      createdSources[0].emitStatus({ desktop: true, version: "2.3.0-rc.24" });
      await new Promise((r) => setTimeout(r, 20));

      expect(leaderCalls).toBe(1);
      expect(followerCalls).toBe(1);

      unsubFollower();
      unsubLeader();
    } finally {
      g.window = prevWindow;
      g.EventSource = prevEventSource;
      Object.defineProperty(globalThis, "navigator", {
        value: prevNavigator,
        configurable: true,
      });
    }
  });
});
