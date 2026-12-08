import { describe, expect, test } from "bun:test";
import { en } from "../i18n/en";
import { pt } from "../i18n/pt";
import {
  formatFingerprintBlocks,
  isDesktopShellRuntime,
  normalizeDesktopServerUrl,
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
  });

  test("desktop i18n keys match across English and Portuguese dictionaries", () => {
    expect(Object.keys(pt.desktop).sort()).toEqual(Object.keys(en.desktop).sort());
    for (const key of Object.keys(en.desktop) as Array<keyof typeof en.desktop>) {
      expect(en.desktop[key].trim().length).toBeGreaterThan(0);
      expect(pt.desktop[key].trim().length).toBeGreaterThan(0);
    }
  });
});
