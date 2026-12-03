import React, { useCallback, useEffect, useRef, useState } from "react";
import Hls from "hls.js";
import { Camera, ChevronLeft, ChevronRight, Mic, MicOff } from "lucide-react";
import { useI18n } from "../i18n";
import { CameraConfig } from "../types/nvr";
import { resolveRealCameraSource, useNvrStore } from "../store/useNvrStore";
import {
  LiveStreamQualityMode,
  formatRelTime,
  formatTs,
  resolveEffectiveTheme,
} from "../utils/format";

export { resolveRealCameraSource };
import {
  resolveCanvasThemePalette,
  subscribePrefersLightScheme,
  toCanvasTranslucentFill,
} from "../utils/themeTokens";
import {
  getCachedCameraHardware,
  resolveCameraPushToTalkCapability,
} from "../utils/cameraCapabilities";
import {
  createDomMsePlatformAdapter,
  createMseDualSlotSessionController,
  MseDualSlotSessionController,
  prewarmStream,
  resolveLivePosterUrl,
  VideoSlotIndex,
} from "../utils/msePlayerEngine";
import { resolveVodSeekAction } from "../utils/archivePlayback";
import {
  LIVE_DECODE_VIEWPORT_ROOT_MARGIN,
  createLiveDecodeGuard,
  type LiveDecodeGuard,
} from "../utils/liveDecodeGuard";
import type { TrimScrubChannel } from "../utils/exportClipFlow";
import type { DisplayedMediaInfo, DisplayedStreamVariant } from "../utils/liveTileHud";

export interface PushToTalkTrackLike {
  stop: () => void;
  kind?: string;
  enabled?: boolean;
}

export interface PushToTalkStreamLike {
  getTracks: () => PushToTalkTrackLike[];
}

export interface PushToTalkPeerConnectionLike {
  addTrack?: (track: PushToTalkTrackLike, stream: PushToTalkStreamLike) => unknown;
  createOffer?: () => Promise<{ type?: string; sdp?: string }>;
  setLocalDescription?: (desc: { type?: string; sdp?: string }) => Promise<void>;
  setRemoteDescription?: (desc: { type: "answer"; sdp: string }) => Promise<void>;
  localDescription?: { type?: string; sdp?: string } | null;
  close: () => void;
}

export interface PushToTalkDependencies {
  mode?: "webrtc" | "cgi_alaw" | null;
  getUserMedia?: (constraints: { audio: boolean }) => Promise<PushToTalkStreamLike>;
  createPeerConnection?: () => PushToTalkPeerConnectionLike;
  fetchImpl?: (
    url: string,
    init: {
      method: string;
      headers: Record<string, string>;
      credentials?: RequestCredentials;
      body: string;
    }
  ) => Promise<{ ok: boolean; status: number; text: () => Promise<string> }>;
}

export interface ActivePushToTalkSession {
  camera: string;
  stream: PushToTalkStreamLike;
  pc: PushToTalkPeerConnectionLike;
  answerSdp: string;
  stop: () => void;
}

export type PushToTalkState = "idle" | "connecting" | "talking" | "error";

export interface PushToTalkController {
  getState: () => PushToTalkState;
  getError: () => string | null;
  press: () => Promise<boolean>;
  release: () => void;
  unmount: () => void;
}

/**
 * Deterministically stops every microphone MediaStreamTrack and closes the
 * auxiliary WebRTC RTCPeerConnection so macOS/iOS/Android immediately extinguish
 * the system microphone-in-use indicator without touching the MSE video stream.
 */
export function closePushToTalkSession(
  stream: PushToTalkStreamLike | null | undefined,
  pc: PushToTalkPeerConnectionLike | null | undefined
): void {
  if (stream && typeof stream.getTracks === "function") {
    stream.getTracks().forEach((track) => {
      try {
        track.stop();
      } catch {
        // Ensure every track's .stop() is attempted even if one throws
      }
    });
  }
  if (pc && typeof pc.close === "function") {
    try {
      pc.close();
    } catch {
      // ignore close errors on already-closed peer connection
    }
  }
}

/**
 * Opens a lightweight auxiliary WebRTC backchannel session to `/api/go2rtc/webrtc?src=<camera>`
 * carrying only the local microphone audio track while leaving `<LiveMsePlayer>` uninterrupted.
 * Automatically releases all microphone tracks and closes the peer connection on any signaling failure.
 */
export async function startPushToTalkSession(
  camera: string,
  deps?: PushToTalkDependencies
): Promise<ActivePushToTalkSession> {
  const getUserMedia =
    deps?.getUserMedia ??
    ((constraints: { audio: boolean }) => {
      if (
        typeof navigator === "undefined" ||
        !navigator.mediaDevices ||
        typeof navigator.mediaDevices.getUserMedia !== "function"
      ) {
        return Promise.reject(
          new Error("Microphone capture (getUserMedia) is unavailable in this browser context")
        );
      }
      return navigator.mediaDevices.getUserMedia(constraints);
    });

  const createPeerConnection: () => PushToTalkPeerConnectionLike =
    deps?.createPeerConnection ??
    (() => {
      if (typeof RTCPeerConnection === "undefined") {
        throw new Error("RTCPeerConnection is unavailable in this browser context");
      }
      const nativePc = new RTCPeerConnection();
      return {
        get localDescription() {
          return nativePc.localDescription;
        },
        addTrack(track, mediaStream) {
          return nativePc.addTrack(
            track as MediaStreamTrack,
            mediaStream as MediaStream
          );
        },
        createOffer() {
          return nativePc.createOffer();
        },
        setLocalDescription(desc) {
          return nativePc.setLocalDescription(desc as RTCLocalSessionDescriptionInit);
        },
        setRemoteDescription(desc) {
          return nativePc.setRemoteDescription(desc);
        },
        close() {
          nativePc.close();
        },
      };
    });

  const fetchImpl =
    deps?.fetchImpl ??
    ((url, init) => fetch(url, init as RequestInit));

  const stream = await getUserMedia({ audio: true });
  let pc: PushToTalkPeerConnectionLike | null = null;

  if (deps?.mode === "cgi_alaw") {
    const encodeBytesToBase64 = (bytes: Uint8Array): string => {
      let bin = "";
      for (let i = 0; i < bytes.length; i++) {
        bin += String.fromCharCode(bytes[i]);
      }
      if (typeof btoa === "function") {
        return btoa(bin);
      }
      return bin;
    };

    try {
      const silenceProbeB64 = encodeBytesToBase64(new Uint8Array(320));
      const resp = await fetchImpl(
        `/api/${encodeURIComponent(camera)}/audio/talkback`,
        {
          method: "POST",
          headers: { "Content-Type": "audio/pcm;base64" },
          credentials: "include",
          body: silenceProbeB64,
        }
      );
      if (!resp.ok) {
        throw new Error(`HTTP audio talkback failed (${resp.status})`);
      }

      // Attach live WebAudio microphone capture when running in a browser context
      let audioCleanup: (() => void) | null = null;
      const AudioCtxCtor =
        typeof window !== "undefined"
          ? window.AudioContext ||
            (window as unknown as { webkitAudioContext?: typeof AudioContext })
              .webkitAudioContext
          : undefined;
      if (AudioCtxCtor) {
        try {
          const ctx = new AudioCtxCtor({ sampleRate: 8000 });
          const src = ctx.createMediaStreamSource(
            stream as unknown as MediaStream
          );
          const proc = ctx.createScriptProcessor(2048, 1, 1);
          let stopped = false;
          let inFlight = false;
          const pendingChunks: Uint8Array[] = [];

          const flushPendingAudio = async () => {
            if (inFlight || stopped || pendingChunks.length === 0) return;
            inFlight = true;
            try {
              while (!stopped && pendingChunks.length > 0) {
                const batch = pendingChunks.splice(0, pendingChunks.length);
                let totalLen = 0;
                for (const c of batch) totalLen += c.length;
                const merged = new Uint8Array(totalLen);
                let offset = 0;
                for (const c of batch) {
                  merged.set(c, offset);
                  offset += c.length;
                }
                const payloadB64 = encodeBytesToBase64(merged);
                await fetchImpl(
                  `/api/${encodeURIComponent(camera)}/audio/talkback`,
                  {
                    method: "POST",
                    headers: { "Content-Type": "audio/pcm;base64" },
                    credentials: "include",
                    body: payloadB64,
                  }
                ).catch(() => {});
              }
            } finally {
              inFlight = false;
            }
          };

          proc.onaudioprocess = (ev) => {
            if (stopped) return;
            const ch = ev.inputBuffer.getChannelData(0);
            if (!ch || ch.length === 0) return;
            const inRate =
              typeof ctx.sampleRate === "number" && ctx.sampleRate > 8000
                ? ctx.sampleRate
                : 8000;
            const step = inRate / 8000;
            const outSamples = Math.max(1, Math.floor(ch.length / step));
            const bytes = new Uint8Array(outSamples * 2);
            for (let i = 0; i < outSamples; i++) {
              const srcIdx = Math.min(ch.length - 1, Math.floor(i * step));
              const s = Math.max(-1, Math.min(1, ch[srcIdx]));
              const v = s < 0 ? Math.round(s * 32768) : Math.round(s * 32767);
              bytes[i * 2] = v & 0xff;
              bytes[i * 2 + 1] = (v >> 8) & 0xff;
            }
            if (pendingChunks.length >= 8) {
              pendingChunks.shift();
            }
            pendingChunks.push(bytes);
            void flushPendingAudio();
          };
          src.connect(proc);
          proc.connect(ctx.destination);
          audioCleanup = () => {
            stopped = true;
            pendingChunks.length = 0;
            try {
              proc.disconnect();
              src.disconnect();
              void ctx.close();
            } catch {
              // ignore
            }
          };
        } catch {
          // AudioContext optional in non-DOM/restricted contexts
        }
      }

      const cgiPc: PushToTalkPeerConnectionLike = {
        close() {
          audioCleanup?.();
        },
      };
      return {
        camera,
        stream,
        pc: cgiPc,
        answerSdp: "cgi_alaw",
        stop: () => closePushToTalkSession(stream, cgiPc),
      };
    } catch (err) {
      closePushToTalkSession(stream, null);
      throw err;
    }
  }

  try {
    const activePc = createPeerConnection();
    pc = activePc;
    for (const track of stream.getTracks()) {
      activePc.addTrack?.(track, stream);
    }

    const offer = (await activePc.createOffer?.()) ?? {
      type: "offer",
      sdp: "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendonly\r\n",
    };
    await activePc.setLocalDescription?.(offer);

    const offerSdp =
      activePc.localDescription?.sdp ||
      offer.sdp ||
      "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendonly\r\n";

    const resp = await fetchImpl(
      `/api/go2rtc/webrtc?src=${encodeURIComponent(camera)}`,
      {
        method: "POST",
        headers: { "Content-Type": "application/sdp" },
        credentials: "include",
        body: offerSdp,
      }
    );

    if (!resp.ok) {
      throw new Error(`WebRTC backchannel signaling failed (${resp.status})`);
    }

    const answerSdp = await resp.text();
    if (!answerSdp || !answerSdp.trim()) {
      throw new Error("Empty SDP answer from go2rtc WebRTC proxy");
    }

    await activePc.setRemoteDescription?.({ type: "answer", sdp: answerSdp });

    return {
      camera,
      stream,
      pc: activePc,
      answerSdp,
      stop: () => closePushToTalkSession(stream, activePc),
    };
  } catch (err) {
    closePushToTalkSession(stream, pc);
    throw err;
  }
}

/**
 * Stateful Push-to-Talk lifecycle controller that guarantees deterministic
 * microphone track release on pointer release, SDP failure, or component unmount.
 */
export function createPushToTalkController(
  camera: string,
  deps?: PushToTalkDependencies,
  onStateChange?: (state: PushToTalkState, error: string | null) => void
): PushToTalkController {
  let state: PushToTalkState = "idle";
  let error: string | null = null;
  let activeStream: PushToTalkStreamLike | null = null;
  let activePc: PushToTalkPeerConnectionLike | null = null;
  let sessionToken = 0;
  let unmounted = false;

  const notify = (nextState: PushToTalkState, nextError: string | null = null) => {
    state = nextState;
    error = nextError;
    if (!unmounted) {
      onStateChange?.(state, error);
    }
  };

  const closedObjects = new WeakSet<object>();
  const closeOnce = (
    streamToClose: PushToTalkStreamLike | null | undefined,
    pcToClose: PushToTalkPeerConnectionLike | null | undefined
  ) => {
    const filteredStream =
      streamToClose && !closedObjects.has(streamToClose) ? streamToClose : null;
    const filteredPc =
      pcToClose && !closedObjects.has(pcToClose) ? pcToClose : null;
    if (filteredStream) closedObjects.add(filteredStream);
    if (filteredPc) closedObjects.add(filteredPc);
    if (filteredStream || filteredPc) {
      closePushToTalkSession(filteredStream, filteredPc);
    }
  };

  const cleanupActive = () => {
    const streamToClose = activeStream;
    const pcToClose = activePc;
    activeStream = null;
    activePc = null;
    closeOnce(streamToClose, pcToClose);
  };

  return {
    getState: () => state,
    getError: () => error,
    press: async () => {
      if (unmounted || state === "connecting" || state === "talking") {
        return false;
      }
      cleanupActive();
      const myToken = ++sessionToken;
      notify("connecting", null);

      try {
        const baseGetUserMedia = deps?.getUserMedia;
        const baseCreatePc = deps?.createPeerConnection;
        const wrappedDeps: PushToTalkDependencies = {
          ...deps,
          ...(baseGetUserMedia
            ? {
                getUserMedia: async (constraints) => {
                  const s = await baseGetUserMedia(constraints);
                  if (unmounted || myToken !== sessionToken) {
                    closeOnce(s, null);
                    throw new Error("Push-to-Talk cancelled during microphone acquisition");
                  }
                  activeStream = s;
                  return s;
                },
              }
            : {
                getUserMedia: async (constraints) => {
                  if (
                    typeof navigator === "undefined" ||
                    !navigator.mediaDevices ||
                    typeof navigator.mediaDevices.getUserMedia !== "function"
                  ) {
                    throw new Error(
                      "Microphone capture (getUserMedia) is unavailable in this browser context"
                    );
                  }
                  const s = await navigator.mediaDevices.getUserMedia(constraints);
                  if (unmounted || myToken !== sessionToken) {
                    closeOnce(s, null);
                    throw new Error("Push-to-Talk cancelled during microphone acquisition");
                  }
                  activeStream = s;
                  return s;
                },
              }),
          ...(baseCreatePc
            ? {
                createPeerConnection: () => {
                  const created = baseCreatePc();
                  if (unmounted || myToken !== sessionToken) {
                    closeOnce(null, created);
                    throw new Error("Push-to-Talk cancelled during peer connection creation");
                  }
                  activePc = created;
                  return created;
                },
              }
            : {
                createPeerConnection: () => {
                  if (typeof RTCPeerConnection === "undefined") {
                    throw new Error("RTCPeerConnection is unavailable in this browser context");
                  }
                  const nativePc = new RTCPeerConnection();
                  const wrappedPc: PushToTalkPeerConnectionLike = {
                    get localDescription() {
                      return nativePc.localDescription;
                    },
                    addTrack(track, mediaStream) {
                      return nativePc.addTrack(
                        track as MediaStreamTrack,
                        mediaStream as MediaStream
                      );
                    },
                    createOffer() {
                      return nativePc.createOffer();
                    },
                    setLocalDescription(desc) {
                      return nativePc.setLocalDescription(
                        desc as RTCLocalSessionDescriptionInit
                      );
                    },
                    setRemoteDescription(desc) {
                      return nativePc.setRemoteDescription(desc);
                    },
                    close() {
                      nativePc.close();
                    },
                  };
                  if (unmounted || myToken !== sessionToken) {
                    closeOnce(null, wrappedPc);
                    throw new Error("Push-to-Talk cancelled during peer connection creation");
                  }
                  activePc = wrappedPc;
                  return wrappedPc;
                },
              }),
        };
        const session = await startPushToTalkSession(camera, wrappedDeps);
        if (unmounted || myToken !== sessionToken) {
          closeOnce(session.stream, session.pc);
          cleanupActive();
          return false;
        }
        activeStream = session.stream;
        activePc = session.pc;
        notify("talking", null);
        return true;
      } catch (err) {
        // startPushToTalkSession already closes its stream and pc on internal failure;
        // mark them in closedObjects so cleanupActive does not double-stop tracks.
        if (activeStream) closedObjects.add(activeStream);
        if (activePc) closedObjects.add(activePc);
        activeStream = null;
        activePc = null;
        if (!unmounted && myToken === sessionToken) {
          const msg = err instanceof Error ? err.message : String(err);
          notify("error", msg);
        }
        return false;
      }
    },
    release: () => {
      sessionToken += 1;
      cleanupActive();
      if (!unmounted) {
        notify("idle", null);
      }
    },
    unmount: () => {
      unmounted = true;
      sessionToken += 1;
      cleanupActive();
      state = "idle";
      error = null;
    },
  };
}

export interface PushToTalkButtonProps {
  camera: string;
  audioTargetCamera?: string;
  height?: number;
  supported?: boolean;
  mode?: "webrtc" | "cgi_alaw" | null;
  onStateChange?: (state: PushToTalkState, error: string | null) => void;
}

export const PushToTalkButton: React.FC<PushToTalkButtonProps> = ({
  camera,
  audioTargetCamera,
  height = 20,
  supported = true,
  mode = "webrtc",
  onStateChange,
}) => {
  const targetAudioCam = (audioTargetCamera || camera || "").trim();
  const [pttState, setPttState] = useState<PushToTalkState>("idle");
  const [pttError, setPttError] = useState<string | null>(null);
  const controllerRef = useRef<PushToTalkController | null>(null);
  const onStateChangeRef = useRef(onStateChange);
  onStateChangeRef.current = onStateChange;

  useEffect(() => {
    if (!supported) {
      if (controllerRef.current) {
        controllerRef.current.unmount();
        controllerRef.current = null;
      }
      if (targetAudioCam) {
        useNvrStore.getState().endPttAudioReturn(targetAudioCam);
      }
      setPttState("idle");
      setPttError(null);
      return;
    }
    const ctrl = createPushToTalkController(
      camera,
      { mode: mode || "webrtc" },
      (nextState, nextErr) => {
        setPttState(nextState);
        setPttError(nextErr);
        if (targetAudioCam) {
          if (nextState === "connecting" || nextState === "talking") {
            useNvrStore.getState().beginPttAudioReturn(targetAudioCam);
          } else {
            useNvrStore.getState().endPttAudioReturn(targetAudioCam);
          }
        }
        onStateChangeRef.current?.(nextState, nextErr);
      }
    );
    controllerRef.current = ctrl;
    return () => {
      ctrl.unmount();
      controllerRef.current = null;
      if (targetAudioCam) {
        useNvrStore.getState().endPttAudioReturn(targetAudioCam);
      }
    };
  }, [camera, targetAudioCam, supported, mode]);

  if (!supported) {
    return null;
  }

  const isTalking = pttState === "talking";
  const isConnecting = pttState === "connecting";
  const isError = pttState === "error";

  return (
    <button
      type="button"
      data-testid={`ptt-btn-${camera}`}
      className={`nvr-btn nvr-tile-action mono ${isTalking ? "active" : ""}`}
      aria-label={`Push to talk on ${camera}`}
      aria-pressed={isTalking || isConnecting}
      title={
        isTalking
          ? `Transmitting microphone audio to ${camera} — release to end`
          : isError && pttError
          ? `Push-to-Talk error: ${pttError}`
          : `Hold to talk to ${camera} via WebRTC backchannel (no video reload)`
      }
      style={{
        height,
        padding: "0 6px",
        fontSize: "var(--text-xs)",
        borderColor: isTalking
          ? "var(--signal-alert)"
          : isError
          ? "var(--signal-motion)"
          : undefined,
        color: isTalking
          ? "var(--ptt-badge-fg)"
          : isError
          ? "var(--signal-motion-text)"
          : undefined,
        background: isTalking ? "var(--ptt-badge-bg)" : undefined,
      }}
      onClick={(e) => {
        e.stopPropagation();
      }}
      onPointerDown={(e) => {
        e.stopPropagation();
        try {
          e.currentTarget.setPointerCapture(e.pointerId);
        } catch {
          // ignore
        }
        void controllerRef.current?.press();
      }}
      onPointerUp={(e) => {
        e.stopPropagation();
        try {
          if (e.currentTarget.hasPointerCapture?.(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        } catch {
          // ignore
        }
        controllerRef.current?.release();
      }}
      onPointerCancel={(e) => {
        e.stopPropagation();
        try {
          if (e.currentTarget.hasPointerCapture?.(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        } catch {
          // ignore
        }
        controllerRef.current?.release();
      }}
      onLostPointerCapture={() => {
        if (isTalking || isConnecting) {
          controllerRef.current?.release();
        }
      }}
      onKeyDown={(e) => {
        if ((e.key === " " || e.key === "Enter") && !e.repeat) {
          e.preventDefault();
          e.stopPropagation();
          void controllerRef.current?.press();
        }
      }}
      onKeyUp={(e) => {
        if (e.key === " " || e.key === "Enter") {
          e.preventDefault();
          e.stopPropagation();
          controllerRef.current?.release();
        }
      }}
      onBlur={() => {
        if (isTalking || isConnecting) {
          controllerRef.current?.release();
        }
      }}
    >
      {isError ? <MicOff size={11} /> : <Mic size={11} />}
      {isTalking ? "TX LIVE" : isConnecting ? "TX..." : isError ? "PTT ERR" : "PTT"}
    </button>
  );
};

interface ZoomableVideoStageProps {
  disabled?: boolean;
  forceHudVisible?: boolean;
  extraHud?: React.ReactNode;
  children: React.ReactNode;
}

/**
 * Pinch-to-zoom scale from two-finger distances, clamped to the stage's 1x–5x range.
 * Returns the start scale unchanged for degenerate distances.
 */
export function computePinchScale(
  startDistance: number,
  currentDistance: number,
  startScale: number
): number {
  const base = Number.isFinite(startScale) && startScale > 0 ? startScale : 1;
  if (
    !Number.isFinite(startDistance) ||
    !Number.isFinite(currentDistance) ||
    startDistance <= 0 ||
    currentDistance <= 0
  ) {
    return Math.max(1, Math.min(5, base));
  }
  const next = base * (currentDistance / startDistance);
  return Math.round(Math.max(1, Math.min(5, next)) * 100) / 100;
}

export const ZoomableVideoStage: React.FC<ZoomableVideoStageProps> = ({
  disabled = false,
  forceHudVisible = false,
  extraHud,
  children,
}) => {
  const stageRef = useRef<HTMLDivElement | null>(null);
  const [scale, setScale] = useState<number>(1.0);
  const [pan, setPan] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [isDragging, setIsDragging] = useState<boolean>(false);
  const [isHovered, setIsHovered] = useState<boolean>(false);
  const dragOriginRef = useRef<{
    startX: number;
    startY: number;
    originX: number;
    originY: number;
  } | null>(null);

  const clampPan = useCallback(
    (nextScale: number, rawX: number, rawY: number) => {
      if (!Number.isFinite(nextScale) || nextScale <= 1.0) return { x: 0, y: 0 };
      const safeX = Number.isFinite(rawX) ? rawX : 0;
      const safeY = Number.isFinite(rawY) ? rawY : 0;
      const el = stageRef.current;
      const w = el?.clientWidth || 640;
      const h = el?.clientHeight || 360;
      const maxX = ((nextScale - 1) * w) / 2;
      const maxY = ((nextScale - 1) * h) / 2;
      return {
        x: Math.max(-maxX, Math.min(maxX, safeX)),
        y: Math.max(-maxY, Math.min(maxY, safeY)),
      };
    },
    []
  );

  const applyZoom = useCallback(
    (nextRawScale: number, anchorX?: number, anchorY?: number) => {
      const safeRaw = Number.isFinite(nextRawScale) ? nextRawScale : 1.0;
      const nextScale = Math.round(Math.max(1.0, Math.min(5.0, safeRaw)) * 100) / 100;
      setScale((prevScale) => {
        if (nextScale <= 1.0) {
          setPan({ x: 0, y: 0 });
          return 1.0;
        }
        setPan((prevPan) => {
          const el = stageRef.current;
          if (el && anchorX !== undefined && anchorY !== undefined && prevScale > 0) {
            const rect = el.getBoundingClientRect();
            const cx = anchorX - (rect.left + rect.width / 2);
            const cy = anchorY - (rect.top + rect.height / 2);
            const ratio = nextScale / prevScale;
            const targetX = cx - (cx - prevPan.x) * ratio;
            const targetY = cy - (cy - prevPan.y) * ratio;
            return clampPan(nextScale, targetX, targetY);
          }
          return clampPan(nextScale, prevPan.x, prevPan.y);
        });
        return nextScale;
      });
    },
    [clampPan]
  );

  const resetZoom = useCallback(() => {
    setScale(1.0);
    setPan({ x: 0, y: 0 });
    setIsDragging(false);
    dragOriginRef.current = null;
  }, []);

  // Disabling the stage (e.g. while plotting zone points) also hides the zoom HUD and the wheel
  // handler, so a zoom left over from before would be stuck on screen with no way to undo it.
  useEffect(() => {
    if (disabled) resetZoom();
  }, [disabled, resetZoom]);

  useEffect(() => {
    const el = stageRef.current;
    if (!el || disabled) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.altKey && scale <= 1.0) return;
      e.preventDefault();
      e.stopPropagation();
      const step = e.deltaY < 0 ? 0.25 : -0.25;
      applyZoom(scale + step, e.clientX, e.clientY);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [disabled, scale, applyZoom]);

  // Two-finger pinch zoom on touch screens (phones/tablets), anchored at the pinch midpoint.
  const scaleRef = useRef(scale);
  scaleRef.current = scale;
  useEffect(() => {
    const el = stageRef.current;
    if (!el || disabled) return;
    let pinch: { dist: number; scale: number } | null = null;
    const distanceOf = (t: TouchList) =>
      Math.hypot(t[0].clientX - t[1].clientX, t[0].clientY - t[1].clientY);
    const onStart = (e: TouchEvent) => {
      if (e.touches.length >= 2) {
        setIsDragging(false);
        dragOriginRef.current = null;
        pinch = { dist: distanceOf(e.touches), scale: scaleRef.current };
      }
    };
    const onMove = (e: TouchEvent) => {
      if (!pinch || e.touches.length !== 2) return;
      e.preventDefault();
      const midX = (e.touches[0].clientX + e.touches[1].clientX) / 2;
      const midY = (e.touches[0].clientY + e.touches[1].clientY) / 2;
      applyZoom(computePinchScale(pinch.dist, distanceOf(e.touches), pinch.scale), midX, midY);
    };
    const onEnd = (e: TouchEvent) => {
      if (e.touches.length < 2) pinch = null;
    };
    el.addEventListener("touchstart", onStart, { passive: true });
    el.addEventListener("touchmove", onMove, { passive: false });
    el.addEventListener("touchend", onEnd);
    el.addEventListener("touchcancel", onEnd);
    return () => {
      el.removeEventListener("touchstart", onStart);
      el.removeEventListener("touchmove", onMove);
      el.removeEventListener("touchend", onEnd);
      el.removeEventListener("touchcancel", onEnd);
    };
  }, [disabled, applyZoom]);

  return (
    <div
      ref={stageRef}
      style={{
        position: "relative",
        width: "100%",
        height: "100%",
        overflow: "hidden",
        cursor:
          !disabled && scale > 1.0 ? (isDragging ? "grabbing" : "grab") : "inherit",
        // Let the page scroll vertically, but keep pinch for the video; zoomed in, drag pans.
        touchAction: disabled ? undefined : scale > 1.0 ? "none" : "pan-x pan-y",
      }}
      onDoubleClick={(e) => {
        if (disabled) return;
        if (scale > 1.0) {
          e.stopPropagation();
          resetZoom();
        }
      }}
      onPointerDown={(e) => {
        if (disabled || scale <= 1.0) return;
        if ((e.target as HTMLElement).closest("[data-zoom-hud]")) return;
        e.stopPropagation();
        try {
          e.currentTarget.setPointerCapture(e.pointerId);
        } catch {
          // ignore
        }
        setIsDragging(true);
        dragOriginRef.current = {
          startX: e.clientX,
          startY: e.clientY,
          originX: pan.x,
          originY: pan.y,
        };
      }}
      onPointerMove={(e) => {
        if (!isDragging || !dragOriginRef.current) return;
        e.stopPropagation();
        const dx = e.clientX - dragOriginRef.current.startX;
        const dy = e.clientY - dragOriginRef.current.startY;
        setPan(
          clampPan(
            scale,
            dragOriginRef.current.originX + dx,
            dragOriginRef.current.originY + dy
          )
        );
      }}
      onPointerUp={(e) => {
        if (!isDragging) return;
        e.stopPropagation();
        try {
          if (e.currentTarget.hasPointerCapture?.(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        } catch {
          // ignore
        }
        setIsDragging(false);
        dragOriginRef.current = null;
      }}
      onPointerCancel={(e) => {
        try {
          if (e.currentTarget.hasPointerCapture?.(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        } catch {
          // ignore
        }
        setIsDragging(false);
        dragOriginRef.current = null;
      }}
      onLostPointerCapture={() => {
        setIsDragging(false);
        dragOriginRef.current = null;
      }}
      onPointerEnter={() => setIsHovered(true)}
      onPointerLeave={() => setIsHovered(false)}
    >
      <div
        style={{
          position: "relative",
          width: "100%",
          height: "100%",
          transform: `translate3d(${pan.x}px, ${pan.y}px, 0) scale(${scale})`,
          transformOrigin: "center center",
          transition: isDragging ? "none" : "transform 0.1s ease-out",
        }}
      >
        {children}
      </div>

      {!disabled && (
        <div
          data-zoom-hud="true"
          data-zoomed={scale > 1.0 ? "true" : "false"}
          data-has-extra={extraHud ? "true" : "false"}
          className="mono nvr-zoom-hud"
          onClick={(e) => e.stopPropagation()}
          style={{
            position: "absolute",
            top: 8,
            right: 8,
            zIndex: 14,
            display: "inline-flex",
            alignItems: "center",
            gap: 4,
            background: "rgba(9, 13, 20, 0.88)",
            border: "1px solid var(--border-strong)",
            borderRadius: 3,
            padding: "3px 5px",
            fontSize: "var(--text-xs)",
            fontVariantNumeric: "tabular-nums",
            opacity: isHovered || scale > 1.0 || forceHudVisible ? 1 : 0,
            transition: "opacity 0.16s ease",
            pointerEvents: isHovered || scale > 1.0 || forceHudVisible ? "auto" : "none",
          }}
        >
          {extraHud && (
            <>
              {extraHud}
              <span
                style={{
                  width: 1,
                  height: 14,
                  background: "var(--border-strong)",
                  margin: "0 2px",
                }}
              />
            </>
          )}
          <button
            type="button"
            className="nvr-btn mono"
            style={{ height: 20, padding: "0 5px", fontSize: "var(--text-xs)" }}
            title="Zoom out (-0.25x)"
            disabled={scale <= 1.0}
            onClick={() => applyZoom(scale - 0.25)}
          >
            -
          </button>
          <button
            type="button"
            className="nvr-btn mono"
            style={{
              height: 20,
              padding: "0 6px",
              fontSize: "var(--text-xs)",
              color: scale > 1.0 ? "var(--signal-accent-text)" : "var(--text-secondary)",
            }}
            title="Click to reset digital zoom to 1.0x (Ctrl+Wheel to zoom)"
            onClick={resetZoom}
          >
            {scale.toFixed(2)}x{scale > 1.0 ? " [RESET]" : ""}
          </button>
          <button
            type="button"
            className="nvr-btn mono"
            style={{ height: 20, padding: "0 5px", fontSize: "var(--text-xs)" }}
            title="Zoom in (+0.25x)"
            disabled={scale >= 5.0}
            onClick={() => applyZoom(scale + 0.25)}
          >
            +
          </button>
        </div>
      )}
    </div>
  );
};

interface LiveMsePlayerProps {
  camera: string;
  useMainStream?: boolean;
  cameraConfig?: CameraConfig;
  showVectors?: boolean;
  draftPoints?: Array<[number, number]>;
  onPlotPoint?: (nx: number, ny: number) => void;
  muted?: boolean;
  onClick?: () => void;
  /** Stroke/fill color for the in-progress draft shape (defaults to amber). */
  draftColor?: string;
  /** Extra layer positioned exactly over the contained video picture (0..100% space). */
  stageOverlay?: React.ReactNode;
  pushToTalkSupported?: boolean;
  pushToTalkMode?: "webrtc" | "cgi_alaw" | null;
  hideInlinePttHud?: boolean;
  allowMainStreamPrewarm?: boolean;
  onDisplayedMediaChange?: (info: DisplayedMediaInfo) => void;
}

/**
 * Safely extracts an array of polygon coordinate strings from `motion.mask`
 * (which may be a string, string[], or Record<string, { coordinates: string } | string>).
 */
/**
 * Maps a pointer position to normalized `[0..1]` frame coordinates using the on-screen box of
 * the rendered picture. The box must be measured with `getBoundingClientRect()` on an element
 * inside the zoom/pan transform, so it already reflects letterboxing, digital zoom and pan.
 */
export function mapClientPointToFrame(
  clientX: number,
  clientY: number,
  frameRect: { left: number; top: number; width: number; height: number }
): [number, number] {
  const w = Math.max(1, Number.isFinite(frameRect.width) ? frameRect.width : 1);
  const h = Math.max(1, Number.isFinite(frameRect.height) ? frameRect.height : 1);
  const clamp = (v: number) => Math.max(0, Math.min(1, Number.isFinite(v) ? v : 0));
  return [clamp((clientX - frameRect.left) / w), clamp((clientY - frameRect.top) / h)];
}

export type NormalizedPolygonVertex = [number, number];

import {
  coordStringToPoints,
  extractMaskPolygons,
  parsePolygonPoints,
} from "../utils/visionGeometry";

export { coordStringToPoints, extractMaskPolygons, parsePolygonPoints };

export interface ContainedBox {
  left: number;
  top: number;
  width: number;
  height: number;
}

export function computeContainedBox(
  containerW: number,
  containerH: number,
  mediaW: number,
  mediaH: number
): ContainedBox {
  const safeCW =
    typeof containerW === "number" && Number.isFinite(containerW) && containerW > 0
      ? containerW
      : 0;
  const safeCH =
    typeof containerH === "number" && Number.isFinite(containerH) && containerH > 0
      ? containerH
      : 0;
  if (
    safeCW <= 0 ||
    safeCH <= 0 ||
    typeof mediaW !== "number" ||
    typeof mediaH !== "number" ||
    !Number.isFinite(mediaW) ||
    !Number.isFinite(mediaH) ||
    mediaW <= 0 ||
    mediaH <= 0
  ) {
    return { left: 0, top: 0, width: safeCW, height: safeCH };
  }
  const containerRatio = safeCW / safeCH;
  const mediaRatio = mediaW / mediaH;
  if (containerRatio > mediaRatio) {
    const height = safeCH;
    const width = safeCH * mediaRatio;
    return {
      left: (safeCW - width) / 2,
      top: 0,
      width,
      height,
    };
  }
  const width = safeCW;
  const height = safeCW / mediaRatio;
  return {
    left: 0,
    top: (safeCH - height) / 2,
    width,
    height,
  };
}

export function resolveDesiredLiveStreamSrc(
  realCamera: string,
  useMainStream: boolean,
  configuredCameras?: Record<string, CameraConfig> | null,
  go2rtcStreams?: Record<string, unknown> | null
): string {
  const trimmed = realCamera.trim();
  if (!trimmed || useMainStream) {
    return trimmed;
  }
  const subName = `${trimmed}_sub`;
  const camCfg = configuredCameras?.[trimmed];
  const explicitStream1 = camCfg?.live?.streams?.["Stream 1"]?.trim();
  if (explicitStream1 && explicitStream1 === trimmed) {
    return trimmed;
  }
  if (go2rtcStreams && Object.keys(go2rtcStreams).length > 0) {
    const subDef = go2rtcStreams[subName];
    if (subDef === undefined) {
      return go2rtcStreams[trimmed] !== undefined || camCfg !== undefined
        ? trimmed
        : subName;
    }
    const firstUrl = Array.isArray(subDef)
      ? typeof subDef[0] === "string"
        ? subDef[0]
        : ""
      : typeof subDef === "string"
      ? subDef
      : "";
    const cleanUrl = firstUrl.split("#")[0]?.trim() || "";
    if (
      cleanUrl === `rtsp://127.0.0.1:8554/${trimmed}` ||
      cleanUrl === `rtsp://localhost:8554/${trimmed}`
    ) {
      return trimmed;
    }
  }
  const detectInput = camCfg?.ffmpeg?.inputs?.find((inp) =>
    inp.roles?.includes("detect")
  );
  if (detectInput?.path) {
    const cleanDet = detectInput.path.split("#")[0]?.trim() || "";
    if (
      cleanDet === `rtsp://127.0.0.1:8554/${trimmed}` ||
      cleanDet === `rtsp://localhost:8554/${trimmed}`
    ) {
      return trimmed;
    }
  }
  return subName;
}

export function cameraHasIndependentSubstream(
  realCamera: string,
  configuredCameras?: Record<string, CameraConfig> | null,
  go2rtcStreams?: Record<string, unknown> | null
): boolean {
  const trimmed = realCamera.trim();
  if (!trimmed) return false;
  return (
    resolveDesiredLiveStreamSrc(trimmed, false, configuredCameras, go2rtcStreams) !==
    trimmed
  );
}

export function shouldHoverPrewarmMainStream(params: {
  useMainStream: boolean;
  hasOnClick: boolean;
  streamQualityMode?: LiveStreamQualityMode;
  allowMainStreamPrewarm?: boolean;
}): boolean {
  if (params.useMainStream || !params.hasOnClick) return false;
  if (typeof params.allowMainStreamPrewarm === "boolean") {
    return params.allowMainStreamPrewarm;
  }
  return params.streamQualityMode !== "sub";
}

export function isSubstreamIdentifierForCamera(
  streamSrc: string,
  realCamera: string
): boolean {
  const s = streamSrc.trim();
  const c = realCamera.trim();
  return Boolean(s && c && s !== c && s === `${c}_sub`);
}

export function buildLiveDisplayedMediaInfo(params: {
  realCamera: string;
  useMainStream: boolean;
  desiredStreamSrc: string;
  mseReady: boolean;
  activeStreamSrc: string | null;
  standbyConnectingStreamSrc: string | null;
  videoWidth: number;
  videoHeight: number;
  posterWidth: number;
  posterHeight: number;
}): DisplayedMediaInfo {
  const realCam = params.realCamera.trim();
  const desired = params.desiredStreamSrc.trim();
  if (params.mseReady) {
    const activeSrc = (params.activeStreamSrc || desired || realCam).trim();
    const isSub = isSubstreamIdentifierForCamera(activeSrc, realCam);
    const variant: DisplayedStreamVariant = isSub ? "sub" : "main";
    let switchingToVariant: "main" | "sub" | null = null;
    if (params.standbyConnectingStreamSrc) {
      const sbSrc = params.standbyConnectingStreamSrc.trim();
      if (sbSrc && sbSrc !== activeSrc) {
        switchingToVariant = isSubstreamIdentifierForCamera(sbSrc, realCam)
          ? "sub"
          : "main";
      }
    }
    const substreamAliasedToMain =
      !params.useMainStream &&
      variant === "main" &&
      switchingToVariant !== "sub";
    return {
      width: params.videoWidth > 0 ? params.videoWidth : 0,
      height: params.videoHeight > 0 ? params.videoHeight : 0,
      delivery: "mse",
      variant,
      streamSrc: activeSrc,
      switchingToVariant,
      substreamAliasedToMain,
    };
  }

  const targetVariant: "main" | "sub" = isSubstreamIdentifierForCamera(desired, realCam)
    ? "sub"
    : "main";
  return {
    width: params.posterWidth > 0 ? params.posterWidth : 0,
    height: params.posterHeight > 0 ? params.posterHeight : 0,
    delivery: "poster",
    variant: "snapshot",
    streamSrc: desired || realCam,
    switchingToVariant: targetVariant,
    substreamAliasedToMain: !params.useMainStream && targetVariant === "main",
  };
}

export interface VideoMuteTargetLike {
  muted: boolean;
  paused?: boolean;
  play?: () => Promise<unknown> | void;
}

/**
 * Synchronizes `<video>.muted` across both MSE dual-buffer slots (`videoRef0` / `videoRef1`),
 * ensuring only `activeSlot` is unmuted when `muted === false` and the standby slot is strictly muted.
 */
export function syncDualSlotVideoMuteState(
  slot0: VideoMuteTargetLike | null | undefined,
  slot1: VideoMuteTargetLike | null | undefined,
  activeSlot: VideoSlotIndex,
  muted: boolean,
  mseReady = false
): void {
  const slot0Muted = activeSlot === 0 ? muted : true;
  const slot1Muted = activeSlot === 1 ? muted : true;
  if (slot0) {
    slot0.muted = slot0Muted;
  }
  if (slot1) {
    slot1.muted = slot1Muted;
  }
  if (mseReady && !muted) {
    const activeVideo = activeSlot === 0 ? slot0 : slot1;
    if (activeVideo && activeVideo.paused && typeof activeVideo.play === "function") {
      try {
        const res = activeVideo.play();
        if (res && typeof (res as Promise<unknown>).catch === "function") {
          void (res as Promise<unknown>).catch(() => {});
        }
      } catch {
        // ignore autoplay policy restriction
      }
    }
  }
}

export const LiveMsePlayer: React.FC<LiveMsePlayerProps> = ({
  camera,
  useMainStream = false,
  cameraConfig,
  showVectors = false,
  draftPoints,
  onPlotPoint,
  muted,
  onClick,
  draftColor = "#f59e0b",
  stageOverlay,
  pushToTalkSupported,
  pushToTalkMode,
  hideInlinePttHud = false,
  allowMainStreamPrewarm,
  onDisplayedMediaChange,
}) => {
  const storeIsUnmuted = useNvrStore((s) => Boolean(camera) && s.unmutedLiveCamera === camera);
  const streamQualityMode = useNvrStore((s) => s.streamQualityMode);
  const resolvedMutedProp = muted !== undefined ? muted : !storeIsUnmuted;
  const containerRef = useRef<HTMLDivElement | null>(null);
  const videoRef0 = useRef<HTMLVideoElement | null>(null);
  const videoRef1 = useRef<HTMLVideoElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  /** Invisible box over the rendered picture, inside the zoom transform; used to map clicks. */
  const frameAnchorRef = useRef<HTMLDivElement | null>(null);
  const [activeSlot, setActiveSlot] = useState<VideoSlotIndex>(0);
  const [outgoingSlot, setOutgoingSlot] = useState<VideoSlotIndex | null>(null);
  const [mseReady, setMseReady] = useState(false);
  const [streamDisconnected, setStreamDisconnected] = useState(false);
  const [decodeSuspended, setDecodeSuspended] = useState(false);
  const decodeGuardRef = useRef<LiveDecodeGuard | null>(null);
  const decodePinnedRef = useRef<boolean>(false);
  const [headerLastSeenTs, setHeaderLastSeenTs] = useState<number>(0);
  const [posterTick, setPosterTick] = useState(() => Date.now());
  const lastProbedFrameTsRef = useRef<number>(0);
  const [overlayBox, setOverlayBox] = useState<ContainedBox | null>(null);
  const [pttState, setPttState] = useState<PushToTalkState>("idle");
  const configuredCameras = useNvrStore((s) => s.config?.cameras);
  const go2rtcStreams = useNvrStore((s) => s.config?.go2rtc?.streams);
  const wsOnline = useNvrStore((s) => s.wsOnline);
  const cameraRef = useRef<string>(camera);
  cameraRef.current = camera;
  const realCamera = resolveRealCameraSource(camera, configuredCameras);
  const realCameraRef = useRef<string>(realCamera);
  realCameraRef.current = realCamera;
  const useMainStreamRef = useRef<boolean>(useMainStream);
  useMainStreamRef.current = useMainStream;
  const onDisplayedMediaChangeRef = useRef<typeof onDisplayedMediaChange>(
    onDisplayedMediaChange
  );
  onDisplayedMediaChangeRef.current = onDisplayedMediaChange;
  const lastReportedMediaKeyRef = useRef<string>("");
  const reportDisplayedMediaRef = useRef<() => void>(() => {});
  const desiredStreamSrc = resolveDesiredLiveStreamSrc(
    realCamera,
    useMainStream,
    configuredCameras,
    go2rtcStreams
  );
  const desiredStreamSrcRef = useRef<string>(desiredStreamSrc);
  desiredStreamSrcRef.current = desiredStreamSrc;
  const unmountedRef = useRef<boolean>(false);
  const updateOverlayGeometryRef = useRef<() => void>(() => {});
  const camStats = useNvrStore(
    (s) => s.stats?.cameras?.[camera] ?? s.stats?.cameras?.[realCamera]
  );

  const getSlotVideoEl = useCallback((slot: VideoSlotIndex): HTMLVideoElement | null => {
    return slot === 0 ? videoRef0.current : videoRef1.current;
  }, []);

  const sessionControllerRef = useRef<MseDualSlotSessionController | null>(null);
  if (!sessionControllerRef.current) {
    sessionControllerRef.current = createMseDualSlotSessionController({
      adapter: createDomMsePlatformAdapter({
        getVideoElement: (slot) =>
          slot === 0 ? videoRef0.current : videoRef1.current,
        getCameraName: () => realCameraRef.current,
        onOverlayGeometryUpdate: () => updateOverlayGeometryRef.current(),
      }),
      getCameraName: () => realCameraRef.current,
      onStateChange: (snap) => {
        if (unmountedRef.current) return;
        setActiveSlot(snap.activeSlot);
        setOutgoingSlot(snap.outgoingSlot);
        setMseReady(snap.mseReady);
        setStreamDisconnected(snap.streamDisconnected);
        setDecodeSuspended(snap.suspended);
        reportDisplayedMediaRef.current();
      },
    });
  }

  const reportDisplayedMedia = useCallback(() => {
    const cb = onDisplayedMediaChangeRef.current;
    if (!cb || unmountedRef.current) return;
    const snap = sessionControllerRef.current?.getSnapshot();
    const curSlot = snap?.activeSlot ?? activeSlot;
    const curMseReady = snap?.mseReady ?? mseReady;
    const machine = snap?.machineState;
    const activeStreamSrc = machine?.slots[curSlot]?.streamSrc ?? null;
    const sbSlot = machine?.standbySlot ?? null;
    const standbyConnectingStreamSrc =
      sbSlot !== null && machine?.slots[sbSlot]?.status === "connecting"
        ? machine.slots[sbSlot].streamSrc
        : null;
    const v = getSlotVideoEl(curSlot);
    const im = imgRef.current;
    const info = buildLiveDisplayedMediaInfo({
      realCamera: realCameraRef.current,
      useMainStream: useMainStreamRef.current,
      desiredStreamSrc: desiredStreamSrcRef.current,
      mseReady: curMseReady,
      activeStreamSrc,
      standbyConnectingStreamSrc,
      videoWidth: v && v.videoWidth > 0 ? v.videoWidth : 0,
      videoHeight: v && v.videoHeight > 0 ? v.videoHeight : 0,
      posterWidth: im && im.naturalWidth > 0 ? im.naturalWidth : 0,
      posterHeight: im && im.naturalHeight > 0 ? im.naturalHeight : 0,
    });
    const key = `${cameraRef.current}|${info.delivery}|${info.variant}|${
      info.width
    }x${info.height}|${info.streamSrc ?? ""}|${
      info.switchingToVariant ?? ""
    }|${info.substreamAliasedToMain ? 1 : 0}`;
    if (key !== lastReportedMediaKeyRef.current) {
      lastReportedMediaKeyRef.current = key;
      cb(info);
    }
  }, [activeSlot, getSlotVideoEl, mseReady]);
  reportDisplayedMediaRef.current = reportDisplayedMedia;

  const getActiveVideoEl = useCallback((): HTMLVideoElement | null => {
    const curSlot =
      sessionControllerRef.current?.getSnapshot().activeSlot ?? activeSlot;
    return getSlotVideoEl(curSlot);
  }, [activeSlot, getSlotVideoEl]);

  const isOffline =
    streamDisconnected || (camStats !== undefined && camStats.camera_fps === 0 && !mseReady);
  const lastSeenTs =
    (camStats?.last_frame_ts && camStats.last_frame_ts > 0
      ? camStats.last_frame_ts
      : headerLastSeenTs) || 0;

  const detW = cameraConfig?.detect?.width || 1280;
  const detH = cameraConfig?.detect?.height || 720;

  const updateOverlayGeometry = useCallback(() => {
    const el = containerRef.current;
    if (!el) return;
    const cw = el.clientWidth;
    const ch = el.clientHeight;
    const v = getActiveVideoEl();
    const im = imgRef.current;
    const mw =
      (v && v.videoWidth > 0 ? v.videoWidth : 0) ||
      (im && im.naturalWidth > 0 ? im.naturalWidth : 0) ||
      detW;
    const mh =
      (v && v.videoHeight > 0 ? v.videoHeight : 0) ||
      (im && im.naturalHeight > 0 ? im.naturalHeight : 0) ||
      detH;
    setOverlayBox(computeContainedBox(cw, ch, mw, mh));
    reportDisplayedMedia();
  }, [detW, detH, getActiveVideoEl, reportDisplayedMedia]);
  updateOverlayGeometryRef.current = updateOverlayGeometry;

  // The picture's aspect ratio can change once the live stream (or the other MSE slot) takes
  // over from the poster, so re-measure the letterbox whenever the shown media changes.
  useEffect(() => {
    updateOverlayGeometry();
  }, [mseReady, activeSlot, updateOverlayGeometry]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    updateOverlayGeometry();
    const ro = new ResizeObserver(() => {
      updateOverlayGeometry();
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [updateOverlayGeometry]);

  // Periodic fallback snapshot refresh when MSE is still handshaking or camera is offline.
  // A tile parked by the viewport guard is unseen, so it does not poll either.
  useEffect(() => {
    if (mseReady || decodeSuspended) return;
    const probeLatestFrame = () => {
      if (typeof navigator !== "undefined" && navigator.onLine === false) {
        return;
      }
      if (typeof document !== "undefined" && document.visibilityState === "hidden") {
        return;
      }
      fetch(`/api/${encodeURIComponent(realCamera)}/latest.jpg`, {
        method: "HEAD",
        credentials: "include",
      })
        .then((res) => {
          if (!res.ok) return;
          const hdr = res.headers.get("x-last-frame-timestamp");
          if (hdr) {
            const parsed = Number(hdr);
            if (Number.isFinite(parsed) && parsed > 0) {
              setHeaderLastSeenTs(parsed);
              if (parsed !== lastProbedFrameTsRef.current) {
                lastProbedFrameTsRef.current = parsed;
                setPosterTick(Date.now());
              }
              return;
            }
          }
          setPosterTick(Date.now());
        })
        .catch(() => {});
    };
    probeLatestFrame();
    const timer = window.setInterval(probeLatestFrame, 2000);
    return () => window.clearInterval(timer);
  }, [realCamera, mseReady, decodeSuspended]);

  // Viewport guard: the tile stays mounted (persistent stage), but its go2rtc WebSocket and MSE
  // decoder are parked while it is outside the viewport (scrolled away, dock overflow with
  // `display: none`). Declared before the connect effect so that, when IntersectionObserver is
  // available, the controller starts parked and off-screen tiles never open a stream at mount.
  useEffect(() => {
    const ctrl = sessionControllerRef.current;
    const el = containerRef.current;
    if (!ctrl) return;
    const observerSupported =
      typeof window !== "undefined" &&
      typeof window.IntersectionObserver === "function" &&
      el !== null;
    if (observerSupported) {
      ctrl.suspend();
    }
    const guard = createLiveDecodeGuard({
      initialSignals: {
        // Without IntersectionObserver, fail open: treat the tile as visible.
        inViewport: !observerSupported,
        documentVisible:
          typeof document === "undefined" || document.visibilityState !== "hidden",
        pinned: decodePinnedRef.current,
      },
      initiallySuspended: observerSupported,
      onSuspend: () => sessionControllerRef.current?.suspend(),
      onResume: () => sessionControllerRef.current?.resume(),
    });
    decodeGuardRef.current = guard;
    let observer: IntersectionObserver | null = null;
    if (observerSupported && el) {
      observer = new window.IntersectionObserver(
        (entries) => {
          const entry = entries[entries.length - 1];
          if (entry) guard.update({ inViewport: entry.isIntersecting });
        },
        { rootMargin: LIVE_DECODE_VIEWPORT_ROOT_MARGIN, threshold: 0 }
      );
      observer.observe(el);
    }
    return () => {
      observer?.disconnect();
      guard.dispose();
      if (decodeGuardRef.current === guard) decodeGuardRef.current = null;
      // No resume() here: this effect only tears down on unmount, where `cleanupAll()` releases
      // the decoders and clears the parked flag without opening a throwaway WebSocket.
    };
  }, []);

  // Double-buffered ping-pong transition when realCamera or desiredStreamSrc changes
  useEffect(() => {
    sessionControllerRef.current?.connectStream(desiredStreamSrc, {
      isCameraOrModeSwitch: true,
    });
    reportDisplayedMediaRef.current();
  }, [camera, desiredStreamSrc, useMainStream]);

  // Fast-path MSE recovery when global telemetry WebSocket (/ws) or camera FPS comes back online after pod rollout
  useEffect(() => {
    if (!wsOnline && !(camStats && camStats.camera_fps > 0)) return;
    const ctrl = sessionControllerRef.current;
    if (ctrl && ctrl.needsReconnect(desiredStreamSrcRef.current)) {
      ctrl.scheduleReconnect(true);
    }
  }, [wsOnline, camStats?.camera_fps, camStats?.last_frame_ts]);

  // Fast-path MSE recovery on browser network restore ("online") or tab wake ("visibilitychange")
  useEffect(() => {
    if (typeof window === "undefined") return;
    const onNetworkOnline = () => {
      const ctrl = sessionControllerRef.current;
      if (ctrl && ctrl.needsReconnect(desiredStreamSrcRef.current)) {
        ctrl.scheduleReconnect(true);
      }
    };
    const onVisibilityChange = () => {
      if (typeof document !== "undefined" && document.visibilityState !== "visible") {
        return;
      }
      sessionControllerRef.current?.recoverIfStalled(desiredStreamSrcRef.current);
    };
    window.addEventListener("online", onNetworkOnline);
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibilityChange);
    }
    return () => {
      window.removeEventListener("online", onNetworkOnline);
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibilityChange);
      }
    };
  }, []);

  // Tab visibility feeds the viewport guard. Registered after the recovery listener above so a
  // tab wake first lets `recoverIfStalled` act on a still-live stream (it is a no-op while
  // parked) and only then resumes a parked one, instead of resuming and immediately recycling it.
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVisibilityChange = () => {
      decodeGuardRef.current?.update({
        documentVisible: document.visibilityState !== "hidden",
      });
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, []);

  // Capture live GPU-decoded frame into LiveFrameBridge and release decoders on unmount
  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      sessionControllerRef.current?.cleanupAll();
    };
  }, []);

  const masks = extractMaskPolygons(cameraConfig?.motion?.mask);
  const objectMasks = extractMaskPolygons(cameraConfig?.objects?.mask);
  const privacyMasks = extractMaskPolygons(cameraConfig?.privacy_mask);
  const zones = cameraConfig?.zones || {};
  const rawRotate = cameraConfig?.live?.rotate;
  const rotateDeg =
    rawRotate === 90 || rawRotate === 180 || rawRotate === 270 ? rawRotate : 0;
  const isCorridorRot = rotateDeg === 90 || rotateDeg === 270;
  const rotateTransform = rotateDeg
    ? `rotate(${rotateDeg}deg)${isCorridorRot ? " scale(0.5625)" : ""}`
    : undefined;

  const posterSrc = resolveLivePosterUrl(realCamera, useMainStream, posterTick);
  const effCfg = cameraConfig ?? configuredCameras?.[realCamera];
  const cachedHw = getCachedCameraHardware(realCamera);
  const pttCap = resolveCameraPushToTalkCapability(
    effCfg,
    cachedHw,
    go2rtcStreams,
    realCamera
  );
  const resolvedPttSupported = Boolean(onPlotPoint)
    ? false
    : pushToTalkSupported !== undefined
    ? pushToTalkSupported
    : configuredCameras === undefined && cameraConfig === undefined && !cachedHw && !go2rtcStreams
    ? true
    : pttCap.supported;
  const resolvedPttMode =
    pushToTalkMode ?? pttCap.mode ?? "webrtc";
  const effectiveLiveMuted =
    pttState === "talking" || pttState === "connecting" ? false : resolvedMutedProp;
  // An audible tile or an active push-to-talk session keeps decoding even when unseen.
  const decodePinned = !effectiveLiveMuted || pttState !== "idle";
  decodePinnedRef.current = decodePinned;

  useEffect(() => {
    decodeGuardRef.current?.update({ pinned: decodePinned });
  }, [decodePinned]);

  useEffect(() => {
    syncDualSlotVideoMuteState(
      videoRef0.current,
      videoRef1.current,
      activeSlot,
      effectiveLiveMuted,
      mseReady
    );
  }, [effectiveLiveMuted, activeSlot, mseReady]);

  return (
    <div
      ref={containerRef}
      data-live-decode={decodeSuspended ? "suspended" : "active"}
      style={{
        position: "relative",
        width: "100%",
        height: "100%",
        minWidth: 0,
        minHeight: 0,
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        overflow: "hidden",
        background: "var(--video-stage-bg)",
        cursor: onPlotPoint ? "crosshair" : onClick ? "pointer" : "default",
      }}
      onPointerEnter={() => {
        if (
          shouldHoverPrewarmMainStream({
            useMainStream,
            hasOnClick: Boolean(onClick),
            streamQualityMode,
            allowMainStreamPrewarm,
          })
        ) {
          prewarmStream(realCamera);
        }
      }}
      onClick={
        onPlotPoint
          ? (e) => {
              // Measure the picture where it is actually painted (after letterboxing and any
              // zoom/pan transform) so the plotted point lands exactly under the cursor.
              const anchor = frameAnchorRef.current;
              let frameRect: { left: number; top: number; width: number; height: number };
              if (anchor) {
                frameRect = anchor.getBoundingClientRect();
              } else {
                const rect = e.currentTarget.getBoundingClientRect();
                const box = overlayBox || { left: 0, top: 0, width: rect.width, height: rect.height };
                frameRect = {
                  left: rect.left + box.left,
                  top: rect.top + box.top,
                  width: box.width,
                  height: box.height,
                };
              }
              const [nx, ny] = mapClientPointToFrame(e.clientX, e.clientY, frameRect);
              onPlotPoint(nx, ny);
            }
          : onClick
      }
    >
      {/* Zero-black-screen instant snapshot underlay while MSE connects — strictly object-fit: contain */}
      <ZoomableVideoStage
        disabled={Boolean(onPlotPoint)}
        forceHudVisible={pttState !== "idle"}
        extraHud={
          resolvedPttSupported && !hideInlinePttHud ? (
            <PushToTalkButton
              camera={realCamera}
              audioTargetCamera={camera}
              height={20}
              supported={resolvedPttSupported}
              mode={resolvedPttMode}
              onStateChange={(nextState) => setPttState(nextState)}
            />
          ) : undefined
        }
      >
        {(pttState === "talking" || pttState === "connecting") && (
          <div
            data-testid={`ptt-indicator-${camera}`}
            className="mono"
            style={{
              position: "absolute",
              top: 8,
              left: 8,
              zIndex: 14,
              display: "inline-flex",
              alignItems: "center",
              gap: 6,
              background: "var(--ptt-badge-bg)",
              border: "1px solid var(--signal-alert)",
              color: "var(--ptt-badge-fg)",
              padding: "3px 8px",
              borderRadius: 3,
              fontSize: "var(--text-xs)",
              fontWeight: 700,
              fontVariantNumeric: "tabular-nums",
              maxWidth: "calc(100% - 150px)",
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
              pointerEvents: "none",
            }}
          >
            <span className="nvr-dot alert" />
            {pttState === "talking"
              ? `TX // MIC LIVE (${camera.toUpperCase()})`
              : `TX // CONNECTING (${camera.toUpperCase()})`}
          </div>
        )}
        <img
          ref={imgRef}
          className="nvr-cam-poster"
          src={posterSrc}
          alt={camera}
          onLoad={updateOverlayGeometry}
          style={{
            position: "absolute",
            inset: 0,
            width: "100%",
            height: "100%",
            objectFit: "contain",
            transform: rotateTransform,
            opacity: mseReady ? 0 : 1,
            filter: isOffline ? "grayscale(0.65) brightness(0.55)" : "none",
            transition: "opacity 0.2s ease, filter 0.2s ease",
            pointerEvents: "none",
          }}
        />
        {isOffline && (
          <div
            className="mono"
            style={{
              position: "absolute",
              left: "50%",
              top: "50%",
              transform: "translate(-50%, -50%)",
              whiteSpace: "nowrap",
              zIndex: 10,
              background: "rgba(9, 13, 20, 0.88)",
              border: "1px solid var(--signal-alert)",
              color: "var(--signal-alert-text)",
              padding: "3px 8px",
              borderRadius: 3,
              fontSize: "var(--text-xs)",
              fontWeight: 700,
              fontVariantNumeric: "tabular-nums",
              pointerEvents: "none",
            }}
          >
            STREAM OFFLINE •{" "}
            {lastSeenTs > 0
              ? `LAST SEEN ${formatTs(lastSeenTs)} (${formatRelTime(lastSeenTs)})`
              : "WAITING FOR SIGNAL"}
          </div>
        )}
        <video
          ref={videoRef0}
          onLoadedMetadata={updateOverlayGeometry}
          onLoadedData={reportDisplayedMedia}
          onResize={updateOverlayGeometry}
          data-slot="0"
          autoPlay
          playsInline
          disableRemotePlayback
          muted={activeSlot === 0 ? effectiveLiveMuted : true}
          style={{
            position: "absolute",
            inset: 0,
            width: "100%",
            height: "100%",
            objectFit: "contain",
            transform: rotateTransform,
            zIndex: activeSlot === 0 ? 2 : 1,
            opacity: mseReady && (activeSlot === 0 || outgoingSlot === 0) ? 1 : 0,
            transition: "none",
            pointerEvents: "none",
          }}
        />
        <video
          ref={videoRef1}
          onLoadedMetadata={updateOverlayGeometry}
          onLoadedData={reportDisplayedMedia}
          onResize={updateOverlayGeometry}
          data-slot="1"
          autoPlay
          playsInline
          disableRemotePlayback
          muted={activeSlot === 1 ? effectiveLiveMuted : true}
          style={{
            position: "absolute",
            inset: 0,
            width: "100%",
            height: "100%",
            objectFit: "contain",
            transform: rotateTransform,
            zIndex: activeSlot === 1 ? 2 : 1,
            opacity: mseReady && (activeSlot === 1 || outgoingSlot === 1) ? 1 : 0,
            transition: "none",
            pointerEvents: "none",
          }}
        />
        {(showVectors ||
          privacyMasks.length > 0 ||
          (draftPoints && draftPoints.length > 0)) &&
          overlayBox && (
          <svg
            viewBox="0 0 1000 1000"
            preserveAspectRatio="none"
            style={{
              position: "absolute",
              left: `${overlayBox.left}px`,
              top: `${overlayBox.top}px`,
              width: `${overlayBox.width}px`,
              height: `${overlayBox.height}px`,
              pointerEvents: "none",
              zIndex: 4,
            }}
          >
            {privacyMasks.map((m, idx) => (
              <polygon
                key={`privmask-${idx}`}
                points={parsePolygonPoints(m, detW, detH)}
                fill="#0c0e12"
                stroke="#475569"
                strokeWidth="2"
              />
            ))}
            {showVectors &&
              masks.map((m, idx) => (
              <polygon
                key={`mask-${idx}`}
                points={parsePolygonPoints(m, detW, detH)}
                fill="rgba(239, 68, 68, 0.24)"
                stroke="#ef4444"
                strokeWidth="3"
                strokeDasharray="8 4"
              />
            ))}
            {showVectors &&
              objectMasks.map((m, idx) => (
              <polygon
                key={`objmask-${idx}`}
                points={parsePolygonPoints(m, detW, detH)}
                fill="rgba(168, 85, 247, 0.22)"
                stroke="#a855f7"
                strokeWidth="3"
                strokeDasharray="5 5"
              />
            ))}
            {showVectors &&
              Object.entries(zones).map(([zName, zCfg]) => (
              <g key={`zone-${zName}`}>
                <polygon
                  points={parsePolygonPoints(zCfg.coordinates, detW, detH)}
                  fill="rgba(14, 165, 233, 0.18)"
                  stroke="#0ea5e9"
                  strokeWidth="3"
                />
              </g>
            ))}
            {showVectors &&
              Object.entries(cameraConfig?.lines || {}).map(([lName, lCfg]) => {
              const pts = lCfg.points || [0, 0, 0, 0];
              const isNorm =
                pts[0] <= 1.0 && pts[1] <= 1.0 && pts[2] <= 1.0 && pts[3] <= 1.0;
              const x1 = Math.round((isNorm ? pts[0] : pts[0] / Math.max(1, detW)) * 1000);
              const y1 = Math.round((isNorm ? pts[1] : pts[1] / Math.max(1, detH)) * 1000);
              const x2 = Math.round((isNorm ? pts[2] : pts[2] / Math.max(1, detW)) * 1000);
              const y2 = Math.round((isNorm ? pts[3] : pts[3] / Math.max(1, detH)) * 1000);
              const mx = (x1 + x2) / 2;
              const my = (y1 + y2) / 2;
              const dx = x2 - x1;
              const dy = y2 - y1;
              const len = Math.hypot(dx, dy) || 1;
              const sign = lCfg.direction === "b_to_a" ? -1 : 1;
              const nx = (-dy / len) * 28 * sign;
              const ny = (dx / len) * 28 * sign;
              return (
                <g key={`line-${lName}`}>
                  <line
                    x1={x1}
                    y1={y1}
                    x2={x2}
                    y2={y2}
                    stroke="#10b981"
                    strokeWidth="4"
                  />
                  <line
                    x1={mx}
                    y1={my}
                    x2={mx + nx}
                    y2={my + ny}
                    stroke="#34d399"
                    strokeWidth="3"
                  />
                  <circle cx={mx + nx} cy={my + ny} r="5" fill="#10b981" />
                </g>
              );
            })}
            {draftPoints && draftPoints.length > 0 && (
              <g>
                <polygon
                  points={draftPoints
                    .map(([x, y]) => `${Math.round(x * 1000)},${Math.round(y * 1000)}`)
                    .join(" ")}
                  fill={draftColor}
                  fillOpacity={0.22}
                  stroke={draftColor}
                  strokeWidth="3"
                />
                {draftPoints.map(([x, y], idx) => (
                  <circle
                    key={idx}
                    cx={Math.round(x * 1000)}
                    cy={Math.round(y * 1000)}
                    r="7"
                    fill={draftColor}
                    stroke="#000"
                    strokeWidth="2"
                  />
                ))}
              </g>
            )}
          </svg>
        )}
        {onPlotPoint && overlayBox && (
          <div
            ref={frameAnchorRef}
            aria-hidden="true"
            style={{
              position: "absolute",
              left: `${overlayBox.left}px`,
              top: `${overlayBox.top}px`,
              width: `${overlayBox.width}px`,
              height: `${overlayBox.height}px`,
              pointerEvents: "none",
              visibility: "hidden",
            }}
          />
        )}
        {stageOverlay && overlayBox && (
          <div
            style={{
              position: "absolute",
              left: `${overlayBox.left}px`,
              top: `${overlayBox.top}px`,
              width: `${overlayBox.width}px`,
              height: `${overlayBox.height}px`,
              pointerEvents: "none",
              zIndex: 5,
            }}
          >
            {stageOverlay}
          </div>
        )}
      </ZoomableVideoStage>
    </div>
  );
};

export interface VodClipPreviewBounds {
  startSec: number;
  endSec: number;
  loop?: boolean;
}

export const StageTrimOverlay: React.FC<{
  scrubPreviewUrl?: string | null;
  trimBadgeLabel?: string | null;
  trimScrubChannel?: TrimScrubChannel | null;
  hidePreviewWhenTsInRange?: { startSec: number; endSec: number; ready: boolean } | null;
  rotateTransform?: string;
}> = ({
  scrubPreviewUrl = null,
  trimBadgeLabel = null,
  trimScrubChannel = null,
  hidePreviewWhenTsInRange = null,
  rotateTransform,
}) => {
  const [channelSignal, setChannelSignal] = useState(() =>
    trimScrubChannel ? trimScrubChannel.getCurrent() : null
  );
  const badgeTextRef = useRef<HTMLDivElement | null>(null);
  const [failedUrl, setFailedUrl] = useState<string | null>(null);

  useEffect(() => {
    if (!trimScrubChannel) {
      setChannelSignal(null);
      return;
    }
    setChannelSignal(trimScrubChannel.getCurrent());
    return trimScrubChannel.subscribe((sig) => {
      // Fast-path: if only the badge timestamp text changed while previewFrameUrl stayed identical,
      // mutate badge textContent imperatively with ZERO React re-renders!
      setChannelSignal((prev) => {
        if (!sig || !prev) return sig;
        const prevInRange = Boolean(
          hidePreviewWhenTsInRange?.ready &&
            prev.targetTs >= hidePreviewWhenTsInRange.startSec &&
            prev.targetTs <= hidePreviewWhenTsInRange.endSec - 0.25
        );
        const nextInRange = Boolean(
          hidePreviewWhenTsInRange?.ready &&
            sig.targetTs >= hidePreviewWhenTsInRange.startSec &&
            sig.targetTs <= hidePreviewWhenTsInRange.endSec - 0.25
        );
        if (
          prev.previewFrameUrl === sig.previewFrameUrl &&
          prevInRange === nextInRange &&
          badgeTextRef.current
        ) {
          badgeTextRef.current.textContent = sig.badgeLabel;
          return prev;
        }
        return sig;
      });
    });
  }, [
    trimScrubChannel,
    hidePreviewWhenTsInRange?.ready,
    hidePreviewWhenTsInRange?.startSec,
    hidePreviewWhenTsInRange?.endSec,
  ]);

  const activeUrl = channelSignal
    ? hidePreviewWhenTsInRange?.ready &&
      channelSignal.targetTs >= hidePreviewWhenTsInRange.startSec &&
      channelSignal.targetTs <= hidePreviewWhenTsInRange.endSec - 0.25
      ? null
      : channelSignal.previewFrameUrl
    : scrubPreviewUrl;
  const activeBadge = channelSignal ? channelSignal.badgeLabel : trimBadgeLabel;
  const showScrubImg = Boolean(activeUrl) && activeUrl !== failedUrl;

  return (
    <>
      {showScrubImg && activeUrl && (
        <img
          src={activeUrl}
          alt=""
          aria-hidden="true"
          onError={() => setFailedUrl(activeUrl)}
          style={{
            position: "absolute",
            inset: 0,
            width: "100%",
            height: "100%",
            objectFit: "contain",
            transform: rotateTransform,
            background: "var(--video-stage-bg)",
            zIndex: 8,
            pointerEvents: "none",
          }}
        />
      )}
      {activeBadge && (
        <div
          ref={badgeTextRef}
          className="mono"
          style={{
            position: "absolute",
            top: 8,
            left: 8,
            zIndex: 14,
            display: "inline-flex",
            alignItems: "center",
            gap: 6,
            background: "var(--bg-panel)",
            border: "1px solid var(--signal-accent)",
            color: "var(--signal-accent-text)",
            padding: "3px 8px",
            borderRadius: 3,
            fontSize: "var(--text-xs)",
            fontWeight: 700,
            fontVariantNumeric: "tabular-nums",
            pointerEvents: "none",
          }}
        >
          {activeBadge}
        </div>
      )}
    </>
  );
};

export interface VodHlsPlayerProps {
  camera: string;
  startTime: number;
  endTime: number;
  cameraConfig?: CameraConfig;
  playheadTs?: number | null;
  /** Live handle timestamp during active IN/OUT drag for zero-reload hardware-decoded scrubbing. */
  scrubTargetTs?: number | null;
  /** Zero-rerender scrub channel for 120–240Hz imperative `<video>` seeking during handle drag. */
  trimScrubChannel?: TrimScrubChannel | null;
  pauseOnSeek?: boolean;
  /** Controlled play/pause state (e.g. SyncWorkspace Master Transport). */
  paused?: boolean;
  /** Controlled mute state overriding sessionStorage (e.g. SyncWorkspace focused tile audio). */
  controlledMuted?: boolean;
  clipBounds?: VodClipPreviewBounds | null;
  onClipBoundsEnded?: () => void;
  trimBadgeLabel?: string | null;
  scrubPreviewUrl?: string | null;
  enableKeyboardStep?: boolean;
  fallbackPreviewId?: string;
  playbackRate?: number;
  autoPlay?: boolean;
  muted?: boolean;
  controls?: boolean;
  onTimeUpdate?: (currentSec: number, absoluteTsSec?: number) => void;
  onEnded?: () => void;
  onDisplayedMediaChange?: (info: DisplayedMediaInfo) => void;
}

export function resolveVodFrameStepDurationSec(
  cameraConfig?: CameraConfig | null,
  measuredVideoFps?: number | null
): number {
  if (
    typeof measuredVideoFps === "number" &&
    Number.isFinite(measuredVideoFps) &&
    measuredVideoFps >= 12
  ) {
    return 1 / Math.min(120, measuredVideoFps);
  }
  const rawFps = cameraConfig?.detect?.fps;
  if (typeof rawFps === "number" && Number.isFinite(rawFps) && rawFps > 0) {
    // Substream AI detect.fps defaults to 5-8 FPS while recorded main-stream MP4 is 25-30 FPS
    if (rawFps < 12 && cameraConfig?.record?.enabled === true) {
      return 1 / 25;
    }
    return 1 / Math.min(120, Math.max(1, rawFps));
  }
  return 1 / 15;
}

export function quantizeVodWindowBounds(
  startTime: number,
  endTime: number,
  options?: { isTightClip?: boolean; bucketSec?: number }
): { rawStart: number; rawEnd: number; safeStart: number; safeEnd: number } {
  const finiteStart =
    typeof startTime === "number" && Number.isFinite(startTime)
      ? Math.max(0, startTime)
      : Math.max(0, Math.floor(Date.now() / 1000) - 60);
  const finiteEnd =
    typeof endTime === "number" && Number.isFinite(endTime)
      ? endTime
      : finiteStart + 12;
  const rawStart = Math.floor(finiteStart);
  const rawEnd = Math.ceil(Math.max(finiteEnd, rawStart + 12));
  if (options?.isTightClip) {
    return { rawStart, rawEnd, safeStart: rawStart, safeEnd: rawEnd };
  }
  const bucket =
    typeof options?.bucketSec === "number" &&
    Number.isFinite(options.bucketSec) &&
    options.bucketSec >= 10
      ? Math.floor(options.bucketSec)
      : 60;
  const safeStart = Math.floor(rawStart / bucket) * bucket;
  const snappedEnd = Math.ceil(rawEnd / bucket) * bucket;
  const safeEnd = Math.max(safeStart + bucket, snappedEnd);
  return { rawStart, rawEnd, safeStart, safeEnd };
}

export async function captureVodStillFrame(params: {
  camera: string;
  realCamera: string;
  captureEpochSec: number;
  videoEl?: HTMLVideoElement | null;
  fetchImpl?: typeof fetch;
  doc?: Document;
}): Promise<{ source: "server" | "canvas" | "none"; url: string; filename: string }> {
  const safeTs =
    typeof params.captureEpochSec === "number" &&
    Number.isFinite(params.captureEpochSec) &&
    params.captureEpochSec >= 0
      ? Number(params.captureEpochSec.toFixed(3))
      : 0;
  const cleanRealCam = (params.realCamera || params.camera || "").trim();
  const cleanCam = (params.camera || cleanRealCam || "camera").trim();
  const fetchFn = params.fetchImpl ?? (typeof fetch === "function" ? fetch : null);
  const docRef =
    params.doc ?? (typeof document !== "undefined" ? document : undefined);

  if (fetchFn && cleanRealCam) {
    const frameApiUrl = `/api/${encodeURIComponent(cleanRealCam)}/frame?ts=${safeTs}`;
    try {
      const resp = await fetchFn(frameApiUrl, { credentials: "include" });
      if (resp.ok) {
        const blob = await resp.blob();
        const filename = `${cleanCam}_${Math.floor(safeTs)}.jpg`;
        const hasBlobUrl =
          typeof URL !== "undefined" && typeof URL.createObjectURL === "function";
        const href = hasBlobUrl ? URL.createObjectURL(blob) : frameApiUrl;
        if (docRef && typeof docRef.createElement === "function") {
          const link = docRef.createElement("a");
          link.download = filename;
          link.href = href;
          link.click();
          if (hasBlobUrl && typeof URL.revokeObjectURL === "function") {
            const revoke = () => {
              try {
                URL.revokeObjectURL(href);
              } catch {
                // ignore
              }
            };
            if (typeof window !== "undefined" && typeof window.setTimeout === "function") {
              window.setTimeout(revoke, 5000);
            } else {
              revoke();
            }
          }
        }
        return { source: "server", url: frameApiUrl, filename };
      }
    } catch {
      // fall through to offline canvas fallback
    }
  }

  const vid = params.videoEl;
  if (
    vid &&
    vid.videoWidth > 0 &&
    vid.videoHeight > 0 &&
    docRef &&
    typeof docRef.createElement === "function"
  ) {
    const canvas = docRef.createElement("canvas");
    canvas.width = vid.videoWidth;
    canvas.height = vid.videoHeight;
    const ctx = canvas.getContext("2d");
    ctx?.drawImage(vid, 0, 0, canvas.width, canvas.height);
    const dataUrl = canvas.toDataURL("image/png");
    const filename = `${cleanCam}_${Math.floor(safeTs)}.png`;
    const link = docRef.createElement("a");
    link.download = filename;
    link.href = dataUrl;
    link.click();
    return { source: "canvas", url: dataUrl, filename };
  }

  return { source: "none", url: "", filename: "" };
}

function safeSessionStorageGet(key: string): string | null {
  try {
    if (typeof window !== "undefined") {
      return window.sessionStorage?.getItem(key) ?? null;
    }
  } catch {
    // ignore storage access errors
  }
  return null;
}

function safeSessionStorageSet(key: string, val: string): void {
  try {
    if (typeof window !== "undefined") {
      window.sessionStorage?.setItem(key, val);
    }
  } catch {
    // ignore storage access/quota errors
  }
}

export const VodHlsPlayer: React.FC<VodHlsPlayerProps> = ({
  camera,
  startTime,
  endTime,
  cameraConfig,
  playheadTs = null,
  scrubTargetTs = null,
  trimScrubChannel = null,
  pauseOnSeek = false,
  paused,
  controlledMuted,
  clipBounds = null,
  onClipBoundsEnded,
  trimBadgeLabel = null,
  scrubPreviewUrl = null,
  enableKeyboardStep = true,
  fallbackPreviewId,
  playbackRate = 1,
  autoPlay = true,
  muted = true,
  controls = true,
  onTimeUpdate,
  onEnded,
  onDisplayedMediaChange,
}) => {
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const endedFiredRef = useRef(false);
  const pendingScrubOffsetRef = useRef<number | null>(null);
  const [vodBufferReady, setVodBufferReady] = useState(false);
  const vodCameraRef = useRef<string>(camera);
  vodCameraRef.current = camera;
  const onDisplayedMediaChangeRef = useRef<typeof onDisplayedMediaChange>(
    onDisplayedMediaChange
  );
  onDisplayedMediaChangeRef.current = onDisplayedMediaChange;
  const lastVodMediaKeyRef = useRef<string>("");
  const reportVodMedia = useCallback(() => {
    const cb = onDisplayedMediaChangeRef.current;
    if (!cb) return;
    const vid = videoRef.current;
    const w = vid && vid.videoWidth > 0 ? vid.videoWidth : 0;
    const h = vid && vid.videoHeight > 0 ? vid.videoHeight : 0;
    const key = `${vodCameraRef.current}|vod|${w}x${h}`;
    if (key !== lastVodMediaKeyRef.current) {
      lastVodMediaKeyRef.current = key;
      cb({
        width: w,
        height: h,
        delivery: "vod",
        variant: "vod",
      });
    }
  }, []);
  const playheadTsRef = useRef<number | null | undefined>(playheadTs);
  playheadTsRef.current = playheadTs;
  const pauseOnSeekRef = useRef<boolean>(pauseOnSeek);
  pauseOnSeekRef.current = pauseOnSeek;
  const pausedRef = useRef<boolean | undefined>(paused);
  pausedRef.current = paused;
  const autoPlayRef = useRef<boolean>(autoPlay);
  autoPlayRef.current = autoPlay;
  const configuredCameras = useNvrStore((s) => s.config?.cameras);
  const realCamera = resolveRealCameraSource(camera, configuredCameras);
  const effVodCameraConfig =
    cameraConfig ?? configuredCameras?.[camera] ?? configuredCameras?.[realCamera];
  const rawVodRotateDeg = useNvrStore(
    (s) =>
      s.config?.cameras?.[camera]?.live?.rotate ||
      s.config?.cameras?.[realCamera]?.live?.rotate ||
      0
  );
  const vodRotateDeg =
    rawVodRotateDeg === 90 || rawVodRotateDeg === 180 || rawVodRotateDeg === 270
      ? rawVodRotateDeg
      : 0;
  const vodIsCorridorRot = vodRotateDeg === 90 || vodRotateDeg === 270;
  const vodRotateTransform = vodRotateDeg
    ? `rotate(${vodRotateDeg}deg)${vodIsCorridorRot ? " scale(0.5625)" : ""}`
    : undefined;
  const [useFallbackMp4, setUseFallbackMp4] = useState(false);
  const [userMuted, setUserMuted] = useState<boolean>(() => {
    const saved = safeSessionStorageGet("ninjanvr_vod_muted");
    if (saved === "false") return false;
    if (saved === "true") return true;
    return muted;
  });
  const effectiveVodMuted =
    typeof controlledMuted === "boolean" ? controlledMuted : userMuted;
  const effectiveVodMutedRef = useRef<boolean>(effectiveVodMuted);
  effectiveVodMutedRef.current = effectiveVodMuted;

  const hasClipBounds = Boolean(
    clipBounds &&
      Number.isFinite(clipBounds.startSec) &&
      Number.isFinite(clipBounds.endSec) &&
      clipBounds.endSec > clipBounds.startSec
  );
  const clipBoundsStartSec = hasClipBounds ? clipBounds!.startSec : null;
  const clipBoundsEndSec = hasClipBounds ? clipBounds!.endSec : null;

  const safePlaybackRate =
    typeof playbackRate === "number" &&
    Number.isFinite(playbackRate) &&
    playbackRate > 0
      ? Math.min(16, Math.max(0.1, playbackRate))
      : 1;
  const { rawStart, safeStart, safeEnd } = quantizeVodWindowBounds(
    startTime,
    endTime,
    { isTightClip: Boolean(hasClipBounds || onEnded) }
  );
  const rawStartRef = useRef<number>(rawStart);
  rawStartRef.current = rawStart;
  const hlsUrl = `/vod/${encodeURIComponent(realCamera)}/start/${safeStart}/end/${safeEnd}/index.m3u8`;
  const mp4FallbackUrl = fallbackPreviewId
    ? `/api/review/${encodeURIComponent(fallbackPreviewId)}/preview?format=mp4`
    : `/api/${encodeURIComponent(realCamera)}/latest.webp`;

  useEffect(() => {
    setUseFallbackMp4(false);
    setVodBufferReady(false);
    pendingScrubOffsetRef.current = null;
    endedFiredRef.current = false;
    const resetKey = `${camera}|vod|0x0`;
    if (lastVodMediaKeyRef.current !== resetKey) {
      lastVodMediaKeyRef.current = resetKey;
      onDisplayedMediaChangeRef.current?.({
        width: 0,
        height: 0,
        delivery: "vod",
        variant: "vod",
      });
    }
  }, [camera, realCamera, safeStart, safeEnd, fallbackPreviewId]);

  useEffect(() => {
    const videoEl = videoRef.current;
    if (!videoEl) return;
    if (useFallbackMp4) {
      return () => {
        try {
          videoEl.pause();
          videoEl.removeAttribute("src");
          videoEl.load();
        } catch {
          // ignore
        }
      };
    }

    const applyInitialPlayheadOffset = () => {
      const ph = playheadTsRef.current;
      const targetTs =
        typeof ph === "number" && Number.isFinite(ph) ? ph : rawStartRef.current;
      if (
        typeof targetTs === "number" &&
        Number.isFinite(targetTs) &&
        targetTs >= safeStart &&
        targetTs <= safeEnd
      ) {
        const offset = Math.max(0, targetTs - safeStart);
        if (offset > 0) {
          try {
            videoEl.currentTime = offset;
          } catch {
            // ignore before media seekable
          }
        }
      }
    };

    let hls: Hls | null = null;
    let onNativeLoadedMetadata: (() => void) | null = null;
    if (Hls.isSupported()) {
      hls = new Hls({
        enableWorker: true,
        lowLatencyMode: false,
      });
      hls.loadSource(hlsUrl);
      hls.attachMedia(videoEl);
      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        videoEl.playbackRate = safePlaybackRate;
        videoEl.muted = effectiveVodMutedRef.current;
        applyInitialPlayheadOffset();
        if (pauseOnSeekRef.current || pausedRef.current === true) {
          videoEl.pause();
        } else if (autoPlayRef.current || pausedRef.current === false) {
          videoEl.play().catch(() => {
            videoEl.muted = true;
            if (typeof controlledMuted !== "boolean") {
              setUserMuted(true);
            }
            videoEl.play().catch(() => {});
          });
        }
      });
      let mediaErrorRecoveries = 0;
      hls.on(Hls.Events.ERROR, (_ev, data) => {
        if (!data.fatal) {
          if (data.type === Hls.ErrorTypes.MEDIA_ERROR && mediaErrorRecoveries < 4) {
            mediaErrorRecoveries += 1;
            hls?.recoverMediaError();
          }
          return;
        }
        if (data.type === Hls.ErrorTypes.MEDIA_ERROR && mediaErrorRecoveries < 4) {
          mediaErrorRecoveries += 1;
          hls?.recoverMediaError();
          return;
        }
        if (data.type === Hls.ErrorTypes.NETWORK_ERROR && mediaErrorRecoveries < 2) {
          mediaErrorRecoveries += 1;
          hls?.startLoad();
          return;
        }
        if (fallbackPreviewId) {
          setUseFallbackMp4(true);
        }
      });
    } else if (videoEl.canPlayType("application/vnd.apple.mpegurl")) {
      onNativeLoadedMetadata = () => {
        applyInitialPlayheadOffset();
        if (pauseOnSeekRef.current || pausedRef.current === true) {
          videoEl.pause();
        }
      };
      videoEl.addEventListener("loadedmetadata", onNativeLoadedMetadata);
      videoEl.src = hlsUrl;
      videoEl.playbackRate = safePlaybackRate;
      if (
        (autoPlayRef.current || pausedRef.current === false) &&
        !pauseOnSeekRef.current &&
        pausedRef.current !== true
      ) {
        videoEl.play().catch(() => {});
      }
    }

    return () => {
      if (onNativeLoadedMetadata) {
        videoEl.removeEventListener("loadedmetadata", onNativeLoadedMetadata);
      }
      if (hls) {
        try {
          hls.stopLoad();
          hls.detachMedia();
        } catch {
          // ignore
        }
        hls.destroy();
      }
      try {
        videoEl.pause();
        videoEl.removeAttribute("src");
        videoEl.load();
      } catch {
        // ignore
      }
    };
  }, [hlsUrl, useFallbackMp4, fallbackPreviewId]);

  const effectiveSeekTargetTs =
    typeof playheadTs === "number" && Number.isFinite(playheadTs)
      ? playheadTs
      : rawStart;

  useEffect(() => {
    if (
      typeof effectiveSeekTargetTs !== "number" ||
      !Number.isFinite(effectiveSeekTargetTs)
    ) {
      return;
    }
    const vid = videoRef.current;
    if (!vid || useFallbackMp4) return;
    const action = resolveVodSeekAction(
      { camera: realCamera, startSec: safeStart, endSec: safeEnd },
      { camera: realCamera, targetTs: effectiveSeekTargetTs, edgeMarginSec: 2 }
    );
    if (action.kind === "seek_in_window") {
      endedFiredRef.current = false;
      try {
        if (Math.abs((vid.currentTime || 0) - action.offsetSec) > 0.04) {
          vid.currentTime = Math.max(0, action.offsetSec);
        }
        if (pauseOnSeek || pausedRef.current === true) {
          vid.pause();
        } else if (
          (hasClipBounds || autoPlayRef.current || pausedRef.current === false) &&
          vid.paused
        ) {
          vid.play().catch(() => {});
        }
      } catch {
        // ignore if media element has not initialized seek range yet
      }
    }
  }, [
    effectiveSeekTargetTs,
    pauseOnSeek,
    hasClipBounds,
    clipBoundsStartSec,
    clipBoundsEndSec,
    realCamera,
    safeStart,
    safeEnd,
    useFallbackMp4,
  ]);

  useEffect(() => {
    const vid = videoRef.current;
    if (!vid) return;
    vid.muted = effectiveVodMuted;
  }, [effectiveVodMuted, useFallbackMp4]);

  useEffect(() => {
    if (typeof paused !== "boolean") return;
    const vid = videoRef.current;
    if (!vid) return;
    if (paused || pauseOnSeek) {
      vid.pause();
    } else if (vid.paused) {
      vid.play().catch(() => {
        vid.muted = true;
        if (typeof controlledMuted !== "boolean") {
          setUserMuted(true);
        }
        vid.play().catch(() => {});
      });
    }
  }, [paused, pauseOnSeek, useFallbackMp4, vodBufferReady, controlledMuted]);

  const applyImperativeScrubTarget = useCallback(
    (targetTs: number | null | undefined) => {
      if (
        typeof targetTs !== "number" ||
        !Number.isFinite(targetTs) ||
        targetTs < safeStart ||
        targetTs > safeEnd - 0.25
      ) {
        pendingScrubOffsetRef.current = null;
        return;
      }
      const vid = videoRef.current;
      if (!vid || useFallbackMp4 || vid.readyState < 1) return;
      if (!vid.paused) {
        vid.pause();
      }
      const maxOff = Math.max(0, safeEnd - safeStart - 0.05);
      const targetOffset = Math.max(0, Math.min(maxOff, targetTs - safeStart));
      if (Math.abs((vid.currentTime || 0) - targetOffset) < 0.025) {
        return;
      }
      if (vid.seeking) {
        pendingScrubOffsetRef.current = targetOffset;
        return;
      }
      pendingScrubOffsetRef.current = null;
      try {
        vid.currentTime = targetOffset;
      } catch {
        // ignore if seek range is still initializing
      }
    },
    [safeStart, safeEnd, useFallbackMp4]
  );

  // Seek-coalesced hardware `<video>` scrubbing via both `trimScrubChannel` (zero React re-render) and `scrubTargetTs`
  const isScrubInsideLoadedWindow =
    typeof scrubTargetTs === "number" &&
    Number.isFinite(scrubTargetTs) &&
    scrubTargetTs >= safeStart &&
    scrubTargetTs <= safeEnd - 0.25;

  useEffect(() => {
    applyImperativeScrubTarget(scrubTargetTs);
  }, [scrubTargetTs, applyImperativeScrubTarget]);

  useEffect(() => {
    if (!trimScrubChannel) return;
    return trimScrubChannel.subscribe((sig) => {
      applyImperativeScrubTarget(sig?.targetTs ?? null);
    });
  }, [trimScrubChannel, applyImperativeScrubTarget]);

  const handleVideoSeeked = () => {
    const nextOff = pendingScrubOffsetRef.current;
    if (nextOff === null) return;
    pendingScrubOffsetRef.current = null;
    const vid = videoRef.current;
    if (!vid || vid.seeking) return;
    try {
      vid.currentTime = nextOff;
    } catch {
      // ignore
    }
  };

  useEffect(() => {
    if (videoRef.current) {
      videoRef.current.playbackRate = safePlaybackRate;
    }
  }, [safePlaybackRate, useFallbackMp4]);

  const stepVodFrame = (dir: -1 | 1) => {
    const vid = videoRef.current;
    if (!vid) return;
    vid.pause();
    const frameDur = resolveVodFrameStepDurationSec(effVodCameraConfig);
    const cur = Number.isFinite(vid.currentTime) ? vid.currentTime : 0;
    vid.currentTime = Math.max(0, cur + dir * frameDur);
  };
  const stepVodFrameRef = useRef(stepVodFrame);
  stepVodFrameRef.current = stepVodFrame;

  useEffect(() => {
    if (!enableKeyboardStep) return;
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      const tag = target?.tagName?.toLowerCase();
      if (tag === "input" || tag === "textarea" || tag === "select" || target?.isContentEditable) {
        return;
      }
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      if (e.key === ",") {
        e.preventDefault();
        stepVodFrameRef.current(-1);
      } else if (e.key === ".") {
        e.preventDefault();
        stepVodFrameRef.current(1);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [enableKeyboardStep]);

  const handleCaptureVodStill = () => {
    const vid = videoRef.current;
    const curOffset = vid && Number.isFinite(vid.currentTime) ? vid.currentTime : 0;
    const captureEpochSec = safeStart + curOffset;
    void captureVodStillFrame({
      camera,
      realCamera,
      captureEpochSec,
      videoEl: vid,
    });
  };

  const { locale } = useI18n();
  const isPt = locale === "pt";

  const vodFrameControls = (
    <>
      <button
        type="button"
        className="nvr-btn mono"
        style={{ height: 20, padding: "0 6px", fontSize: "var(--text-xs)" }}
        title={
          isPt
            ? "Recuar 1 quadro de vídeo (Atalho: tecla ,)"
            : "Step 1 frame backward (Hotkey: ,)"
        }
        onClick={() => stepVodFrame(-1)}
      >
        <ChevronLeft size={12} />
        {isPt ? "Quadro Ant." : "Prev Frame"}
      </button>
      <button
        type="button"
        className="nvr-btn mono"
        style={{ height: 20, padding: "0 6px", fontSize: "var(--text-xs)" }}
        title={
          isPt
            ? "Avançar 1 quadro de vídeo (Atalho: tecla .)"
            : "Step 1 frame forward (Hotkey: .)"
        }
        onClick={() => stepVodFrame(1)}
      >
        {isPt ? "Próx. Quadro" : "Next Frame"}
        <ChevronRight size={12} />
      </button>
      <button
        type="button"
        className="nvr-btn mono"
        style={{ height: 20, padding: "0 6px", fontSize: "var(--text-xs)" }}
        title={
          isPt
            ? "Salvar foto deste quadro gravado (resolução original)"
            : "Save a snapshot of this recorded frame (native resolution)"
        }
        onClick={handleCaptureVodStill}
      >
        <Camera size={11} />
        {isPt ? "Foto do quadro" : "Frame snapshot"}
      </button>
    </>
  );

  const handleTimeUpdateInternal = (curSec: number, durSec: number) => {
    const absSec = safeStart + curSec;
    onTimeUpdate?.(curSec, absSec);
    if (
      clipBounds &&
      Number.isFinite(clipBounds.endSec) &&
      clipBounds.endSec > clipBounds.startSec
    ) {
      if (absSec >= clipBounds.endSec - 0.08) {
        const vid = videoRef.current;
        if (vid) {
          if (clipBounds.loop) {
            try {
              vid.currentTime = Math.max(0, clipBounds.startSec - safeStart);
              vid.play().catch(() => {});
            } catch {
              // ignore
            }
          } else {
            vid.pause();
            onClipBoundsEnded?.();
          }
        }
        return;
      }
    }
    if (!onEnded || endedFiredRef.current) return;
    const clipLen = Math.max(4, safeEnd - safeStart);
    if (
      (Number.isFinite(durSec) && durSec > 0 && curSec >= durSec - 0.25) ||
      curSec >= clipLen
    ) {
      endedFiredRef.current = true;
      onEnded();
    }
  };

  const handleVideoNativeEnded = () => {
    if (
      clipBounds &&
      Number.isFinite(clipBounds.endSec) &&
      clipBounds.endSec > clipBounds.startSec
    ) {
      const vid = videoRef.current;
      if (vid) {
        if (clipBounds.loop) {
          try {
            vid.currentTime = Math.max(0, clipBounds.startSec - safeStart);
            vid.play().catch(() => {});
          } catch {
            // ignore
          }
          return;
        }
        onClipBoundsEnded?.();
      }
    }
    if (onEnded && !endedFiredRef.current) {
      endedFiredRef.current = true;
      onEnded();
    }
  };

  const effectiveOverlayScrubUrl =
    isScrubInsideLoadedWindow && vodBufferReady ? null : scrubPreviewUrl;

  const stageTrimOverlay = (
    <StageTrimOverlay
      scrubPreviewUrl={effectiveOverlayScrubUrl}
      trimBadgeLabel={trimBadgeLabel}
      trimScrubChannel={trimScrubChannel}
      hidePreviewWhenTsInRange={{
        startSec: safeStart,
        endSec: safeEnd,
        ready: vodBufferReady,
      }}
      rotateTransform={vodRotateTransform}
    />
  );

  if (useFallbackMp4 && fallbackPreviewId) {
    return (
      <ZoomableVideoStage extraHud={vodFrameControls}>
        {stageTrimOverlay}
        <video
          ref={videoRef}
          src={mp4FallbackUrl}
          controls={controls}
          autoPlay={autoPlay && !pauseOnSeek && paused !== true}
          playsInline
          muted={effectiveVodMuted}
          loop={!onEnded && !clipBounds}
          onLoadedMetadata={reportVodMedia}
          onLoadedData={() => {
            setVodBufferReady(true);
            reportVodMedia();
          }}
          onResize={reportVodMedia}
          onSeeked={handleVideoSeeked}
          onVolumeChange={(e) => {
            if (typeof controlledMuted === "boolean") return;
            const next = e.currentTarget.muted;
            setUserMuted(next);
            safeSessionStorageSet("ninjanvr_vod_muted", String(next));
          }}
          onTimeUpdate={(e) =>
            handleTimeUpdateInternal(e.currentTarget.currentTime, e.currentTarget.duration)
          }
          onEnded={handleVideoNativeEnded}
          style={{
            width: "100%",
            height: "100%",
            objectFit: "contain",
            transform: vodRotateTransform,
            background: "var(--video-stage-bg)",
          }}
        />
      </ZoomableVideoStage>
    );
  }

  return (
    <ZoomableVideoStage extraHud={vodFrameControls}>
      {stageTrimOverlay}
      <video
        ref={videoRef}
        controls={controls}
        autoPlay={autoPlay && !pauseOnSeek && paused !== true}
        playsInline
        muted={effectiveVodMuted}
        onLoadedMetadata={reportVodMedia}
        onLoadedData={() => {
          setVodBufferReady(true);
          reportVodMedia();
        }}
        onResize={reportVodMedia}
        onSeeked={handleVideoSeeked}
        onVolumeChange={(e) => {
          if (typeof controlledMuted === "boolean") return;
          const next = e.currentTarget.muted;
          setUserMuted(next);
          safeSessionStorageSet("ninjanvr_vod_muted", String(next));
        }}
        onTimeUpdate={(e) =>
          handleTimeUpdateInternal(e.currentTarget.currentTime, e.currentTarget.duration)
        }
        onEnded={handleVideoNativeEnded}
        style={{
          width: "100%",
          height: "100%",
          objectFit: "contain",
          transform: vodRotateTransform,
          background: "var(--video-stage-bg)",
        }}
      />
    </ZoomableVideoStage>
  );
};

interface CanvasSparklineProps {
  values: number[];
  color: string;
  maxVal?: number;
  unit?: string;
  height?: number;
}

/**
 * High-density HTML5 Canvas sparkline with zero DOM/SVG layout thrashing.
 */
export const CanvasSparkline: React.FC<CanvasSparklineProps> = ({
  values,
  color,
  maxVal,
  height = 68,
}) => {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const themeMode = useNvrStore((s) => s.themeMode);
  const highContrast = useNvrStore((s) => s.highContrast);
  const [systemThemeTick, setSystemThemeTick] = useState(0);
  useEffect(() => {
    if (themeMode !== "system") return;
    return subscribePrefersLightScheme(() =>
      setSystemThemeTick((tick) => tick + 1)
    );
  }, [themeMode]);
  const effectiveTheme = resolveEffectiveTheme(themeMode);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const palette = resolveCanvasThemePalette(effectiveTheme, highContrast);
    const dpr = window.devicePixelRatio || 1;
    const w = canvas.clientWidth || 300;
    const h = height;
    canvas.width = w * dpr;
    canvas.height = h * dpr;
    ctx.scale(dpr, dpr);

    ctx.clearRect(0, 0, w, h);

    ctx.strokeStyle = palette.sparklineGridStroke;
    ctx.lineWidth = 1;
    for (const frac of [0.25, 0.5, 0.75]) {
      const y = Math.round(h * frac) + 0.5;
      ctx.beginPath();
      ctx.moveTo(0, y);
      ctx.lineTo(w, y);
      ctx.stroke();
    }

    if (values.length < 2) return;
    const safeValues = values.map((v) =>
      typeof v === "number" && Number.isFinite(v) ? v : 0
    );
    const safeMaxVal =
      typeof maxVal === "number" && Number.isFinite(maxVal) ? maxVal : 0;
    const peak = Math.max(safeMaxVal, ...safeValues, 1);

    ctx.beginPath();
    safeValues.forEach((v, idx) => {
      const x = (idx / (safeValues.length - 1)) * (w - 4) + 2;
      const y = h - 4 - Math.min(1, Math.max(0, v / peak)) * (h - 10);
      if (idx === 0) ctx.moveTo(x, y);
      else ctx.lineTo(x, y);
    });
    ctx.strokeStyle = color;
    ctx.lineWidth = 1.75;
    ctx.stroke();

    ctx.lineTo(w - 2, h - 2);
    ctx.lineTo(2, h - 2);
    ctx.closePath();
    ctx.fillStyle = toCanvasTranslucentFill(color, 0.14);
    ctx.fill();
  }, [values, color, maxVal, height, effectiveTheme, highContrast, systemThemeTick]);

  return (
    <canvas
      ref={canvasRef}
      style={{ width: "100%", height: `${height}px`, display: "block" }}
    />
  );
};
